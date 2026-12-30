//! `stw monitor`: tail a board's serial output, send stdin lines to it.

use std::io::Write;
use std::time::Duration;

use stellwerk_proto::{ClaimRequest, ReadPolicy};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::client::{self, Client, Error};
use crate::lease;

/// How long one serial read waits for output; below the daemon's 25 s cap.
const WAIT_MS: u64 = 20_000;
/// Pause before a refused release is tried again.
const RETRY: Duration = Duration::from_millis(100);
/// Pause before reading the terminal is tried again while in the background.
const TTY_RETRY: Duration = Duration::from_millis(500);
/// Longest the exit waits for the lease to be released.
const RELEASE: Duration = Duration::from_secs(5);

/// The lease monitor works under.
pub enum Lease {
    /// A lease the caller holds; monitor leaves it as it is on exit.
    Token(String),
    /// Claim one (TTL [`lease::TTL_SECS`]) and release it on exit.
    Claim(ClaimRequest),
}

/// Runs under `lease`. A board busy under a public lease, or free but with others waiting
/// in line for it (then `busy` has no lease), is tailed read-only.
/// Shows output from now on, not what was buffered.
/// Ends on Ctrl-C or SIGTERM, also while the daemon has not answered a request. Stdin
/// EOF only stops sending. In the background, as in `stw monitor B > log &`, it keeps
/// logging and reads the terminal again after `fg`.
pub async fn run(c: &Client, id: &str, lease: Lease) -> crate::Result<()> {
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let stop = async {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
    };
    tokio::pin!(stop);
    let (token, owned) = match lease {
        Lease::Token(t) => (Some(t), false),
        Lease::Claim(claim) => {
            let claimed = tokio::select! {
                r = c.claim(id, &claim) => r,
                // If the daemon still grants it, the lease ends after its short TTL.
                () = &mut stop => return Ok(()),
            };
            match claimed {
                Ok(r) => (Some(r.token), true),
                Err(Error::Api(b))
                    if b.code == "busy"
                        && b.lease
                            .as_ref()
                            .is_none_or(|l| l.read == ReadPolicy::Public) =>
                {
                    eprintln!("stw: {}; tailing read-only", b.message);
                    (None, false)
                }
                Err(e) => return Err(e.into()),
            }
        }
    };

    let renew = async {
        match &token {
            Some(t) => lease::keep(c, id, t).await,
            None => std::future::pending().await,
        }
    };
    let mut lost = false;
    let result = tokio::select! {
        e = renew => {
            lost = true;
            Err(e)
        }
        () = &mut stop => Ok(()),
        r = relay(c, id, token.as_deref()) => r,
    };
    if owned
        && !lost
        && let Some(t) = &token
    {
        release(c, id, t).await;
    }
    Ok(result?)
}

/// Shows output and sends stdin lines, side by side: neither waits for the other.
/// Ends on an error or when stdout closes.
async fn relay(c: &Client, id: &str, token: Option<&str>) -> client::Result<()> {
    // u64::MAX is clamped to the end of the buffer: this read only learns where output
    // ends now. Before any input is sent, so its answers are shown.
    let mut since = c.read_serial(id, token, u64::MAX, 0).await?.next;

    // A plain thread: a tokio stdin read would hold up runtime shutdown until Enter.
    let (tx, mut lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        // Reading the terminal in the background would stop the whole process. With the
        // signal ignored, the read fails with EIO instead.
        // SAFETY: SIG_IGN installs no handler, and nothing else here uses SIGTTIN.
        unsafe { libc::signal(libc::SIGTTIN, libc::SIG_IGN) };
        for line in std::io::stdin().lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::EIO) => std::thread::sleep(TTY_RETRY),
                Err(_) => break,
            }
        }
    });
    let input = async {
        while let Some(l) = lines.recv().await {
            match token {
                Some(t) => match c.write_serial(id, t, format!("{l}\n").into_bytes()).await {
                    Err(Error::Api(b)) if matches!(&*b.code, "port_in_use" | "guarded") => {
                        eprintln!("stw: input not sent: {}", b.message);
                    }
                    r => r?,
                },
                None => eprintln!("stw: read-only, no lease: input not sent"),
            }
        }
        std::future::pending().await
    };
    let output = async {
        loop {
            let s = c.read_serial(id, token, since, WAIT_MS).await?;
            let mut out = std::io::stdout().lock();
            if out.write_all(&s.data).and_then(|()| out.flush()).is_err() {
                return Ok(()); // stdout closed, as by `stw monitor | head`
            }
            since = s.next;
        }
    };
    tokio::select! {
        r = input => r,
        r = output => r,
    }
}

/// Releases the lease, for at most [`RELEASE`]. The daemon may refuse while an operation
/// runs, such as a write this exit cut off, so a refused release is tried again.
async fn release(c: &Client, id: &str, token: &str) {
    let mut why = "no answer".to_string();
    let released = tokio::time::timeout(RELEASE, async {
        loop {
            match c.release(id, token).await {
                Err(Error::Api(b)) if b.code != "not_held" => why = b.message,
                r => return r,
            }
            tokio::time::sleep(RETRY).await;
        }
    })
    .await;
    match released {
        Ok(Ok(())) => return,
        Ok(Err(e)) => why = e.to_string(),
        Err(_) => {}
    }
    eprintln!(
        "stw: release: {why}; the lease ends within {} s",
        lease::TTL_SECS
    );
}
