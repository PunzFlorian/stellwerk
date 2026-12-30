//! stw: CLI client for stellwerkd, and `stw mcp` (MCP server over stdio).
//!
//! A board is given by its USB serial, as `stw discover` lists it, or by a name, see [`names`].

mod client;
mod defaults;
mod lease;
mod mcp;
mod monitor;
mod names;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use stellwerk_proto::{self as proto, ClaimRequest, ReadPolicy};

use client::Client;
use names::{Config, Names};

const USAGE: &str = "usage:
  stw discover
  stw attach <board>
  stw detach <board>
  stw claim <board> [--ttl 10m] [--purpose <text>] [--private] [--holder <name>]
            [--wait [<duration>]]
  stw wait <wait>
  stw renew <board> --token <t> [--ttl 10m]
  stw release <board> --token <t>
  stw flash <board> --token <t> <elf> [--bootloader <bin>] [--partitions <csv>]
            [--app-partition <name>]
  stw reset <board> --token <t>
  stw monitor <board> [--token <t>] [--private] [--purpose <text>] [--holder <name>]
  stw mcp [--holder <name>]

<board> is the USB serial from `stw discover`, or a name for it from stellwerk/config.toml in
$XDG_CONFIG_HOME or ~/.config, or from a file included there. Durations: Ns or Nm; --ttl at most 10m.
flash takes a missing --bootloader or --partitions from stellwerk.toml in the directory of the ELF
or above. Without --app-partition the app goes to factory, or ota_0 if there is no factory partition.
claim prints the token. A program on the board's virtual serial port can still send to the board,
unless the lease is --private; then nobody else can read the output either. During an operation that
must not be interrupted, such a program can block flash, reset, input and new claims. With --wait
it waits in line for a busy board, without a duration for as long as it takes. mcp serves MCP on
stdio. wait ends when it is the turn of an agent that waits over MCP; its claim_board names <wait>.
The socket is $STELLWERK_SOCKET, else stellwerk.sock in $TMPDIR (macOS) or $XDG_RUNTIME_DIR.
Exit code: 3 if the board is busy, 1 on any other error.";

/// Flags that take a value. `--private` takes none, `--wait` an optional duration.
const VALUE_FLAGS: &[&str] = &[
    "token",
    "ttl",
    "purpose",
    "holder",
    "bootloader",
    "partitions",
    "app-partition",
];

/// How often `stw wait` asks the daemon.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::main]
async fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("stw: {e}");
            match e.downcast_ref() {
                Some(client::Error::Api(b)) if b.code == "busy" => ExitCode::from(3),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

async fn run(args: Vec<String>) -> Result<()> {
    let mut a = Args::parse(args)?;
    let socket = proto::socket_path(|k| std::env::var_os(k), cfg!(target_os = "macos"))?;
    let c = Client::new(socket)?;
    let config = Config::from_env(|k| std::env::var_os(k));
    let pos = std::mem::take(&mut a.pos);
    let pos: Vec<&str> = pos.iter().map(String::as_str).collect();
    match pos[..] {
        ["discover"] => {
            a.done()?;
            let boards = c.boards().await?;
            // The list is useful without names too.
            let names = config.load().unwrap_or_else(|e| {
                eprintln!("stw: {e}");
                Names::default()
            });
            warn(&names);
            print!("{}", board_table(&boards, &names));
        }
        ["attach", id] => {
            a.done()?;
            let id = &serial(&config, id)?;
            c.attach(id).await?
        }
        ["detach", id] => {
            a.done()?;
            let id = &serial(&config, id)?;
            c.detach(id).await?
        }
        ["claim", id] => {
            let ttl = parse_ttl(a.get("ttl").as_deref().unwrap_or("10m"))?;
            let req = a.claim("stw claim", ttl);
            let wait = a.get("wait");
            a.done()?;
            let id = &serial(&config, id)?;
            match wait {
                None => println!("{}", c.claim(id, &req).await?.token),
                Some(limit) => {
                    let limit = Some(limit).filter(|l| !l.is_empty());
                    let limit = limit.map(|l| parse_ttl(&l)).transpose()?;
                    claim_waiting(&c, id, &req, limit).await?
                }
            }
        }
        ["wait", id] => {
            a.done()?;
            println!("{}", wait(&c, id, &config).await?);
        }
        ["renew", id] => {
            let ttl = parse_ttl(a.get("ttl").as_deref().unwrap_or("10m"))?;
            let token = a.need("token")?;
            a.done()?;
            let id = &serial(&config, id)?;
            let l = c.renew(id, &token, ttl).await?;
            println!("expires in {}s", l.expires_in_secs);
        }
        ["release", id] => {
            let token = a.need("token")?;
            a.done()?;
            let id = &serial(&config, id)?;
            c.release(id, &token).await?
        }
        ["flash", id, elf] => {
            let mut path = |flag| a.get(flag).map(|p| absolute(&p)).transpose();
            let image = defaults::Image {
                elf: absolute(elf)?,
                bootloader: path("bootloader")?,
                partitions: path("partitions")?,
                app_partition: a.get("app-partition"),
            };
            let token = a.need("token")?;
            a.done()?;
            let id = &serial(&config, id)?;
            let (req, file) = image.request(["--bootloader", "--partitions"])?;
            if let Some(file) = file {
                eprintln!("stw: defaults from {}", file.display());
            }
            if let Some(note) = c.flash(id, &token, &req).await? {
                eprintln!("stw: {note}");
            }
        }
        ["reset", id] => {
            let token = a.need("token")?;
            a.done()?;
            let id = &serial(&config, id)?;
            c.reset(id, &token).await?
        }
        ["monitor", id] => {
            let lease = match a.get("token") {
                Some(t) => monitor::Lease::Token(t),
                None => monitor::Lease::Claim(a.claim("stw monitor", lease::TTL_SECS)),
            };
            a.done()?;
            let id = &serial(&config, id)?;
            monitor::run(&c, id, lease).await?
        }
        ["mcp"] => {
            let holder = a.holder();
            a.done()?;
            mcp::run(c, &holder, config).await
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

/// The serial number of `board`, which is one or a name. Says which board a name is: the
/// daemon's errors do not, and the name may have moved.
fn serial(config: &Config, board: &str) -> Result<String> {
    if names::is_serial(board) {
        return Ok(board.into());
    }
    let names = config.load()?;
    let serial = names.serial(board)?;
    warn(&names);
    eprintln!("stw: {board} is {serial}");
    Ok(serial.into())
}

fn warn(names: &Names) {
    for w in names.warnings() {
        eprintln!("stw: {w}");
    }
}

/// Claim, waiting in line while the board is busy; prints the token.
async fn claim_waiting(
    c: &Client,
    id: &str,
    req: &ClaimRequest,
    limit_secs: Option<u64>,
) -> Result<()> {
    let mut line = c.wait_in_line(id, req, limit_secs).await?;
    let token = loop {
        match line.next().await? {
            proto::LineEvent::Granted(r) => break r.token,
            proto::LineEvent::Waiting { place, busy, .. } => {
                eprintln!("stw: {}; waiting, place {place} in line", busy.message)
            }
            proto::LineEvent::Failed(_) => unreachable!("next returns it as an error"),
        }
    };
    println!("{token}");
    // Confirms the lease, with `line` still open. If this process is killed before, the
    // daemon releases the board.
    c.renew(id, &token, req.ttl_secs).await?;
    Ok(())
}

/// Until the client behind the wait `id` has its board. Only looks; the lease is taken or
/// given back by that client.
async fn wait(c: &Client, id: &str, config: &Config) -> Result<String> {
    loop {
        let w = c.wait(id).await?;
        match w.state {
            proto::WaitState::Waiting { .. } => tokio::time::sleep(LOOK_AGAIN).await,
            proto::WaitState::Granted(l) => {
                return Ok(format!(
                    "{} is held for you for {} s: call claim_board to take it, or release_board if you no longer need it",
                    config.label(&w.board),
                    l.expires_in_secs
                ));
            }
            proto::WaitState::Passed => {
                return Err(format!("your turn on {} has passed", config.label(&w.board)).into());
            }
        }
    }
}

/// Command line split into positionals and `--flag value` pairs, in any order.
struct Args {
    pos: Vec<String>,
    flags: HashMap<String, String>,
    private: bool,
}

impl Args {
    fn parse(args: Vec<String>) -> Result<Self> {
        let mut a = Args {
            pos: vec![],
            flags: HashMap::new(),
            private: false,
        };
        let mut it = args.into_iter().peekable();
        while let Some(arg) = it.next() {
            // Here, so that the value of a flag is never taken for one of these.
            match arg.as_str() {
                "--help" | "-h" => print_and_exit(USAGE),
                "--version" | "-V" => print_and_exit(concat!("stw ", env!("CARGO_PKG_VERSION"))),
                _ => {}
            }
            match arg.strip_prefix("--") {
                Some("private") => a.private = true,
                // Only a duration is its value, so that `--wait <board>` works too.
                Some("wait") => {
                    let v = it.next_if(|v| parse_ttl(v).is_ok()).unwrap_or_default();
                    a.flags.insert("wait".into(), v);
                }
                Some(f) if VALUE_FLAGS.contains(&f) => {
                    let v = it.next().ok_or_else(|| format!("--{f} needs a value"))?;
                    a.flags.insert(f.to_owned(), v);
                }
                Some(_) => return Err(USAGE.into()),
                None => a.pos.push(arg),
            }
        }
        Ok(a)
    }

    fn get(&mut self, flag: &str) -> Option<String> {
        self.flags.remove(flag)
    }

    fn need(&mut self, flag: &str) -> Result<String> {
        self.get(flag)
            .ok_or_else(|| format!("--{flag} is required").into())
    }

    /// Fails on a flag the command did not use, before anything is sent.
    fn done(&self) -> Result<()> {
        let mut unused: Vec<&str> = self.flags.keys().map(String::as_str).collect();
        if self.private {
            unused.push("private");
        }
        unused.sort();
        if unused.is_empty() {
            return Ok(());
        }
        Err(format!("not used by this command: --{}", unused.join(", --")).into())
    }

    /// `--holder`, else `$USER`.
    fn holder(&mut self) -> String {
        self.get("holder")
            .or_else(|| std::env::var("USER").ok())
            .unwrap_or_else(|| "unknown".into())
    }

    /// Holder: [`Args::holder`]. Purpose: `--purpose`, else the command.
    fn claim(&mut self, command: &str, ttl_secs: u64) -> ClaimRequest {
        ClaimRequest {
            holder: self.holder(),
            purpose: self.get("purpose").unwrap_or_else(|| command.into()),
            read: if std::mem::take(&mut self.private) {
                ReadPolicy::Private
            } else {
                ReadPolicy::Public
            },
            ttl_secs,
        }
    }
}

fn print_and_exit(text: &str) -> ! {
    println!("{text}");
    std::process::exit(0)
}

/// `Ns` or `Nm` as seconds. Range checks are the daemon's.
fn parse_ttl(s: &str) -> Result<u64> {
    let (n, unit) = match s.strip_suffix('s') {
        Some(n) => (n, 1),
        None => (s.strip_suffix('m').unwrap_or("-"), 60),
    };
    n.parse::<u64>()
        .ok()
        .filter(|_| n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(|| format!("bad duration {s:?}: want Ns or Nm").into())
}

/// The daemon runs in another working directory, so relative paths are resolved here.
fn absolute(p: &str) -> Result<PathBuf> {
    Ok(std::path::absolute(Path::new(p))?)
}

/// A header, then one line per board, in aligned columns. NAME is there only if a board has one.
fn board_table(boards: &[proto::Board], names: &Names) -> String {
    let mut rows: Vec<[String; 5]> = boards.iter().map(|b| board_row(b, names)).collect();
    let name = match rows.iter().any(|r| !r[4].is_empty()) {
        true => "NAME",
        false => "",
    };
    rows.insert(
        0,
        ["SERIAL", "CHIP", "STATE", "LEASE", name].map(Into::into),
    );
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (w0, w1, w2, w3) = (width(0), width(1), width(2), width(3));
    rows.iter()
        .map(|[id, chip, state, lease, name]| {
            let row = format!("{id:w0$}  {chip:w1$}  {state:w2$}  {lease:w3$}  {name}");
            format!("{}\n", row.trim_end())
        })
        .collect()
}

fn board_row(b: &proto::Board, names: &Names) -> [String; 5] {
    let state = match b.state {
        proto::BoardState::Attached => "attached",
        proto::BoardState::HeldElsewhere => "held_elsewhere",
        proto::BoardState::Unsupported => "unsupported",
        proto::BoardState::Detached => "detached",
        proto::BoardState::Absent => "absent",
    };
    let lease = match &b.lease {
        Some(l) => format!(
            "held by {} ({}, {} read, expires in {}s)",
            l.holder,
            l.purpose,
            match l.read {
                ReadPolicy::Public => "public",
                ReadPolicy::Private => "private",
            },
            l.expires_in_secs
        ),
        None => "-".into(),
    };
    let chip = b.chip.clone().unwrap_or_else(|| "-".into());
    let name = names.shown(&b.id).unwrap_or_default().into();
    [b.id.clone(), chip, state.into(), lease, name]
}
