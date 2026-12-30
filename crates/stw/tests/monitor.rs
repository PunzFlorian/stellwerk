//! `stw monitor` as a process, with real stdin and signals, against a scripted daemon.
//! A signal is sent once the daemon has seen the request it interrupts, so no test
//! depends on timing.

use std::io::Write;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use stellwerk_proto as proto;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

/// Generous, for loaded CI machines; waits end as soon as their condition holds.
const DEADLINE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
struct World {
    /// Requests seen, as `METHOD last-path-segment`.
    log: Vec<String>,
    /// This request is never answered.
    stall: &'static str,
    /// Claims get `busy` without a lease: the board is free, but others wait in line.
    line: bool,
    /// How many releases are still refused.
    refuse: u32,
    /// The next serial writes are refused, with these codes, the last one first.
    refuse_input: Vec<&'static str>,
    /// The board's output so far.
    serial: Vec<u8>,
}

/// The daemon: grants every claim; the board answers each write at once.
async fn handle(world: Arc<Mutex<World>>, method: Method, uri: Uri, body: Bytes) -> Response {
    let request = format!("{method} {}", uri.path().rsplit('/').next().unwrap());
    let stall = {
        let mut w = world.lock().unwrap();
        w.log.push(request.clone());
        w.stall == request
    };
    if stall {
        return std::future::pending().await;
    }
    let lease = proto::LeaseInfo {
        holder: "me".into(),
        purpose: "test".into(),
        read: proto::ReadPolicy::Public,
        expires_in_secs: 60,
    };
    match request.as_str() {
        "POST lease" if world.lock().unwrap().line => {
            let e = proto::ErrorBody {
                code: "busy".into(),
                message: "busy, others are waiting".into(),
                lease: None,
            };
            (StatusCode::CONFLICT, Json(e)).into_response()
        }
        "POST lease" => {
            let token = "00".repeat(16);
            Json(proto::ClaimResponse { token, lease }).into_response()
        }
        "PUT lease" => Json(lease).into_response(),
        "DELETE lease" => {
            let mut w = world.lock().unwrap();
            if w.refuse == 0 {
                return StatusCode::NO_CONTENT.into_response();
            }
            w.refuse -= 1;
            let e = proto::ErrorBody {
                code: "running".into(),
                message: "an operation is running".into(),
                lease: None,
            };
            (StatusCode::CONFLICT, Json(e)).into_response()
        }
        "POST serial" => {
            let mut w = world.lock().unwrap();
            if let Some(code) = w.refuse_input.pop() {
                let e = proto::ErrorBody {
                    code: code.into(),
                    message: format!("refused as {code}"),
                    lease: None,
                };
                return (StatusCode::CONFLICT, Json(e)).into_response();
            }
            w.serial.extend(b"re: ");
            w.serial.extend(&body);
            StatusCode::NO_CONTENT.into_response()
        }
        "GET serial" => {
            let (since, wait_ms) = uri
                .query()
                .and_then(|q| q.strip_prefix("since="))
                .and_then(|q| q.split_once("&wait_ms="))
                .unwrap();
            let since: u64 = since.parse().unwrap();
            loop {
                {
                    let w = world.lock().unwrap();
                    let end = w.serial.len();
                    let start = since.min(end as u64) as usize;
                    if start < end || wait_ms == "0" {
                        let headers = [
                            (proto::SERIAL_START_HEADER, start.to_string()),
                            (proto::SERIAL_NEXT_HEADER, end.to_string()),
                        ];
                        return (headers, w.serial[start..].to_vec()).into_response();
                    }
                }
                tokio::time::sleep(POLL).await;
            }
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct Monitor {
    world: Arc<Mutex<World>>,
    child: Child,
    socket: PathBuf,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Serve a daemon in state `world` on a fresh socket.
fn serve(world: World) -> (Arc<Mutex<World>>, PathBuf) {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let socket = std::env::temp_dir().join(format!("stw-mon-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let world = Arc::new(Mutex::new(world));
    let w = world.clone();
    let app =
        axum::Router::new().fallback(move |method, uri, body| handle(w.clone(), method, uri, body));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (world, socket)
}

/// Run `stw monitor` with `input` piped to stdin, against a daemon in state `world`.
async fn start(world: World, input: &str) -> Monitor {
    let (world, socket) = serve(world);
    let mut child = Command::new(env!("CARGO_BIN_EXE_stw"))
        .args(["monitor", "AA:01"])
        .env("STELLWERK_SOCKET", &socket)
        .env("XDG_CONFIG_HOME", "/nonexistent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).await.unwrap();
    Monitor {
        world,
        child,
        socket,
    }
}

impl Monitor {
    fn count(&self, request: &str) -> usize {
        let w = self.world.lock().unwrap();
        w.log.iter().filter(|r| *r == request).count()
    }

    /// Wait until the daemon has seen `request`.
    async fn seen(&self, request: &str) {
        let seen = async {
            while self.count(request) == 0 {
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::time::timeout(DEADLINE, seen).await.expect(request);
    }

    /// Send `signal`; monitor must exit with status 0. Returns its stderr.
    async fn stop(&mut self, signal: &str) -> String {
        let pid = self.child.id().unwrap().to_string();
        let kill = Command::new("kill").args([signal, &pid]).status().await;
        assert!(kill.unwrap().success());
        let exit = tokio::time::timeout(DEADLINE, self.child.wait()).await;
        let status = exit.expect("still running").unwrap();
        assert!(status.success(), "{status}");
        let mut stderr = String::new();
        let mut pipe = self.child.stderr.take().unwrap();
        pipe.read_to_string(&mut stderr).await.unwrap();
        stderr
    }
}

fn stalled(stall: &'static str) -> World {
    World {
        stall,
        ..World::default()
    }
}

async fn shows_answers_to(lines: usize) {
    let input: String = (0..lines).map(|i| format!("help {i}\n")).collect();
    let want: String = (0..lines).map(|i| format!("re: help {i}\n")).collect();
    let mut m = start(World::default(), &input).await;
    let mut stdout = m.child.stdout.take().unwrap();
    let mut got = vec![0; want.len()];
    let read = tokio::time::timeout(DEADLINE, stdout.read_exact(&mut got)).await;
    read.expect("answers missing").unwrap();
    assert_eq!(String::from_utf8(got).unwrap(), want);
    // Stdin has ended; monitor still runs until the signal.
    assert_eq!(m.stop("-TERM").await, "");
}

#[tokio::test]
async fn piped_line_is_answered() {
    shows_answers_to(1).await;
}

#[tokio::test]
async fn many_piped_lines_are_answered() {
    shows_answers_to(200).await;
}

#[tokio::test]
async fn input_refused_for_a_program_on_the_port_does_not_end_it() {
    let world = World {
        refuse_input: vec!["guarded", "port_in_use"],
        ..World::default()
    };
    let mut m = start(world, "lost\nlost\nhelp\n").await;
    let mut stdout = m.child.stdout.take().unwrap();
    let mut got = [0; 9];
    let read = tokio::time::timeout(DEADLINE, stdout.read_exact(&mut got)).await;
    read.expect("answer missing").unwrap();
    assert_eq!(&got, b"re: help\n");
    let want = ["port_in_use", "guarded"].map(|c| format!("stw: input not sent: refused as {c}\n"));
    assert_eq!(m.stop("-TERM").await, want.concat());
}

#[tokio::test]
async fn signals_end_a_pending_claim() {
    for signal in ["-TERM", "-INT"] {
        let mut m = start(stalled("POST lease"), "").await;
        m.seen("POST lease").await;
        assert_eq!(m.stop(signal).await, "");
    }
}

#[tokio::test]
async fn free_board_with_a_line_is_tailed_read_only() {
    let world = World {
        line: true,
        ..World::default()
    };
    let mut m = start(world, "").await;
    m.seen("GET serial").await;
    let want = "stw: busy, others are waiting; tailing read-only\n";
    assert_eq!(m.stop("-TERM").await, want);
}

#[tokio::test]
async fn signal_ends_the_first_read_and_releases() {
    let mut m = start(stalled("GET serial"), "").await;
    m.seen("GET serial").await;
    assert_eq!(m.stop("-TERM").await, "");
    assert_eq!(m.count("DELETE lease"), 1);
}

#[tokio::test]
async fn signal_ends_a_pending_write_and_releases() {
    let mut m = start(stalled("POST serial"), "help\n").await;
    m.seen("POST serial").await;
    assert_eq!(m.stop("-INT").await, "");
    assert_eq!(m.count("DELETE lease"), 1);
}

/// Takes the 5 s monitor waits for a release.
#[tokio::test]
async fn unanswered_release_does_not_block_the_exit() {
    let mut m = start(stalled("DELETE lease"), "").await;
    m.seen("GET serial").await;
    assert_eq!(
        m.stop("-INT").await,
        "stw: release: no answer; the lease ends within 60 s\n"
    );
}

#[tokio::test]
async fn refused_release_is_tried_again() {
    let world = World {
        refuse: 2,
        ..World::default()
    };
    let mut m = start(world, "").await;
    m.seen("GET serial").await;
    assert_eq!(m.stop("-INT").await, "");
    assert_eq!(m.count("DELETE lease"), 3);
}

/// In a shell with job control on a terminal of its own.
#[tokio::test]
async fn background_monitor_keeps_logging_and_reads_input_after_fg() {
    let (world, socket) = serve(World::default());
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills in both descriptors; the other arguments may be null.
    let r = unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()) };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: both were just opened and belong to nobody else.
    let (master, _slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut terminal = std::fs::File::from(master);

    let mut sh = Command::new("sh");
    sh.args([
        "-c",
        "set -m; \"$0\" monitor AA:01 >/dev/null & read go; fg",
    ])
    .arg(env!("CARGO_BIN_EXE_stw"))
    .env("STELLWERK_SOCKET", &socket)
    .env("XDG_CONFIG_HOME", "/nonexistent")
    .kill_on_drop(true);
    // SAFETY: login_tty only makes system calls: a new session with this terminal.
    unsafe {
        sh.pre_exec(move || match libc::login_tty(slave) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        })
    };
    let m = Monitor {
        world,
        child: sh.spawn().unwrap(),
        socket,
    };

    // Each output is followed by a new read, unless the terminal stopped the process.
    m.seen("GET serial").await;
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = m.count("GET serial");
        m.world.lock().unwrap().serial.push(b'.');
        let read = async {
            while m.count("GET serial") == before {
                tokio::time::sleep(POLL).await;
            }
        };
        let read = tokio::time::timeout(DEADLINE, read).await;
        read.expect("stopped in the background");
    }

    terminal.write_all(b"go\nhello\n").unwrap();
    m.seen("POST serial").await;
    assert!(m.world.lock().unwrap().serial.ends_with(b"re: hello\n"));
    terminal.write_all(b"\x03").unwrap();
    m.seen("DELETE lease").await;
}
