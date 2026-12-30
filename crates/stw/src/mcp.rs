//! `stw mcp`: an MCP server over stdio, so agents use boards through stellwerkd.
//!
//! Lease tokens stay in this process. A lease is renewed in the background while the
//! agent uses its board, and released on release_board, after [`IDLE`] without a tool
//! call on the board, and when the server stops (stdin EOF, SIGTERM, Ctrl-C).
//!
//! An agent waits for a busy board without being blocked: this process keeps its place in
//! line through an open connection. The daemon then grants a lease of [`TURN_SECS`], which
//! nothing renews until the agent calls claim_board, so an unused turn ends by itself.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::json;
use stellwerk_proto::{ClaimRequest, ErrorBody, LineEvent, ReadPolicy, WaitState};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::client::{self, Client, Line};
use crate::defaults;
use crate::lease;
use crate::names::{self, Config};

/// A lease is released after this long without a tool call naming its board.
pub const IDLE: Duration = Duration::from_secs(600);
/// How long a board is held for an agent whose turn has come.
const TURN_SECS: u64 = 120;
/// Longest a tool waits for what the daemon does at once: send an event, end a wait.
const EVENT: Duration = Duration::from_secs(5);
/// TTL set before a flash: the daemon wants at least 60 s left when one starts.
const FLASH_TTL_SECS: u64 = 120;
const WAIT_MS: u64 = 5_000;
const MAX_BYTES: usize = 16 * 1024;
/// The daemon buffers 64 KiB per board, so no read returns more.
const MAX_MAX_BYTES: usize = 64 * 1024;
/// Longest the server waits for its leases to be released when it stops.
const RELEASE_ALL: Duration = Duration::from_secs(5);
/// Pause before a release refused during an operation is tried again.
const RETRY: Duration = Duration::from_millis(100);

/// Ok: JSON text. Err: an [`ErrorBody`] as JSON text, sent as a tool error.
type ToolResult = Result<String, String>;

struct Held {
    token: String,
    used: Instant,
    renewer: AbortHandle,
    /// If the agent waited for this lease: kept open, so `stw wait` still finds the wait.
    _line: Option<Line>,
}

/// A place in line, or a turn the agent has not taken yet. Dropping it gives up either.
struct Waiting {
    id: String,
    line: Line,
}

/// By the serial of the board, whatever the agent calls it.
#[derive(Default)]
struct Leases {
    held: HashMap<String, Held>,
    /// Why a lease ended without release_board; reported once on the next call.
    lost: HashMap<String, String>,
    /// What the agent called each board when it last claimed it. Counts only while the
    /// board is held or waited for.
    claimed_as: HashMap<String, String>,
    /// The board that each name meant when the agent last used or listed it, by name.
    named: HashMap<String, String>,
}

#[derive(Clone)]
pub struct Server {
    c: Client,
    config: Config,
    holder: String,
    idle: Duration,
    pub turn_secs: u64,
    /// This program, for the `stw wait` command. Read once at the start: on Linux, the
    /// path is wrong after the file was replaced by a new installation.
    stw: PathBuf,
    leases: Arc<Mutex<Leases>>,
    /// The boards the agent waits for. Locked across claim_board and release_board, so
    /// tool calls sent at the same time do not find this server's own lease busy; not
    /// locked while in line.
    claiming: Arc<tokio::sync::Mutex<HashMap<String, Waiting>>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Board {
    /// The board's name or USB serial (`id`), as list_boards shows them.
    board: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Claim {
    /// The board's name or USB serial (`id`), as list_boards shows them.
    board: String,
    /// What the board is used for; shown to others who find it busy.
    purpose: String,
    /// Nobody else may read the board's serial output or send to it through its serial
    /// port. Default false.
    #[serde(default)]
    private: bool,
    /// If the board is busy, wait in line for it. Default false.
    #[serde(default)]
    wait: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Flash {
    /// The board's name or USB serial (`id`), as list_boards shows them.
    board: String,
    /// Absolute path of the application ELF.
    elf: PathBuf,
    /// Absolute path of the bootloader binary. Default: `bootloader` in the project's
    /// stellwerk.toml, looked for in the directory of the ELF and upward.
    bootloader: Option<PathBuf>,
    /// Absolute path of the partition table (CSV or binary). Default: `partitions` in the
    /// project's stellwerk.toml.
    partition_table: Option<PathBuf>,
    /// Partition the application goes to. Leave it out for the default slot: factory, or
    /// ota_0 if there is no factory partition.
    app_partition: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Read {
    /// The board's name or USB serial (`id`), as list_boards shows them.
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
    /// The board's name or USB serial (`id`), as list_boards shows them.
    board: String,
    /// Text sent as it is; add "\n" to end a console line.
    data: String,
}

#[tool_router]
impl Server {
    /// Others who find a board busy see `holder` with the process id, which tells
    /// sessions of one user apart.
    pub fn new(c: Client, config: Config, holder: &str, idle: Duration) -> Self {
        Self {
            c,
            config,
            holder: format!("{holder} (mcp {})", std::process::id()),
            idle,
            turn_secs: TURN_SECS,
            stw: std::env::current_exe().unwrap_or_else(|_| "stw".into()),
            leases: Arc::default(),
            claiming: Arc::default(),
        }
    }

    /// List connected boards with their state, their lease and their name, if they have
    /// one. The other tools take the name or the `id`. claimed_here is true for
    /// boards this server holds a lease on.
    #[tool(annotations(read_only_hint = true))]
    async fn list_boards(&self) -> ToolResult {
        let boards = self.c.boards().await.map_err(api)?;
        let names = self.config.load().unwrap_or_else(|e| {
            eprintln!("stw mcp: {e}");
            Default::default()
        });
        let l = &mut *self.leases.lock().unwrap();
        let boards: Vec<_> = boards
            .into_iter()
            .map(|b| {
                let mut v = json!(b);
                v["claimed_here"] = l.held.contains_key(&b.id).into();
                if let Some(name) = names.shown(&b.id) {
                    v["name"] = name.into();
                    l.named.insert(name.into(), b.id);
                }
                v
            })
            .collect();
        ok(json!(boards))
    }

    /// Claim a board: nobody else can claim, flash or reset it. With public output, the
    /// default, a program connected to the board's serial port can still send to the board
    /// and change things while you work. Claim it with `private` if nothing else may talk
    /// to it. The server keeps the lease alive by itself while you keep using the board; call release_board when done. The lease is
    /// released after 10 minutes without a tool call on that board. If the board is
    /// busy, the error names who holds it and for what. Claiming a board again keeps
    /// its lease, with the purpose and privacy of the first claim; to make a public
    /// lease private, call release_board first. With `wait`, you wait in line for a busy
    /// board, first come, first served: the call returns at once with your place and a
    /// command to run in the background, which ends when it is your turn. The board is
    /// then held for you for 2 minutes; call claim_board again to take it, or
    /// release_board to give it up. Claiming again before your turn only shows your place.
    #[tool]
    async fn claim_board(&self, Parameters(mut a): Parameters<Claim>) -> ToolResult {
        let board = self.serial(&a.board).await?;
        let given = std::mem::replace(&mut a.board, board.clone());
        let mut waits = self.claiming.lock().await;
        self.leases.lock().unwrap().claimed_as.insert(board, given);
        let turn = match waits.get_mut(&a.board) {
            Some(w) => {
                if let Ok(s) = self.c.wait(&w.id).await
                    && let WaitState::Waiting { place, busy } = s.state
                {
                    return self.waiting(&a.board, &w.id, place, busy);
                }
                // The wait is over, and the daemon has sent how.
                let Ok(event) = tokio::time::timeout(EVENT, w.line.next()).await else {
                    return Err(err("no_answer", "stellwerkd did not answer in time".into()));
                };
                let line = waits.remove(&a.board).map(|w| w.line);
                match event {
                    Ok(LineEvent::Granted(r)) => self.hold(&a.board, r.token, line),
                    Ok(_) => unreachable!("sent only once"),
                    Err(e) => {
                        return Err(err(
                            "wait_lost",
                            format!(
                                "your place in line for {} is gone: {e}; claim_board again",
                                self.config.label(&a.board)
                            ),
                        ));
                    }
                }
                true
            }
            None => false,
        };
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
                            self.config.label(&a.board)
                        ),
                    ));
                }
                Ok(l) => return ok(json!({"board": a.board, "lease": l})),
                // The lease is gone, for example after a daemon restart: claim afresh.
                Err(client::Error::Api(b)) if b.code == "not_held" => self.forget(&a.board, &t),
                Err(e) => return Err(self.api(&a.board, e)),
            }
        }
        // Here, as the renewer may have found out first.
        if turn {
            return Err(err(
                "turn_passed",
                format!(
                    "your turn on {} has passed; claim_board again to join the line",
                    self.config.label(&a.board)
                ),
            ));
        }
        let req = ClaimRequest {
            holder: self.holder.clone(),
            purpose: a.purpose,
            read: if a.private {
                ReadPolicy::Private
            } else {
                ReadPolicy::Public
            },
            ttl_secs: if a.wait {
                self.turn_secs
            } else {
                lease::TTL_SECS
            },
        };
        let (r, line) = if a.wait {
            let line = self.c.wait_in_line(&a.board, &req, None).await;
            let mut line = line.map_err(|e| self.api(&a.board, e))?;
            match line.next().await.map_err(|e| self.api(&a.board, e))? {
                LineEvent::Waiting { wait, place, busy } => {
                    let answer = self.waiting(&a.board, &wait, place, busy);
                    waits.insert(a.board, Waiting { id: wait, line });
                    return answer;
                }
                LineEvent::Granted(r) => (r, Some(line)),
                LineEvent::Failed(_) => unreachable!("next returns it as an error"),
            }
        } else {
            (
                self.c
                    .claim(&a.board, &req)
                    .await
                    .map_err(|e| self.api(&a.board, e))?,
                None,
            )
        };
        self.hold(&a.board, r.token, line);
        ok(json!({"board": a.board, "lease": r.lease}))
    }

    /// Release a board claimed with claim_board, so others can use it. Call it when
    /// done; the server keeps the lease alive until then, but releases it after 10
    /// minutes without a tool call on that board. Refused with code `running` during a
    /// flash, reset or serial write; the lease stays, so call it again afterwards. If you
    /// wait for the board, this leaves the line or gives up your turn.
    #[tool]
    async fn release_board(&self, Parameters(mut a): Parameters<Board>) -> ToolResult {
        a.board = self.serial(&a.board).await?;
        let mut waits = self.claiming.lock().await;
        if let Some(w) = waits.remove(&a.board) {
            drop(w.line);
            // The daemon frees the board when it sees the closed connection, and forgets
            // the wait with it.
            let freed = async {
                while self.c.wait(&w.id).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            if tokio::time::timeout(EVENT, freed).await.is_err() {
                return Err(err("no_answer", "stellwerkd did not answer in time".into()));
            }
            return ok(json!({"released": a.board}));
        }
        let token = self.need(&a.board)?;
        let released = self.c.release(&a.board, &token).await;
        // Refused during a flash, reset or write: the lease goes on, so keep renewing it.
        if !matches!(&released, Err(client::Error::Api(b)) if b.code == "running") {
            self.forget(&a.board, &token);
        }
        released.map_err(|e| self.api(&a.board, e))?;
        ok(json!({"released": a.board}))
    }

    /// Flash an ESP-IDF build to a claimed board and reset it. `board` and `elf` are enough
    /// if the project has a stellwerk.toml; `defaults_from` then names the file used. Read
    /// the new output with serial_read from the returned serial_since. `note`, if there is
    /// one, says what happened to the board's choice of OTA slot. Refused with code
    /// `would_not_start`, with nothing written, if the bootloader would start another app.
    /// Refused with code `guarded` while a program runs an operation on the board that must
    /// not be interrupted; your lease stays, so try again later.
    #[tool(annotations(destructive_hint = true))]
    async fn flash(&self, Parameters(mut a): Parameters<Flash>) -> ToolResult {
        a.board = self.serial(&a.board).await?;
        let given = [
            Some(&a.elf),
            a.bootloader.as_ref(),
            a.partition_table.as_ref(),
        ];
        for p in given.into_iter().flatten() {
            if !p.is_absolute() {
                return Err(err(
                    "bad_request",
                    format!("path must be absolute: {}", p.display()),
                ));
            }
        }
        let image = defaults::Image {
            elf: a.elf,
            bootloader: a.bootloader,
            partitions: a.partition_table,
            app_partition: a.app_partition,
        };
        let (req, file) = image
            .request(["bootloader", "partition_table"])
            .map_err(|e| err("bad_request", e))?;
        let t = self.need(&a.board)?;
        self.c
            .renew(&a.board, &t, FLASH_TTL_SECS)
            .await
            .map_err(|e| self.api(&a.board, e))?;
        let since = self.serial_end(&a.board, &t).await?;
        let note = self
            .c
            .flash(&a.board, &t, &req)
            .await
            .map_err(|e| self.api(&a.board, e))?;
        let mut r = json!({"serial_since": since});
        if let Some(note) = note {
            r["note"] = note.into();
        }
        if let Some(file) = file {
            r["defaults_from"] = file.display().to_string().into();
        }
        ok(r)
    }

    /// Reset a claimed board. Read its boot output with serial_read from the returned
    /// serial_since. Refused with code `guarded` while a program runs an operation on the
    /// board that must not be interrupted; your lease stays, so try again later.
    #[tool(annotations(destructive_hint = true))]
    async fn reset(&self, Parameters(mut a): Parameters<Board>) -> ToolResult {
        a.board = self.serial(&a.board).await?;
        let t = self.need(&a.board)?;
        let since = self.serial_end(&a.board, &t).await?;
        self.c
            .reset(&a.board, &t)
            .await
            .map_err(|e| self.api(&a.board, e))?;
        ok(json!({"serial_since": since}))
    }

    /// Read a board's serial output from offset `since`, waiting up to wait_ms if
    /// there is none yet. Pass the returned `next` as `since` to continue. `dropped`
    /// counts bytes after `since` that are no longer buffered. Works without a claim
    /// unless another holder made the output private.
    #[tool(annotations(read_only_hint = true))]
    async fn serial_read(&self, Parameters(mut a): Parameters<Read>) -> ToolResult {
        a.board = self.serial(&a.board).await?;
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
            .map_err(|e| self.api(&a.board, e))?;
        let data = &s.data[..s.data.len().min(max)];
        ok(json!({
            "start": s.start,
            "next": s.start + data.len() as u64,
            "dropped": a.since.map_or(0, |n| s.start.saturating_sub(n)),
            "truncated": data.len() < s.data.len(),
            "data": String::from_utf8_lossy(data),
        }))
    }

    /// Send text to a claimed board's serial input. Refused with code `port_in_use` under a
    /// public lease while a program is connected to the board's serial port; to send then,
    /// call release_board, then claim_board with `private`. Refused with code `guarded` while
    /// a program runs an operation on the board that must not be interrupted; your lease
    /// stays, so try again later.
    #[tool]
    async fn serial_write(&self, Parameters(mut a): Parameters<Write>) -> ToolResult {
        a.board = self.serial(&a.board).await?;
        let t = self.need(&a.board)?;
        let n = a.data.len();
        self.c
            .write_serial(&a.board, &t, a.data.into_bytes())
            .await
            .map_err(|e| self.api(&a.board, e))?;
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
    /// The serial number of `board`, which is one or a name. If a name has moved to another
    /// board, the agent may not mean that one. So it is refused while the agent has the
    /// first board by that name, and otherwise once.
    async fn serial(&self, board: &str) -> Result<String, String> {
        if names::is_serial(board) {
            return Ok(board.into());
        }
        let names = self.config.load().map_err(|e| err("bad_request", e))?;
        let new = names.serial(board).map_err(|e| err("bad_request", e))?;
        let (before, others) = {
            let mut l = self.leases.lock().unwrap();
            let before = l.named.insert(board.into(), new.into());
            let others = l.claimed_as.iter();
            let others = others.filter(|(id, name)| *name == board && *id != new);
            (before, others.map(|(id, _)| id.clone()).collect::<Vec<_>>())
        };
        for old in others {
            let waits = self.claiming.lock().await.contains_key(&old);
            if waits || self.leases.lock().unwrap().held.contains_key(&old) {
                return Err(err(
                    "name_moved",
                    format!(
                        "{board} is now {new}, but you have {old} by that name; release_board {old} first"
                    ),
                ));
            }
        }
        match before {
            Some(old) if old != new => Err(err(
                "name_moved",
                format!("{board} is now {new}, it was {old}; call again if you mean {new}"),
            )),
            _ => Ok(new.into()),
        }
    }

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
                format!(
                    "lease on {} {why}; claim_board again",
                    self.config.label(board)
                ),
            )),
            None => Ok(None),
        }
    }

    fn need(&self, board: &str) -> Result<String, String> {
        self.token(board)?.ok_or_else(|| {
            err(
                "not_claimed",
                format!(
                    "no lease on {} here; claim_board first",
                    self.config.label(board)
                ),
            )
        })
    }

    /// The answer to claim_board while the agent is in line.
    fn waiting(&self, board: &str, wait: &str, place: usize, busy: ErrorBody) -> ToolResult {
        // Absolute, as the agent's shell may have another PATH, directory and environment.
        let socket = std::path::absolute(self.c.socket());
        let socket = socket.unwrap_or_else(|_| self.c.socket().into());
        let command = format!(
            "STELLWERK_SOCKET={} {} wait {wait}",
            quoted(&socket),
            quoted(&self.stw)
        );
        let turn = duration(Duration::from_secs(self.turn_secs));
        ok(json!({
            "waiting": {
                "board": board,
                "place": place,
                "busy": self.named(board, busy),
                "wait": wait,
                "run_in_background": command,
            },
            "next": format!(
                "Run the command in the background; it ends when it is your turn. The board is \
                 then held for you for {turn}: call claim_board to take it, or release_board if \
                 you no longer need it. release_board also leaves the line before that. If you \
                 cannot run the command, call claim_board again to check."
            ),
        }))
    }

    /// An error of the daemon about `board`, see [`api`].
    fn api(&self, board: &str, e: client::Error) -> String {
        api(match e {
            client::Error::Api(b) => client::Error::Api(self.named(board, b)),
            e => e,
        })
    }

    /// `e` with the name of `board`: the daemon knows only serial numbers.
    fn named(&self, board: &str, mut e: ErrorBody) -> ErrorBody {
        if e.code == "absent" {
            e.message = e.message.replace(board, &self.config.label(board));
        }
        e
    }

    /// Hold the lease `token` on `board` and keep it alive from now on.
    fn hold(&self, board: &str, token: String, line: Option<Line>) {
        let mut l = self.leases.lock().unwrap();
        // Spawned under the lock, so the renewer finds its entry.
        let renewer = self.keep(board.into(), token.clone());
        let held = Held {
            token,
            used: Instant::now(),
            renewer,
            _line: line,
        };
        l.held.insert(board.into(), held);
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
        Ok(s.map_err(|e| self.api(board, e))?.next)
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
                loop {
                    match c.release(&board, &h.token).await {
                        // Such as a serial write that this exit cut off.
                        Err(client::Error::Api(b)) if b.code == "running" => {
                            tokio::time::sleep(RETRY).await;
                        }
                        Err(e) => break eprintln!("stw mcp: release {board}: {e}"),
                        Ok(()) => break,
                    }
                }
                // Only now: closing the line of a lease not renewed yet ends the lease.
                drop(h);
            });
        }
        let _ = tokio::time::timeout(RELEASE_ALL, set.join_all()).await;
    }
}

/// Serve MCP on stdin/stdout until stdin closes, SIGTERM or Ctrl-C; then release
/// every lease and exit the process.
pub async fn run(c: Client, holder: &str, config: Config) -> ! {
    let s = Server::new(c, config, holder, IDLE);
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

/// `p` as one word of a shell command.
fn quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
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
