//! End-to-end tests: the real client and MCP server against the real stellwerkd, on fake
//! hardware. Nothing here touches USB.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::json;
use stellwerk_proto::{self as proto, ErrorBody, ReadPolicy};
use stellwerkd::fake::{Behaviour, Fake, TIMING};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::client::{Client, Error};
use crate::mcp;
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

fn image() -> proto::FlashRequest {
    proto::FlashRequest {
        elf: "/fw/app.elf".into(),
        bootloader: "/fw/bootloader.bin".into(),
        partition_table: "/fw/partitions.csv".into(),
        app_partition: "factory".into(),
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
        ("absent", "board not present")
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
