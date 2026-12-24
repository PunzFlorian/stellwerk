//! `stw mcp`: an MCP server over stdio, so agents use boards through stellwerkd.
//!
//! Lease tokens stay in this process. A lease is renewed in the background while the
//! agent uses its board, and released on release_board, after [`IDLE`] without a tool
//! call on the board, and when the server stops (stdin EOF, SIGTERM, Ctrl-C).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::json;
use stellwerk_proto::{ClaimRequest, ErrorBody, FlashRequest, ReadPolicy};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::client::{self, Client};
use crate::lease;

/// A lease is released after this long without a tool call naming its board.
pub const IDLE: Duration = Duration::from_secs(600);
/// TTL set before a flash: the daemon wants at least 60 s left when one starts.
const FLASH_TTL_SECS: u64 = 120;
const WAIT_MS: u64 = 5_000;
const MAX_BYTES: usize = 16 * 1024;
/// The daemon buffers 64 KiB per board, so no read returns more.
const MAX_MAX_BYTES: usize = 64 * 1024;
/// Longest the server waits for its leases to be released when it stops.
const RELEASE_ALL: Duration = Duration::from_secs(5);

/// Ok: JSON text. Err: an [`ErrorBody`] as JSON text, sent as a tool error.
type ToolResult = Result<String, String>;

struct Held {
    token: String,
    used: Instant,
    renewer: AbortHandle,
}

#[derive(Default)]
struct Leases {
    held: HashMap<String, Held>,
    /// Why a lease ended without release_board; reported once on the next call.
    lost: HashMap<String, String>,
}

#[derive(Clone)]
pub struct Server {
    c: Client,
    holder: String,
    idle: Duration,
    leases: Arc<Mutex<Leases>>,
    /// Held across claim_board and release_board, so tool calls sent at the same time
    /// do not find this server's own lease busy.
    claiming: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Board {
    /// The board's USB serial, as list_boards shows it.
    board: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Claim {
    /// The board's USB serial, as list_boards shows it.
    board: String,
    /// What the board is used for; shown to others who find it busy.
    purpose: String,
    /// Only this server may read the board's serial output. Default false.
    #[serde(default)]
    private: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Flash {
    /// The board's USB serial, as list_boards shows it.
    board: String,
    /// Absolute path of the application ELF.
    elf: PathBuf,
    /// Absolute path of the bootloader binary.
    bootloader: PathBuf,
    /// Absolute path of the partition table (CSV or binary).
    partition_table: PathBuf,
    /// Partition the application goes to, for example "factory" or "ota_0".
    app_partition: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Read {
    /// The board's USB serial, as list_boards shows it.
    board: String,
    /// Offset to read from: `next` of the previous read, or `serial_since` of reset or
    /// flash. Default: the oldest buffered byte.
    since: Option<u64>,
    /// How long to wait for output if there is none yet. Default 5000, at most 25000.
    wait_ms: Option<u64>,
    /// Most bytes to return. Default 16384, at most 65536.
    max_bytes: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Write {
    /// The board's USB serial, as list_boards shows it.
    board: String,
    /// Text sent as it is; add "\n" to end a console line.
    data: String,
}

#[tool_router]
impl Server {
    /// Others who find a board busy see `holder` with the process id, which tells
    /// sessions of one user apart.
    pub fn new(c: Client, holder: &str, idle: Duration) -> Self {
        Self {
            c,
            holder: format!("{holder} (mcp {})", std::process::id()),
            idle,
            leases: Arc::default(),
            claiming: Arc::default(),
        }
    }

    /// List connected boards with their state and lease. claimed_here is true for
    /// boards this server holds a lease on.
    #[tool(annotations(read_only_hint = true))]
    async fn list_boards(&self) -> ToolResult {
        let boards = self.c.boards().await.map_err(api)?;
        let held = &self.leases.lock().unwrap().held;
        let boards: Vec<_> = boards
            .into_iter()
            .map(|b| {
                let mut v = json!(b);
                v["claimed_here"] = held.contains_key(&b.id).into();
                v
            })
            .collect();
        ok(json!(boards))
    }

    /// Claim exclusive use of a board. The server keeps the lease alive by itself
    /// while you keep using the board; call release_board when done. The lease is
    /// released after 10 minutes without a tool call on that board. If the board is
    /// busy, the error names who holds it and for what. Claiming a board again keeps
    /// its lease, with the purpose and privacy of the first claim; to make a public
    /// lease private, call release_board first.
    #[tool]
    async fn claim_board(&self, Parameters(a): Parameters<Claim>) -> ToolResult {
        let _claiming = self.claiming.lock().await;
        // One lock for both, so the renewer cannot report the lease lost in between.
        let held = {
            let mut l = self.leases.lock().unwrap();
            l.lost.remove(&a.board);
            l.held.get_mut(&a.board).map(|h| {
                h.used = Instant::now();
                h.token.clone()
            })
        };
        if let Some(t) = held {
            match self.c.renew(&a.board, &t, lease::TTL_SECS).await {
                Ok(l) if a.private && l.read == ReadPolicy::Public => {
                    return Err(err(
                        "already_claimed",
                        format!(
                            "{} is claimed here with public output; release_board first to claim it private",
                            a.board
                        ),
                    ));
                }
                Ok(l) => return ok(json!({"board": a.board, "lease": l})),
                // The lease is gone, for example after a daemon restart: claim afresh.
                Err(client::Error::Api(b)) if b.code == "not_held" => self.forget(&a.board, &t),
                Err(e) => return Err(api(e)),
            }
        }
        let req = ClaimRequest {
            holder: self.holder.clone(),
            purpose: a.purpose,
            read: if a.private {
                ReadPolicy::Private
            } else {
                ReadPolicy::Public
            },
            ttl_secs: lease::TTL_SECS,
        };
        let r = self.c.claim(&a.board, &req).await.map_err(api)?;
        let mut l = self.leases.lock().unwrap();
        // Spawned under the lock, so the renewer finds its entry.
        let renewer = self.keep(a.board.clone(), r.token.clone());
        let held = Held {
            token: r.token,
            used: Instant::now(),
            renewer,
        };
        l.held.insert(a.board.clone(), held);
        ok(json!({"board": a.board, "lease": r.lease}))
    }

    /// Release a board claimed with claim_board, so others can use it. Call it when
    /// done; the server keeps the lease alive until then, but releases it after 10
    /// minutes without a tool call on that board. Refused with code `running` during a
    /// flash, reset or serial write; the lease stays, so call it again afterwards.
    #[tool]
    async fn release_board(&self, Parameters(a): Parameters<Board>) -> ToolResult {
        let _claiming = self.claiming.lock().await;
        let token = self.need(&a.board)?;
        let released = self.c.release(&a.board, &token).await;
        // Refused during a flash, reset or write: the lease goes on, so keep renewing it.
        if !matches!(&released, Err(client::Error::Api(b)) if b.code == "running") {
            self.forget(&a.board, &token);
        }
        released.map_err(api)?;
        ok(json!({"released": a.board}))
    }

    /// Flash an ESP-IDF build to a claimed board and reset it. Read the new output
    /// with serial_read from the returned serial_since.
    #[tool(annotations(destructive_hint = true))]
    async fn flash(&self, Parameters(a): Parameters<Flash>) -> ToolResult {
        for p in [&a.elf, &a.bootloader, &a.partition_table] {
            if !p.is_absolute() {
                return Err(err(
                    "bad_request",
                    format!("path must be absolute: {}", p.display()),
                ));
            }
        }
        let t = self.need(&a.board)?;
        self.c
            .renew(&a.board, &t, FLASH_TTL_SECS)
            .await
            .map_err(api)?;
        let since = self.serial_end(&a.board, &t).await?;
        let req = FlashRequest {
            elf: a.elf,
            bootloader: a.bootloader,
            partition_table: a.partition_table,
            app_partition: a.app_partition,
        };
        self.c.flash(&a.board, &t, &req).await.map_err(api)?;
        ok(json!({"serial_since": since}))
    }

    /// Reset a claimed board. Read its boot output with serial_read from the returned
    /// serial_since.
    #[tool(annotations(destructive_hint = true))]
    async fn reset(&self, Parameters(a): Parameters<Board>) -> ToolResult {
        let t = self.need(&a.board)?;
        let since = self.serial_end(&a.board, &t).await?;
        self.c.reset(&a.board, &t).await.map_err(api)?;
        ok(json!({"serial_since": since}))
    }

    /// Read a board's serial output from offset `since`, waiting up to wait_ms if
    /// there is none yet. Pass the returned `next` as `since` to continue. `dropped`
    /// counts bytes after `since` that are no longer buffered. Works without a claim
    /// unless another holder made the output private.
    #[tool(annotations(read_only_hint = true))]
    async fn serial_read(&self, Parameters(a): Parameters<Read>) -> ToolResult {
        let token = self.token(&a.board)?;
        let max = a.max_bytes.unwrap_or(MAX_BYTES);
        if max == 0 || max > MAX_MAX_BYTES {
            return Err(err(
                "bad_request",
                format!("max_bytes must be 1 to {MAX_MAX_BYTES}"),
            ));
        }
        let wait = a.wait_ms.unwrap_or(WAIT_MS);
        let s = self
            .c
            .read_serial(&a.board, token.as_deref(), a.since.unwrap_or(0), wait)
            .await
            .map_err(api)?;
        let data = &s.data[..s.data.len().min(max)];
        ok(json!({
            "start": s.start,
            "next": s.start + data.len() as u64,
            "dropped": a.since.map_or(0, |n| s.start.saturating_sub(n)),
            "truncated": data.len() < s.data.len(),
            "data": String::from_utf8_lossy(data),
        }))
    }

    /// Send text to a claimed board's serial input.
    #[tool]
    async fn serial_write(&self, Parameters(a): Parameters<Write>) -> ToolResult {
        let t = self.need(&a.board)?;
        let n = a.data.len();
        self.c
            .write_serial(&a.board, &t, a.data.into_bytes())
            .await
            .map_err(api)?;
        ok(json!({"written": n}))
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("stw", env!("CARGO_PKG_VERSION")))
    }
}

impl Server {
    /// The token of this server's lease on `board`, if any; marks the board used. A
    /// lease that ended without release_board is an error, once.
    fn token(&self, board: &str) -> Result<Option<String>, String> {
        let mut l = self.leases.lock().unwrap();
        if let Some(h) = l.held.get_mut(board) {
            h.used = Instant::now();
            return Ok(Some(h.token.clone()));
        }
        match l.lost.remove(board) {
            Some(why) => Err(err(
                "lease_lost",
                format!("lease on {board} {why}; claim_board again"),
            )),
            None => Ok(None),
        }
    }

    fn need(&self, board: &str) -> Result<String, String> {
        self.token(board)?.ok_or_else(|| {
            err(
                "not_claimed",
                format!("no lease on {board} here; claim_board first"),
            )
        })
    }

    /// Drop the ended lease `token` on `board`, unless the renewer already did, and its
    /// lease_lost report: the caller ended it or claims again.
    fn forget(&self, board: &str, token: &str) {
        let mut l = self.leases.lock().unwrap();
        l.lost.remove(board);
        if l.held.get(board).is_some_and(|h| h.token == token)
            && let Some(h) = l.held.remove(board)
        {
            h.renewer.abort();
        }
    }

    /// Where serial output ends now: the `since` for output after the next command.
    async fn serial_end(&self, board: &str, token: &str) -> Result<u64, String> {
        let s = self.c.read_serial(board, Some(token), u64::MAX, 0).await;
        Ok(s.map_err(api)?.next)
    }

    /// Renew the lease until a renew fails or the board goes unused for `idle`; then
    /// release it and record why for the next call. The caller holds the lock and
    /// inserts the entry.
    fn keep(&self, board: String, token: String) -> AbortHandle {
        let s = self.clone();
        let task = async move {
            let why = tokio::select! {
                e = lease::keep(&s.c, &board, &token) => format!("lost: {e}"),
                () = s.idle_out(&board) => format!(
                    "released after {} without a tool call",
                    duration(s.idle)
                ),
            };
            {
                let mut l = s.leases.lock().unwrap();
                if l.held.get(&board).is_some_and(|h| h.token == token) {
                    l.held.remove(&board);
                    l.lost.insert(board.clone(), why);
                }
            }
            // Also after a failed renew: a transport error may have left the lease live,
            // and the agent's next claim would find its own lease busy.
            let _ = s.c.release(&board, &token).await;
        };
        tokio::spawn(task).abort_handle()
    }

    /// Returns once `board` went unused for `idle`.
    async fn idle_out(&self, board: &str) {
        loop {
            let used = self.leases.lock().unwrap().held.get(board).map(|h| h.used);
            let Some(used) = used else {
                return std::future::pending().await;
            };
            if used.elapsed() >= self.idle {
                return;
            }
            tokio::time::sleep_until(used + self.idle).await;
        }
    }

    /// Release every lease this server holds, waiting at most [`RELEASE_ALL`].
    pub async fn release_all(&self) {
        let held: Vec<_> = self.leases.lock().unwrap().held.drain().collect();
        let mut set = tokio::task::JoinSet::new();
        for (board, h) in held {
            h.renewer.abort();
            let c = self.c.clone();
            set.spawn(async move {
                if let Err(e) = c.release(&board, &h.token).await {
                    eprintln!("stw mcp: release {board}: {e}");
                }
            });
        }
        let _ = tokio::time::timeout(RELEASE_ALL, set.join_all()).await;
    }
}

/// Serve MCP on stdin/stdout until stdin closes, SIGTERM or Ctrl-C; then release
/// every lease and exit the process.
pub async fn run(c: Client, holder: &str) -> ! {
    let s = Server::new(c, holder, IDLE);
    let serve = async {
        let mut term = signal(SignalKind::terminate())?;
        let service = s.clone().serve(rmcp::transport::stdio());
        tokio::select! {
            r = async { service.await?.waiting().await?; crate::Result::Ok(()) } => r,
            _ = term.recv() => Ok(()),
            _ = tokio::signal::ctrl_c() => Ok(()),
        }
    };
    let result = serve.await;
    s.release_all().await;
    if let Err(e) = &result {
        eprintln!("stw: {e}");
    }
    // Exit here: the runtime's blocking stdin read would hold up its shutdown until
    // the client writes or closes stdin.
    std::process::exit(if result.is_ok() { 0 } else { 1 })
}

fn duration(d: Duration) -> String {
    match d.as_secs() {
        s if s >= 60 && s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
}

fn ok(v: serde_json::Value) -> ToolResult {
    Ok(v.to_string())
}

fn err(code: &str, message: String) -> String {
    json!({"code": code, "message": message}).to_string()
}

/// A daemon error as the agent sees it: the daemon's `{code, message, lease?}`, or
/// `unreachable` if nothing was sent, or `no_answer` if the request may have taken effect.
fn api(e: client::Error) -> String {
    let (code, message) = match e {
        client::Error::Api(b) => return json!(b).to_string(),
        client::Error::Unreachable(_) => ("unreachable", e.to_string()),
        client::Error::Http(_) => (
            "no_answer",
            format!("{e}; the request may still be running or have taken effect"),
        ),
    };
    let body = ErrorBody {
        code: code.into(),
        message,
        lease: None,
    };
    json!(body).to_string()
}
