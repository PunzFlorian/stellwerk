//! `stw monitor`: tail a board's serial output, send stdin lines to it.

use std::io::Write;

use stellwerk_proto::{ClaimRequest, ReadPolicy};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::client::{Client, Error};
use crate::lease;

/// How long one serial read waits for output; below the daemon's 25 s cap.
const WAIT_MS: u64 = 20_000;

/// The lease monitor works under.
pub enum Lease {
    /// A lease the caller holds; monitor leaves it as it is on exit.
    Token(String),
    /// Claim one (TTL [`lease::TTL_SECS`]) and release it on exit.
    Claim(ClaimRequest),
}

/// Runs under `lease`. A board busy under a public lease is tailed read-only.
/// Shows output from now on, not what was buffered.
/// Ends on Ctrl-C or SIGTERM; stdin EOF only stops sending, so `stw monitor B > log &`
/// keeps logging.
pub async fn run(c: &Client, id: &str, lease: Lease) -> crate::Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let (token, owned) = match lease {
        Lease::Token(t) => (Some(t), false),
        Lease::Claim(claim) => match c.claim(id, &claim).await {
            Ok(r) => (Some(r.token), true),
            Err(Error::Api(b))
                if b.code == "busy"
                    && b.lease
                        .as_ref()
                        .is_some_and(|l| l.read == ReadPolicy::Public) =>
            {
                eprintln!("stw: {}; tailing read-only", b.message);
                (None, false)
            }
            Err(e) => return Err(e.into()),
        },
    };

    // A plain thread: a tokio stdin read would hold up runtime shutdown until Enter.
    let (tx, mut lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let renew = async {
        match &token {
            Some(t) => lease::keep(c, id, t).await,
            None => std::future::pending().await,
        }
    };
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(renew, ctrl_c);
    // u64::MAX is clamped to the end of the buffer: the first read, without waiting,
    // only learns where output ends now.
    let mut since = u64::MAX;
    let mut stdin_open = true;
    let mut lost = false;
    let result = loop {
        tokio::select! {
            e = &mut renew => {
                lost = true;
                break Err(e);
            }
            _ = &mut ctrl_c => break Ok(()),
            _ = term.recv() => break Ok(()),
            line = lines.recv(), if stdin_open => match (line, &token) {
                (None, _) => stdin_open = false,
                (Some(l), Some(t)) => {
                    if let Err(e) = c.write_serial(id, t, format!("{l}\n").into_bytes()).await {
                        break Err(e);
                    }
                }
                (Some(_), None) => eprintln!("stw: read-only, no lease: input not sent"),
            },
            r = c.read_serial(
                id,
                token.as_deref(),
                since,
                if since == u64::MAX { 0 } else { WAIT_MS },
            ) => match r {
                Ok(s) => {
                    let mut out = std::io::stdout().lock();
                    if out.write_all(&s.data).and_then(|()| out.flush()).is_err() {
                        break Ok(()); // stdout closed, as by `stw monitor | head`
                    }
                    since = s.next;
                }
                Err(e) => break Err(e),
            },
        }
    };
    if owned
        && !lost
        && let Some(t) = &token
        && let Err(e) = c.release(id, t).await
    {
        eprintln!("stw: release: {e}");
    }
    Ok(result?)
}
