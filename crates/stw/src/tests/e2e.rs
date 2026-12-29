//! End-to-end tests: the real client and MCP server against the real stellwerkd, on fake
//! hardware. Nothing here touches USB. This file holds the setup that they share.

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

mod client;
mod guard;
mod mcp_names;
mod mcp_session;
mod mcp_waiting;
mod waiting;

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
        let _ = std::fs::remove_dir_all(self.path.with_extension("ports"));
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
