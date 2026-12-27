//! End-to-end tests: the real client and MCP server against the real stellwerkd, on fake
//! hardware. Nothing here touches USB.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::json;
use stellwerk_proto::{self as proto, ErrorBody, LineEvent, ReadPolicy, WaitState};
use stellwerkd::fake::{Behaviour, Fake, TIMING};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::client::{Client, Error, Line};
use crate::mcp;
use crate::names::Config;
use crate::names::tests::Home;
use crate::tests::McpClient;

const B: &str = "02:00:00:00:00:01";
/// Generous, for loaded CI machines; waits end as soon as their condition holds.
const DEADLINE: Duration = Duration::from_secs(10);

struct Daemon {
    c: Client,
    fake: Fake,
    path: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    served: JoinHandle<std::io::Result<()>>,
}

/// Run stellwerkd on `devices` and a fresh socket; with `auto`, it attaches them.
fn start(devices: &[(&str, u32, Behaviour)], auto: bool) -> Daemon {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("stw-e2e-{}-{n}.sock", std::process::id()));
    let fake = Fake::default();
    fake.world().devices = devices
        .iter()
        .map(|(s, k, b)| (s.to_string(), *k, *b))
        .collect();
    let (stop, served) = run(&path, &fake, auto);
    Daemon {
        c: Client::new(path.clone()).unwrap(),
        fake,
        path,
        stop,
        served,
    }
}

type Running = (Option<oneshot::Sender<()>>, JoinHandle<std::io::Result<()>>);

/// Serve stellwerkd on a fresh socket at `path`.
fn run(path: &Path, fake: &Fake, auto: bool) -> Running {
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = async {
        let _ = stopped.await;
    };
    let served = stellwerkd::serve(listener, fake.clone(), TIMING, auto, false, stopped);
    (Some(stop), tokio::spawn(served))
}

impl Daemon {
    async fn board(&self, id: &str) -> Option<proto::Board> {
        let boards = self.c.boards().await.unwrap();
        boards.into_iter().find(|b| b.id == id)
    }

    async fn wait_attached(&self, id: &str) {
        let attached = || async {
            self.board(id)
                .await
                .is_some_and(|b| b.state == proto::BoardState::Attached)
        };
        until(attached).await;
    }

    async fn claim(&self, holder: &str, read: ReadPolicy, ttl_secs: u64) -> Result<String, Error> {
        let req = proto::ClaimRequest {
            holder: holder.into(),
            purpose: format!("{holder} testing"),
            read,
            ttl_secs,
        };
        Ok(self.c.claim(B, &req).await?.token)
    }

    /// Claim, waiting in line. For a busy board, `place` is the expected place.
    async fn wait(&self, holder: &str, ttl_secs: u64, limit: Option<u64>, place: usize) -> Line {
        let mut line = self.try_wait(holder, ttl_secs, limit).await.unwrap();
        match line.next().await.unwrap() {
            LineEvent::Waiting { place: p, busy, .. } => {
                assert_eq!((p, busy.code.as_str()), (place, "busy"));
            }
            e => panic!("not waiting: {e:?}"),
        }
        line
    }

    async fn try_wait(
        &self,
        holder: &str,
        ttl_secs: u64,
        limit: Option<u64>,
    ) -> Result<Line, Error> {
        let req = proto::ClaimRequest {
            holder: holder.into(),
            purpose: "waiting".into(),
            read: ReadPolicy::Public,
            ttl_secs,
        };
        self.c.wait_in_line(B, &req, limit).await
    }

    async fn holder(&self) -> Option<String> {
        self.board(B).await?.lease.map(|l| l.holder)
    }

    /// Unplug the board and wait until the daemon has noticed.
    async fn unplug(&self) {
        self.fake.world().devices.clear();
        until(|| async {
            self.board(B)
                .await
                .is_none_or(|b| b.state == proto::BoardState::Absent)
        })
        .await;
    }

    /// Stop the daemon and wait until it has dropped every board.
    async fn shutdown(&mut self) {
        let _ = self.stop.take().unwrap().send(());
        let served = tokio::time::timeout(DEADLINE, &mut self.served).await;
        served.unwrap().unwrap().unwrap();
    }

    /// Stop the daemon and start a new one on the same socket and hardware; every lease
    /// is gone.
    async fn restart(&mut self) {
        // The MCP server renews right after a claim; let that finish first.
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.shutdown().await;
        (self.stop, self.served) = run(&self.path, &self.fake, true);
        self.wait_attached(B).await;
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.served.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Poll `cond` until it holds; panics after [`DEADLINE`].
async fn until<F: Future<Output = bool>>(mut cond: impl FnMut() -> F) {
    let end = tokio::time::Instant::now() + DEADLINE;
    while !cond().await {
        assert!(
            tokio::time::Instant::now() < end,
            "condition not met in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn api(e: Error) -> ErrorBody {
    match e {
        Error::Api(b) => b,
        e => panic!("not an API error: {e}"),
    }
}

/// The end of a wait: the token, or the error.
async fn turn(line: &mut Line) -> Result<String, ErrorBody> {
    let event = tokio::time::timeout(DEADLINE, line.next()).await;
    match event.expect("still waiting").map_err(api)? {
        LineEvent::Granted(r) => Ok(r.token),
        e => panic!("not the end: {e:?}"),
    }
}

/// `line` gets no event for longer than the daemon takes to look again.
async fn still_waiting(line: &mut Line) {
    let event = tokio::time::timeout(Duration::from_millis(500), line.next()).await;
    assert!(event.is_err(), "{event:?}");
}

fn image() -> proto::FlashRequest {
    proto::FlashRequest {
        elf: "/fw/app.elf".into(),
        bootloader: "/fw/bootloader.bin".into(),
        partition_table: "/fw/partitions.csv".into(),
        app_partition: Some("factory".into()),
    }
}

/// Read serial output from `since` until `want` has arrived; returns where it ends.
async fn read_until(c: &Client, token: Option<&str>, mut since: u64, want: &[u8]) -> u64 {
    let mut got = Vec::new();
    let end = tokio::time::Instant::now() + DEADLINE;
    while !got.windows(want.len()).any(|w| w == want) {
        assert!(tokio::time::Instant::now() < end, "serial: got {got:?}");
        let s = c.read_serial(B, token, since, 1000).await.unwrap();
        got.extend(s.data);
        since = s.next;
    }
    since
}

#[tokio::test]
async fn claim_flash_read_release() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let lease = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str(), lease.read),
        ("agent-1", "agent-1 testing", ReadPolicy::Public)
    );

    d.c.flash(B, &t, &image()).await.unwrap();
    d.c.reset(B, &t).await.unwrap();
    d.c.write_serial(B, &t, b"help\n".to_vec()).await.unwrap();
    assert_eq!(
        d.fake.world().log,
        ["flash /fw/app.elf", "reset", "write help\n"]
    );

    d.fake.world().input.extend(b"boot ok\n");
    let next = read_until(&d.c, Some(&t), 0, b"boot ok\n").await;
    // A public lease lets anyone read, without a token.
    assert_eq!(read_until(&d.c, None, 0, b"boot ok\n").await, next);

    d.c.release(B, &t).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn busy_names_holder_and_purpose() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.claim("alice", ReadPolicy::Private, 600).await.unwrap();
    let e = api(d.claim("bob", ReadPolicy::Public, 60).await.unwrap_err());
    assert_eq!(e.code, "busy");
    let lease = e.lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str()),
        ("alice", "alice testing")
    );
    assert!(
        e.message
            .starts_with("busy, held by alice (alice testing, private read, expires in "),
        "{}",
        e.message
    );
    // A private lease keeps its output from everyone else.
    let e = api(d.c.read_serial(B, None, 0, 0).await.unwrap_err());
    assert_eq!(e.code, "busy");
}

#[tokio::test]
async fn control_characters_in_a_claim_become_spaces() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let req = proto::ClaimRequest {
        holder: "al\x1b[31mice".into(),
        purpose: "fix\nAA:02\tä".into(),
        read: ReadPolicy::Public,
        ttl_secs: 60,
    };
    d.c.claim(B, &req).await.unwrap();
    let lease = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!(
        (lease.holder.as_str(), lease.purpose.as_str()),
        ("al [31mice", "fix AA:02 ä")
    );
}

#[tokio::test]
async fn wrong_and_stale_tokens_are_refused() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let wrong = "00".repeat(16);
    let not_held = |e: Error| {
        let e = api(e);
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("not_held", "no live lease for this token")
        );
    };
    not_held(d.c.reset(B, &wrong).await.unwrap_err());
    not_held(d.c.renew(B, &wrong, 60).await.unwrap_err());
    not_held(d.c.release(B, &wrong).await.unwrap_err());

    d.c.release(B, &t).await.unwrap();
    not_held(d.c.renew(B, &t, 60).await.unwrap_err());
    not_held(d.c.flash(B, &t, &image()).await.unwrap_err());
    not_held(d.c.write_serial(B, &t, b"x".to_vec()).await.unwrap_err());
    not_held(d.c.release(B, &t).await.unwrap_err());
    // The stale token stays dead after someone else claims.
    d.claim("agent-2", ReadPolicy::Private, 600).await.unwrap();
    not_held(d.c.renew(B, &t, 60).await.unwrap_err());
    not_held(d.c.reset(B, &t).await.unwrap_err());
    not_held(d.c.flash(B, &t, &image()).await.unwrap_err());
    not_held(d.c.write_serial(B, &t, b"x".to_vec()).await.unwrap_err());
    not_held(d.c.read_serial(B, Some(&t), 0, 0).await.unwrap_err());
    // Nothing reached the board but the private claim's input flush.
    assert!(d.fake.world().log.iter().all(|e| e == "clear input"));
}

#[tokio::test]
async fn lease_expires_and_flash_needs_a_minute() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 30).await.unwrap();
    let e = api(d.c.flash(B, &t, &image()).await.unwrap_err());
    assert_eq!(e.code, "lease_expiring");
    let n = e
        .message
        .strip_prefix("lease expires in ")
        .and_then(|m| m.strip_suffix("s, renew first"))
        .unwrap_or_else(|| panic!("{}", e.message));
    assert!(n.parse::<u64>().unwrap() <= 30);
    d.c.renew(B, &t, 120).await.unwrap();
    d.c.flash(B, &t, &image()).await.unwrap();

    // Renew never shortens: a 1 s renew leaves the flash's 120 s.
    let left = d.c.renew(B, &t, 1).await.unwrap().expires_in_secs;
    assert!(left > 60, "{left}");
    d.c.release(B, &t).await.unwrap();

    // The API's shortest lease is 1 s; nothing renews this one.
    let t = d.claim("agent-1", ReadPolicy::Private, 1).await.unwrap();
    until(|| async { d.board(B).await.unwrap().lease.is_none() }).await;
    let e = api(d.c.reset(B, &t).await.unwrap_err());
    assert_eq!(e.message, "no live lease for this token");
    // Output under the expired private lease is not shown to the next reader.
    d.c.read_serial(B, None, 0, 0).await.unwrap();
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn held_elsewhere_is_explained() {
    let d = start(&[(B, 1, Behaviour::Held)], true);
    until(|| async {
        d.board(B)
            .await
            .is_some_and(|b| b.state == proto::BoardState::HeldElsewhere)
    })
    .await;
    let e = api(d
        .claim("agent-1", ReadPolicy::Public, 60)
        .await
        .unwrap_err());
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("held_elsewhere", "board is held by another process")
    );
    // The other process lets go: the daemon attaches it.
    d.fake.world().devices[0].2 = Behaviour::Ok;
    d.wait_attached(B).await;
    d.claim("agent-1", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn unplug_ends_a_waiting_read() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let c = d.c.clone();
    let poll = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!poll.is_finished(), "the read should wait for output");
    d.fake.world().devices.clear();
    let r = tokio::time::timeout(DEADLINE, poll).await.unwrap().unwrap();
    let e = api(r.unwrap_err());
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("absent", format!("board {B} not present").as_str())
    );
    assert!(d.board(B).await.is_none());
}

#[tokio::test]
async fn shutdown_ends_a_waiting_read_then_daemon_is_unreachable() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    let c = d.c.clone();
    let poll = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!poll.is_finished(), "the read should wait for output");
    d.shutdown().await;
    // The waiting read ends with what there is: nothing.
    let r = tokio::time::timeout(DEADLINE, poll).await.unwrap().unwrap();
    assert!(r.unwrap().data.is_empty());
    assert_eq!(d.fake.world().log.last().unwrap(), "released");

    let e = d.c.reset(B, &t).await.unwrap_err();
    assert!(matches!(&e, Error::Unreachable(p) if *p == d.path), "{e:?}");
    let want = format!(
        "stellwerkd not reachable at {} (is it running? set STELLWERK_SOCKET to use another socket)",
        d.path.display()
    );
    assert_eq!(e.to_string(), want);
}

#[tokio::test]
async fn mcp_against_daemon() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});

    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(
        (
            &boards[0]["id"],
            &boards[0]["state"],
            &boards[0]["claimed_here"]
        ),
        (&json!(B), &json!("attached"), &json!(false))
    );
    let claim = json!({"board": B, "purpose": "fix uart", "private": true});
    let r = m.call("claim_board", claim).await.unwrap();
    let holder = format!("me (mcp {})", std::process::id());
    assert_eq!(
        (&r["lease"]["holder"], &r["lease"]["read"]),
        (&json!(holder), &json!("private"))
    );
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(boards[0]["claimed_here"], true);
    // The board thread drops input from before the private lease on its next loop;
    // wait for it, so it cannot race the flash or eat output sent later.
    let cleared = || async { d.fake.world().log.iter().any(|e| e == "clear input") };
    until(cleared).await;

    // Another agent finds it busy, sees who holds it and why, and cannot read it.
    let mut other = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let e = other
        .call("claim_board", json!({"board": B, "purpose": "x"}))
        .await
        .unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["holder"], &e["lease"]["purpose"]),
        (&json!("busy"), &json!(holder), &json!("fix uart"))
    );
    let e = other.call("serial_read", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "busy");

    let flash = json!({
        "board": B,
        "elf": "/fw/app.elf",
        "bootloader": "/fw/bootloader.bin",
        "partition_table": "/fw/partitions.csv",
        "app_partition": "factory",
    });
    let since = m.call("flash", flash).await.unwrap()["serial_since"].clone();
    d.fake.world().input.extend(b"hello from app\n");
    let read = json!({"board": B, "since": since, "wait_ms": 5000});
    let r = m.call("serial_read", read).await.unwrap();
    assert_eq!(
        (&r["data"], &r["dropped"]),
        (&json!("hello from app\n"), &json!(0))
    );
    // The private claim dropped serial input from before it.
    assert_eq!(d.fake.world().log, ["clear input", "flash /fw/app.elf"]);

    m.call("release_board", b.clone()).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    other
        .call("claim_board", json!({"board": B, "purpose": "next"}))
        .await
        .unwrap();
    // Closing stdin releases what the server still holds.
    other.close().await;
    assert!(d.board(B).await.unwrap().lease.is_none());
    m.close().await;
}

#[tokio::test]
async fn mcp_flash_returns_the_note_or_the_refusal() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    m.call("claim_board", json!({"board": B, "purpose": "ota"}))
        .await
        .unwrap();
    let mut flash = json!(image());
    flash["board"] = B.into();

    for note in ["otadata selected ota_1; cleared it", "warning: otadata"] {
        d.fake.world().flash_note = Some(note.into());
        let r = m.call("flash", flash.clone()).await.unwrap();
        assert_eq!(r, json!({"serial_since": 0, "note": note}));
    }
    let r = m.call("flash", flash.clone()).await.unwrap();
    assert_eq!(r, json!({"serial_since": 0}));

    d.fake.world().refuse_flash = Some("ota_1 would start".into());
    let e = m.call("flash", flash).await.unwrap_err();
    let message = "nothing written, board restarted: ota_1 would start";
    assert_eq!(e, json!({"code": "would_not_start", "message": message}));
    // The lease goes on.
    m.call("reset", json!({"board": B})).await.unwrap();
}

#[tokio::test]
async fn mcp_reports_an_idle_lease_lost() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), Duration::from_secs(1)).await;
    let claim = json!({"board": B, "purpose": "x"});
    m.call("claim_board", claim.clone()).await.unwrap();
    until(|| async { d.board(B).await.unwrap().lease.is_none() }).await;
    let e = m.call("reset", json!({"board": B})).await.unwrap_err();
    let msg = format!("lease on {B} released after 1 s without a tool call; claim_board again");
    assert_eq!(
        (&e["code"], &e["message"]),
        (&json!("lease_lost"), &json!(msg))
    );
    m.call("claim_board", claim).await.unwrap();
    m.close().await;
    assert!(d.board(B).await.unwrap().lease.is_none());
}

#[tokio::test]
async fn mcp_claims_again_after_a_daemon_restart() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});
    let claim = json!({"board": B, "purpose": "x"});
    m.call("claim_board", claim.clone()).await.unwrap();
    d.restart().await;
    let e = m.call("reset", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_held");
    m.call("claim_board", claim.clone()).await.unwrap();
    m.call("reset", b.clone()).await.unwrap();

    // Two claims at once share the new lease; neither finds the other's busy.
    d.restart().await;
    for r in m.call_twice("claim_board", claim.clone()).await {
        r.unwrap();
    }
    m.call("reset", b.clone()).await.unwrap();

    // Someone else was faster: the claim names them, and the old lease is forgotten.
    d.restart().await;
    d.claim("bob", ReadPolicy::Public, 60).await.unwrap();
    let e = m.call("claim_board", claim).await.unwrap_err();
    assert_eq!(
        (&e["code"], &e["lease"]["holder"]),
        (&json!("busy"), &json!("bob"))
    );
    let e = m.call("reset", b).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");
    m.close().await;
}

#[tokio::test]
async fn mcp_refuses_private_on_a_public_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let public = json!({"board": B, "purpose": "x"});
    let private = json!({"board": B, "purpose": "y", "private": true});
    m.call("claim_board", public.clone()).await.unwrap();
    let e = m.call("claim_board", private.clone()).await.unwrap_err();
    assert_eq!(e["code"], "already_claimed");
    // The lease is still there, unchanged.
    let l = d.board(B).await.unwrap().lease.unwrap();
    assert_eq!((l.read, &*l.purpose), (ReadPolicy::Public, "x"));

    m.call("release_board", json!({"board": B})).await.unwrap();
    m.call("claim_board", private).await.unwrap();
    // Leaving `private` out keeps a private lease private.
    let r = m.call("claim_board", public).await.unwrap();
    assert_eq!(r["lease"]["read"], "private");
    m.close().await;
}

#[tokio::test]
async fn mcp_keeps_its_lease_when_release_is_refused() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let mut m = McpClient::start(d.c.clone(), mcp::IDLE).await;
    let b = json!({"board": B});
    m.call("claim_board", json!({"board": B, "purpose": "test"}))
        .await
        .unwrap();
    d.fake.world().hold = true;
    m.start_call("reset", b.clone()).await;
    until(|| async { d.fake.world().started == 1 }).await;
    m.start_call("release_board", b.clone()).await;
    assert_eq!(m.answer().await.unwrap_err()["code"], "running");
    d.fake.world().hold = false;
    m.answer().await.unwrap();
    // The server still has the token.
    m.call("release_board", b).await.unwrap();
    assert!(d.board(B).await.unwrap().lease.is_none());
    m.close().await;
}

#[tokio::test]
async fn disconnect_drops_a_queued_command_and_stops_a_write() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    d.fake.world().hold = true;
    let write = |data: &'static [u8]| {
        let (c, t) = (d.c.clone(), t.clone());
        tokio::spawn(async move { c.write_serial(B, &t, data.to_vec()).await })
    };
    let running = write(b"running");
    until(|| async { d.fake.world().started == 1 }).await;
    let queued = write(b"queued");
    // Nothing shows that the daemon has queued it, so give it a moment.
    tokio::time::sleep(Duration::from_millis(200)).await;
    queued.abort();
    tokio::time::sleep(Duration::from_millis(200)).await;
    running.abort();
    // `hold` is still set: only the disconnect can have ended the write.
    until(|| async { d.c.release(B, &t).await.is_ok() }).await;
    d.fake.world().hold = false;

    let t = d.claim("agent-1", ReadPolicy::Public, 600).await.unwrap();
    d.c.reset(B, &t).await.unwrap();
    assert_eq!(d.fake.world().started, 2);
    assert!(!d.fake.world().log.iter().any(|l| l.starts_with("write")));
}

#[tokio::test]
async fn line_is_served_in_order_and_not_jumped() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut first = d.wait("first", 1, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    let mut third = d.wait("third", 60, None, 3).await;

    d.c.release(B, &t).await.unwrap();
    // The old holder does not get the board back.
    let e = api(d.claim("holder", ReadPolicy::Public, 60).await.unwrap_err());
    assert_eq!(e.code, "busy");

    // After a release.
    let t = turn(&mut first).await.unwrap();
    d.c.renew(B, &t, 1).await.unwrap();
    assert_eq!(d.holder().await.unwrap(), "first");
    // After an expiry, with nobody asking: `first` is not renewed again.
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();
    assert_eq!(d.holder().await.unwrap(), "second");
    d.c.release(B, &t).await.unwrap();
    turn(&mut third).await.unwrap();
}

#[tokio::test]
async fn free_board_with_a_line_is_busy() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut line = d.wait("first", 60, None, 1).await;
    // Unplugged, so that `first` cannot take it, and back in one step of discovery.
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    let e = loop {
        let e = api(d.claim("jumper", ReadPolicy::Public, 60).await.unwrap_err());
        if !["absent", "hardware"].contains(&e.code.as_str()) {
            break e;
        }
    };
    assert_eq!(e.code, "busy");
    turn(&mut line).await.unwrap();
}

#[tokio::test]
async fn line_waits_for_a_running_operation() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 1).await.unwrap();
    d.fake.world().hold = true;
    let c = d.c.clone();
    let reset = tokio::spawn(async move { c.reset(B, &t).await });
    until(|| async { d.fake.world().started == 1 }).await;
    let mut line = d.wait("first", 60, None, 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    // The lease has run out, the reset still runs.
    still_waiting(&mut line).await;
    assert_eq!(d.holder().await.unwrap(), "holder");
    d.fake.world().hold = false;
    turn(&mut line).await.unwrap();
    reset.await.unwrap().unwrap();
}

#[tokio::test]
async fn wait_limit_ends_as_busy() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let begun = tokio::time::Instant::now();
    let mut line = d.wait("first", 60, Some(1), 1).await;
    let e = turn(&mut line).await.unwrap_err();
    assert!(begun.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        (e.code.as_str(), e.lease.unwrap().holder),
        ("busy", "holder".into())
    );
    // It has left the line.
    d.c.release(B, &t).await.unwrap();
    let t = d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();

    // The same code if the board is unplugged by then.
    let mut line = d.wait("first", 60, Some(1), 1).await;
    d.unplug().await;
    let e = turn(&mut line).await.unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("busy", format!("board {B} not present").as_str())
    );
    d.c.release(B, &t).await.unwrap();
}

#[tokio::test]
async fn flash_that_wrote_nothing_disturbs_no_other_client() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut line = d.wait("first", 60, None, 1).await;
    // As `stw monitor` reads.
    let c = d.c.clone();
    let monitor = tokio::spawn(async move { c.read_serial(B, None, 0, 20_000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    d.fake.world().fail_before_write = Some("broken".into());
    let e = api(d.c.flash(B, &t, &image()).await.unwrap_err());
    assert_eq!(e.message, "nothing written, board restarted: broken");
    still_waiting(&mut line).await;
    assert!(!monitor.is_finished(), "{:?}", monitor.await);
    d.fake.world().input.extend(b"old app\n");
    assert_eq!(monitor.await.unwrap().unwrap().data, b"old app\n");
    assert_eq!(d.holder().await.unwrap(), "holder");

    d.c.release(B, &t).await.unwrap();
    turn(&mut line).await.unwrap();
    assert_eq!(d.fake.world().attaches, 1);
}

#[tokio::test]
async fn disconnect_leaves_the_line() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let first = d.wait("first", 60, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    drop(first);
    // Only `second` is left in front of `third`.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let third = d.wait("third", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();
    drop(third);
    tokio::time::sleep(Duration::from_millis(200)).await;
    d.c.release(B, &t).await.unwrap();
    d.claim("agent-2", ReadPolicy::Public, 60).await.unwrap();
}

#[tokio::test]
async fn disconnect_at_the_grant_releases_the_lease() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    // `gone` never reads its grant.
    let gone = d.wait("gone", 600, None, 1).await;
    let mut next = d.wait("next", 600, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    until(|| async { d.holder().await.as_deref() == Some("gone") }).await;
    drop(gone);
    let t = turn(&mut next).await.unwrap();
    // Confirmed by a renew: the lease outlives the connection.
    d.c.renew(B, &t, 600).await.unwrap();
    drop(next);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.holder().await.unwrap(), "next");
    d.c.release(B, &t).await.unwrap();

    // The same for a board that was free at once.
    let mut line = d.try_wait("gone", 600, None).await.unwrap();
    turn(&mut line).await.unwrap();
    drop(line);
    until(|| async { d.holder().await.is_none() }).await;
}

#[tokio::test]
async fn wait_refuses_at_once_what_cannot_work() {
    let d = start(&[(B, 1, Behaviour::Unsupported)], true);
    let code = |r: Result<Line, Error>| api(r.err().unwrap()).code;
    until(|| async {
        let b = d.board(B).await;
        b.is_some_and(|b| b.state == proto::BoardState::Unsupported)
    })
    .await;
    assert_eq!(code(d.try_wait("a", 60, None).await), "unsupported");

    let d = start(&[], true);
    assert_eq!(code(d.try_wait("a", 60, None).await), "absent");

    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    assert_eq!(code(d.try_wait("a", 601, None).await), "invalid_ttl");
}

#[tokio::test]
async fn unplug_keeps_the_line_and_detach_ends_it() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut first = d.wait("first", 60, None, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    still_waiting(&mut first).await;
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    let t = turn(&mut first).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    // A detach right after a release does not take the board from the next in line.
    d.c.release(B, &t).await.unwrap();
    assert_eq!(api(d.c.detach(B).await.unwrap_err()).code, "busy");
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    // Replugged, but another process holds it: a detach ends the wait.
    d.unplug().await;
    d.fake.world().devices = vec![(B.into(), 3, Behaviour::Held)];
    until(|| async {
        let b = d.board(B).await;
        b.is_some_and(|b| b.state == proto::BoardState::HeldElsewhere)
    })
    .await;
    // It is connected and in use, so joining works: under a lease, and behind a line.
    let mut third = d.wait("third", 60, None, 1).await;
    d.c.release(B, &t).await.unwrap();
    let mut fourth = d.wait("fourth", 60, None, 2).await;
    still_waiting(&mut third).await;
    d.c.detach(B).await.unwrap();
    for line in [&mut third, &mut fourth] {
        let e = turn(line).await.unwrap_err();
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("detached", "board is detached, attach it first")
        );
    }
}

#[tokio::test]
async fn shutdown_ends_a_wait_but_not_a_flash() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    d.fake.world().hold = true;
    let c = d.c.clone();
    let flash = tokio::spawn(async move { c.flash(B, &t, &image()).await });
    until(|| async { d.fake.world().started == 1 }).await;
    let mut line = d.wait("first", 60, None, 1).await;
    let _ = d.stop.take().unwrap().send(());
    let e = turn(&mut line).await.unwrap_err();
    assert_eq!(
        (e.code.as_str(), e.message.as_str()),
        ("shutting_down", "daemon is shutting down")
    );
    assert!(!flash.is_finished() && !d.served.is_finished());
    d.fake.world().hold = false;
    flash.await.unwrap().unwrap();
    let served = tokio::time::timeout(DEADLINE, &mut d.served).await;
    served.unwrap().unwrap().unwrap();
    assert!(d.fake.world().log.contains(&"flash /fw/app.elf".into()));
}

fn claim_waiting() -> serde_json::Value {
    json!({"board": B, "purpose": "test fix", "wait": true})
}

/// An MCP server that holds a board for `turn_secs` when its turn has come.
async fn mcp_with_turn(d: &Daemon, turn_secs: u64) -> McpClient {
    let mut s = mcp::Server::new(d.c.clone(), Config::default(), "me", mcp::IDLE);
    s.turn_secs = turn_secs;
    McpClient::serve(s).await
}

/// claim_board, waiting in line at `place`; returns the wait id.
async fn mcp_wait(m: &mut McpClient, place: usize) -> String {
    let r = m.call("claim_board", claim_waiting()).await.unwrap();
    assert_eq!(r["waiting"]["place"], place, "{r}");
    r["waiting"]["wait"].as_str().unwrap().to_owned()
}

impl Daemon {
    async fn wait_state(&self, wait: &str) -> Result<WaitState, ErrorBody> {
        let w = self.c.wait(wait).await.map_err(api)?;
        assert_eq!(w.board, B);
        Ok(w.state)
    }

    async fn until_granted(&self, wait: &str) {
        let granted = || async { matches!(self.wait_state(wait).await, Ok(WaitState::Granted(_))) };
        until(granted).await;
    }
}

#[tokio::test]
async fn mcp_waits_in_line_and_takes_its_turn() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 2).await;

    // Two calls at once share one place.
    let [a, b] = m.call_twice("claim_board", claim_waiting()).await;
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a["waiting"]["wait"], b["waiting"]["wait"]);
    assert_eq!(a["waiting"]["busy"]["lease"]["holder"], "holder");
    let next = a["next"].as_str().unwrap();
    assert!(next.contains("held for you for 2 s: call claim_board to take it, or release_board if you no longer need it. release_board also leaves the line"), "{next}");
    let wait = a["waiting"]["wait"].as_str().unwrap();
    let mut second = d.wait("second", 60, None, 2).await;
    // Asking again, also without `wait`, neither loses nor doubles the place.
    assert_eq!(mcp_wait(&mut m, 1).await, wait);
    let plain = json!({"board": B, "purpose": "x"});
    let r = m.call("claim_board", plain).await.unwrap();
    assert_eq!(r["waiting"]["wait"], wait);
    let state = d.wait_state(wait).await.unwrap();
    assert!(
        matches!(&state, WaitState::Waiting { place: 1, busy } if busy.code == "busy"),
        "{state:?}"
    );
    // Waiting blocks nothing else.
    let e = m.call("reset", json!({"board": B})).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");
    let other = json!({"board": OTHER, "purpose": "x"});
    m.call("claim_board", other).await.unwrap();

    d.c.release(B, &t).await.unwrap();
    let text = tokio::time::timeout(DEADLINE, crate::wait(&d.c, wait, &Config::default())).await;
    let text = text.unwrap().unwrap();
    assert!(
        text.starts_with(&format!("{B} is held for you for ")),
        "{text}"
    );
    assert!(
        text.ends_with(
            " s: call claim_board to take it, or release_board if you no longer need it"
        )
    );
    let r = m.call("claim_board", claim_waiting()).await.unwrap();
    assert_eq!(r["lease"]["purpose"], "test fix");
    // Taken, the lease outlasts the turn, and a late `stw wait` still finds it.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    m.call("reset", json!({"board": B})).await.unwrap();
    d.until_granted(wait).await;

    m.call("release_board", json!({"board": B})).await.unwrap();
    turn(&mut second).await.unwrap();
    let gone = || async { d.wait_state(wait).await.is_err_and(|e| e.code == "no_wait") };
    until(gone).await;
    m.close().await;
}

#[tokio::test]
async fn mcp_turn_not_taken_goes_to_the_next() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 1).await;
    let wait = mcp_wait(&mut m, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    let t = turn(&mut second).await.unwrap();
    d.c.renew(B, &t, 60).await.unwrap();

    let e = crate::wait(&d.c, &wait, &Config::default())
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), format!("your turn on {B} has passed"));
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    let msg = format!("your turn on {B} has passed; claim_board again to join the line");
    assert_eq!(
        (&e["code"], &e["message"]),
        (&json!("turn_passed"), &json!(msg))
    );
    // Said once; the next call joins at the back.
    let _third = d.wait("third", 60, None, 1).await;
    assert_ne!(mcp_wait(&mut m, 2).await, wait);
    m.close().await;
}

#[tokio::test]
async fn mcp_release_gives_up_the_place_or_the_turn() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let b = json!({"board": B});

    let wait = mcp_wait(&mut m, 1).await;
    m.call("release_board", b.clone()).await.unwrap();
    // Gone when the answer comes, so a new claim does not meet its own old place.
    assert_eq!(d.wait_state(&wait).await.unwrap_err().code, "no_wait");
    let e = m.call("release_board", b.clone()).await.unwrap_err();
    assert_eq!(e["code"], "not_claimed");

    // The turn would last 2 minutes; the next in line does not wait for that.
    let wait = mcp_wait(&mut m, 1).await;
    let mut second = d.wait("second", 60, None, 2).await;
    d.c.release(B, &t).await.unwrap();
    d.until_granted(&wait).await;
    still_waiting(&mut second).await;
    m.call("release_board", b).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(2), turn(&mut second)).await;
    let t = next.expect("not at once").unwrap();

    // Nobody else waits: free when the answer comes.
    let wait = mcp_wait(&mut m, 1).await;
    d.c.release(B, &t).await.unwrap();
    d.until_granted(&wait).await;
    m.call("release_board", json!({"board": B})).await.unwrap();
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    m.close().await;
}

#[tokio::test]
async fn mcp_session_end_gives_up_the_place_and_the_turn() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let first = mcp_wait(&mut m, 1).await;
    let mut n = mcp_with_turn(&d, 120).await;
    let second = mcp_wait(&mut n, 2).await;
    m.close().await;
    let next = || async {
        matches!(
            d.wait_state(&second).await,
            Ok(WaitState::Waiting { place: 1, .. })
        )
    };
    until(next).await;
    assert_eq!(d.wait_state(&first).await.unwrap_err().code, "no_wait");

    d.c.release(B, &t).await.unwrap();
    d.until_granted(&second).await;
    n.close().await;
    until(|| async { d.holder().await.is_none() }).await;
}

#[tokio::test]
async fn mcp_reports_a_lost_place_once() {
    let mut d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    let mut m = mcp_with_turn(&d, 120).await;
    let wait = mcp_wait(&mut m, 1).await;

    // An unplugged board keeps the place, and then the turn.
    d.unplug().await;
    d.c.release(B, &t).await.unwrap();
    let state = d.wait_state(&wait).await.unwrap();
    assert!(
        matches!(&state, WaitState::Waiting { place: 1, busy } if busy.code == "absent"),
        "{state:?}"
    );
    assert_eq!(mcp_wait(&mut m, 1).await, wait);
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    d.until_granted(&wait).await;
    d.unplug().await;
    d.until_granted(&wait).await;
    m.call("release_board", json!({"board": B})).await.unwrap();
    until(|| async { d.holder().await.is_none() }).await;

    // A detach ends the wait; so does a daemon restart.
    let lost = |e: serde_json::Value, why: &str| {
        let msg = format!("your place in line for {B} is gone: {why}; claim_board again");
        assert_eq!(
            (&e["code"], &e["message"]),
            (&json!("wait_lost"), &json!(msg))
        );
    };
    d.fake.world().devices = vec![(B.into(), 3, Behaviour::Ok)];
    d.wait_attached(B).await;
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    mcp_wait(&mut m, 1).await;
    d.unplug().await;
    d.fake.world().devices = vec![(B.into(), 4, Behaviour::Held)];
    d.c.release(B, &t).await.unwrap();
    until(|| async { d.c.detach(B).await.is_ok() }).await;
    let e = loop {
        match m.call("claim_board", claim_waiting()).await {
            Ok(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => break e,
        }
    };
    lost(e, "board is detached, attach it first");
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    assert_eq!(e["code"], "detached");

    d.fake.world().devices = vec![(B.into(), 5, Behaviour::Ok)];
    d.wait_attached(B).await;
    d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    mcp_wait(&mut m, 1).await;
    d.restart().await;
    let e = m.call("claim_board", claim_waiting()).await.unwrap_err();
    lost(e, "daemon is shutting down");
    m.call("claim_board", claim_waiting()).await.unwrap();
    m.close().await;
}

/// An MCP server with the names in `h`.
async fn mcp_with_names(d: &Daemon, h: &Home) -> McpClient {
    let s = mcp::Server::new(d.c.clone(), h.get(), "me", mcp::IDLE);
    McpClient::serve(s).await
}

#[tokio::test]
async fn mcp_takes_a_name_or_a_serial() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let h = Home::new();
    let mut m = mcp_with_names(&d, &h).await;
    let named = json!({"board": "sensor-board", "purpose": "test"});
    let e = m.call("claim_board", named.clone()).await.unwrap_err();
    assert_eq!(e["code"], "bad_request");
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(boards[0].get("name"), None);

    // Written while the server runs. The name and the serial are one board and one lease.
    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let r = m.call("claim_board", named.clone()).await.unwrap();
    assert_eq!(r["board"], B);
    let boards = m.call("list_boards", json!({})).await.unwrap();
    assert_eq!(
        (&boards[0]["name"], &boards[0]["claimed_here"]),
        (&json!("sensor-board"), &json!(true))
    );
    m.call("reset", json!({"board": B})).await.unwrap();
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    m.call("flash", flash).await.unwrap();
    let write = json!({"board": "sensor-board", "data": "x"});
    m.call("serial_write", write).await.unwrap();
    m.call("serial_read", json!({"board": "sensor-board"}))
        .await
        .unwrap();

    // A broken file stops the names, not the serial number.
    h.config("broken");
    let e = m.call("reset", named.clone()).await.unwrap_err();
    assert_eq!(e["code"], "bad_request");
    m.call("list_boards", json!({})).await.unwrap();
    m.call("release_board", json!({"board": B})).await.unwrap();
    assert!(d.holder().await.is_none());

    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let e = m.call("reset", named).await.unwrap_err();
    let msg = format!("no lease on sensor-board ({B}) here; claim_board first");
    assert_eq!(e, json!({"code": "not_claimed", "message": msg}));
    m.close().await;
}

#[tokio::test]
async fn mcp_names_a_board_that_is_not_there() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    let h = Home::new();
    h.config(&format!("[boards]\nsensor-board = \"{B}\"\n"));
    let mut m = mcp_with_names(&d, &h).await;
    let claim = json!({"board": "sensor-board", "purpose": "test", "wait": true});
    let named = format!("board sensor-board ({B}) not present");
    let absent = json!({"code": "absent", "message": named});

    // While it waits, and while it holds the board.
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    m.call("claim_board", claim.clone()).await.unwrap();
    d.unplug().await;
    let r = m.call("claim_board", claim.clone()).await.unwrap();
    assert_eq!(r["waiting"]["busy"], absent);
    d.c.release(B, &t).await.unwrap();
    m.call("release_board", claim.clone()).await.unwrap();
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    d.wait_attached(B).await;
    m.call("claim_board", claim.clone()).await.unwrap();
    d.unplug().await;
    let mut args = json!(image());
    args["board"] = "sensor-board".into();
    args["data"] = "x".into();
    for tool in ["flash", "reset", "serial_read", "serial_write"] {
        let e = m.call(tool, args.clone()).await.unwrap_err();
        assert_eq!(e, absent, "{tool}");
    }
    m.call("release_board", claim.clone()).await.unwrap();

    for wait in [true, false] {
        let claim = json!({"board": "sensor-board", "purpose": "test", "wait": wait});
        assert_eq!(m.call("claim_board", claim).await.unwrap_err(), absent);
    }
    // Without a name, only the serial number.
    h.config("");
    let e = m.call("claim_board", json!({"board": B, "purpose": "test"}));
    let message = format!("board {B} not present");
    assert_eq!(e.await.unwrap_err()["message"], json!(message));
    m.close().await;
}

fn moved_once(old: &str, new: &str) -> serde_json::Value {
    let msg = format!("sensor-board is now {new}, it was {old}; call again if you mean {new}");
    json!({"code": "name_moved", "message": msg})
}

/// The agent has the board that the name means now, so nothing else stops a flash.
#[tokio::test]
async fn mcp_says_once_that_a_name_moved() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let h = Home::new();
    let names = |sensor: &str, display: &str| {
        h.config(&format!(
            "[boards]\nsensor-board = \"{sensor}\"\ndisplay-board = \"{display}\"\n"
        ))
    };
    let claim = |board: &str| json!({"board": board, "purpose": "test"});
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    let flashed = || format!("{:?}", d.fake.world().log).contains("flash");

    // Known only from the list; both boards are claimed by serial.
    names(B, OTHER);
    let mut m = mcp_with_names(&d, &h).await;
    m.call("list_boards", json!({})).await.unwrap();
    m.call("claim_board", claim(B)).await.unwrap();
    m.call("claim_board", claim(OTHER)).await.unwrap();
    names(OTHER, B);
    let e = m.call("flash", flash.clone()).await.unwrap_err();
    assert_eq!(e, moved_once(B, OTHER));
    assert!(!flashed());
    // Listed again, the agent knows.
    names(B, OTHER);
    m.call("list_boards", json!({})).await.unwrap();
    m.call("reset", claim("sensor-board")).await.unwrap();
    m.close().await;

    // The lease by that name is lost, and the agent has not heard of it yet.
    let idle = Duration::from_secs(1);
    let s = mcp::Server::new(d.c.clone(), h.get(), "me", idle);
    let mut m = McpClient::serve(s).await;
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    until(|| async { d.holder().await.is_none() }).await;
    m.call("claim_board", claim(OTHER)).await.unwrap();
    names(OTHER, B);
    let e = m.call("flash", flash).await.unwrap_err();
    assert_eq!(e, moved_once(B, OTHER));
    assert!(!flashed());
    m.close().await;
    names(B, OTHER);

    // Swapped after a release, both names work, also while the other board is held.
    let mut m = mcp_with_names(&d, &h).await;
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    m.call("release_board", claim("sensor-board"))
        .await
        .unwrap();
    names(OTHER, B);
    m.call("claim_board", claim("display-board")).await.unwrap();
    let e = m.call("claim_board", claim("sensor-board")).await;
    assert_eq!(e.unwrap_err(), moved_once(B, OTHER));
    m.call("claim_board", claim("sensor-board")).await.unwrap();
    m.close().await;
}

#[tokio::test]
async fn mcp_refuses_a_name_that_moved() {
    const OTHER: &str = "02:00:00:00:00:02";
    let d = start(&[(B, 1, Behaviour::Ok), (OTHER, 2, Behaviour::Ok)], true);
    d.wait_attached(B).await;
    d.wait_attached(OTHER).await;
    let h = Home::new();
    let name = |serial: &str| h.config(&format!("[boards]\nsensor-board = \"{serial}\"\n"));
    let mut m = mcp_with_names(&d, &h).await;
    let claim = json!({"board": "sensor-board", "purpose": "test", "wait": true});
    let mut flash = json!(image());
    flash["board"] = "sensor-board".into();
    let msg = format!(
        "sensor-board is now {OTHER}, but you have {B} by that name; release_board {B} first"
    );
    let moved = json!({"code": "name_moved", "message": msg});

    // The agent holds both boards, so nothing else would stop the flash.
    name(B);
    m.call("claim_board", claim.clone()).await.unwrap();
    m.call("claim_board", json!({"board": OTHER, "purpose": "test"}))
        .await
        .unwrap();
    name(OTHER);
    for (tool, args) in [
        ("flash", &flash),
        ("claim_board", &claim),
        ("release_board", &claim),
    ] {
        assert_eq!(m.call(tool, args.clone()).await.unwrap_err(), moved);
    }
    assert!(!format!("{:?}", d.fake.world().log).contains("flash"));
    assert!(d.holder().await.is_some());
    m.call("release_board", json!({"board": B})).await.unwrap();
    m.call("flash", flash.clone()).await.unwrap();

    // The same while it waits: the place in line stays with the first board.
    let t = d.claim("holder", ReadPolicy::Public, 600).await.unwrap();
    name(B);
    m.call("release_board", json!({"board": OTHER}))
        .await
        .unwrap();
    let e = m.call("claim_board", claim.clone()).await.unwrap_err();
    assert_eq!(e, moved_once(OTHER, B));
    let r = m.call("claim_board", claim.clone()).await.unwrap();
    assert_eq!(r["waiting"]["board"], B);
    let wait = r["waiting"]["wait"].as_str().unwrap();
    name(OTHER);
    assert_eq!(m.call("claim_board", claim).await.unwrap_err(), moved);
    d.c.release(B, &t).await.unwrap();
    d.until_granted(wait).await;
    name(B);
    let text = crate::wait(&d.c, wait, &h.get()).await.unwrap();
    let want = format!("sensor-board ({B}) is held for you for ");
    assert!(text.starts_with(&want), "{text}");
    m.close().await;
}
