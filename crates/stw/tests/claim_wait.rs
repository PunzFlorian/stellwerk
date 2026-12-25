//! `stw claim --wait` as a process, against the real stellwerkd on fake hardware: what goes
//! to stdout, exit codes, and a client that is killed.

use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use stellwerkd::fake::{Behaviour, Fake, TIMING};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr, Command};

const B: &str = "02:00:00:00:00:01";
/// Generous, for loaded CI machines; waits end as soon as their condition holds.
const DEADLINE: Duration = Duration::from_secs(20);

struct Daemon {
    socket: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Serve one attached board on a fresh socket.
async fn start() -> Daemon {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let socket = std::env::temp_dir().join(format!("stw-wait-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let fake = Fake::default();
    fake.world().devices = vec![(B.into(), 1, Behaviour::Ok)];
    let stop = std::future::pending();
    tokio::spawn(stellwerkd::serve(listener, fake, TIMING, true, false, stop));
    let d = Daemon { socket };
    d.until("attached").await;
    d
}

impl Daemon {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_stw"));
        c.args(args).env("STELLWERK_SOCKET", &self.socket);
        c.kill_on_drop(true);
        c
    }

    async fn stw(&self, args: &[&str]) -> Output {
        self.command(args).output().await.unwrap()
    }

    /// Claim the board; returns the token.
    async fn claim(&self, args: &[&str]) -> String {
        let o = self.stw(&[&["claim", B][..], args].concat()).await;
        assert!(o.status.success(), "{o:?}");
        String::from_utf8(o.stdout).unwrap().trim_end().to_owned()
    }

    async fn release(&self, token: &str) {
        let o = self.stw(&["release", B, "--token", token]).await;
        assert!(o.status.success(), "{o:?}");
    }

    /// Wait until `stw discover` shows `text`.
    async fn until(&self, text: &str) {
        let shown = async {
            loop {
                let out = self.stw(&["discover"]).await.stdout;
                if String::from_utf8(out).unwrap().contains(text) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(DEADLINE, shown).await.expect(text);
    }

    /// Start `stw claim --wait` as `waiter`; returns once it is in line.
    async fn waiter(&self) -> (Child, Lines<BufReader<ChildStderr>>) {
        let mut child = self
            .command(&["claim", "--wait", B, "--holder", "waiter"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        let line = tokio::time::timeout(DEADLINE, stderr.next_line()).await;
        let line = line.unwrap().unwrap().unwrap();
        assert!(line.starts_with("stw: busy, held by alice ("), "{line}");
        assert!(line.ends_with("; waiting, place 1 in line"), "{line}");
        (child, stderr)
    }
}

async fn signal(child: &Child, signal: &str) {
    let pid = child.id().unwrap().to_string();
    let kill = Command::new("kill").args([signal, &pid]).status().await;
    assert!(kill.unwrap().success());
}

#[tokio::test]
async fn stdout_has_only_the_token_and_the_lease_stays() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (child, mut stderr) = d.waiter().await;
    d.release(&t).await;
    let o = tokio::time::timeout(DEADLINE, child.wait_with_output()).await;
    let o = o.unwrap().unwrap();
    assert!(o.status.success());
    let t = String::from_utf8(o.stdout).unwrap();
    let t = t.strip_suffix('\n').unwrap();
    assert!(t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(stderr.next_line().await.unwrap(), None);

    // The process has ended; its lease has not.
    let o = d.stw(&["reset", B, "--token", t]).await;
    assert!(o.status.success(), "{o:?}");
    d.release(t).await;

    // A free board is claimed at once, and nothing else is printed.
    let o = d.stw(&["claim", B, "--wait"]).await;
    assert!(o.status.success() && o.stderr.is_empty(), "{o:?}");
    let t = String::from_utf8(o.stdout).unwrap();
    d.release(t.trim_end()).await;
}

#[tokio::test]
async fn time_limit_exits_3() {
    let d = start().await;
    d.claim(&["--holder", "alice"]).await;
    let o = d.stw(&["claim", B, "--wait", "1s"]).await;
    assert_eq!(o.status.code(), Some(3));
    assert!(o.stdout.is_empty());
    let stderr = String::from_utf8(o.stderr).unwrap();
    let last = stderr.lines().last().unwrap();
    assert!(last.starts_with("stw: busy, held by alice ("), "{stderr}");
    assert!(!last.contains("waiting"), "{stderr}");
}

#[tokio::test]
async fn ended_by_a_signal_leaves_the_line() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (mut child, _stderr) = d.waiter().await;
    // Not SIGINT: a test run in the background (`cargo test &`) has it ignored.
    signal(&child, "-TERM").await;
    assert!(!child.wait().await.unwrap().success());
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.release(&t).await;
    d.claim(&["--holder", "bob"]).await;
}

#[tokio::test]
async fn killed_at_the_grant_frees_the_board() {
    let d = start().await;
    let t = d.claim(&["--holder", "alice"]).await;
    let (mut child, _stderr) = d.waiter().await;
    // Stopped, it cannot take the lease it is granted.
    signal(&child, "-STOP").await;
    d.release(&t).await;
    d.until("held by waiter").await;
    child.kill().await.unwrap();
    // Its lease would last 10 minutes.
    d.until("attached  -").await;
    d.claim(&["--holder", "bob"]).await;
}
