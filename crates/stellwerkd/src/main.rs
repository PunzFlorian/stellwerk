//! stellwerkd: the only process holding OS claims on boards. Owns leases, serves the API.
//!
//! Usage: `stellwerkd [--attach auto|manual]`. The API listens on a Unix socket at
//! `$STELLWERK_SOCKET`, else `$XDG_RUNTIME_DIR/stellwerk.sock` (Linux) or
//! `$TMPDIR/stellwerk.sock` (macOS).

use std::path::PathBuf;
use std::process::ExitCode;

use stellwerkd::{Timing, hw};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() -> ExitCode {
    match start() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("stellwerkd: {e}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let auto = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] | ["--attach", "auto"] => true,
        ["--attach", "manual"] => false,
        _ => return Err("usage: stellwerkd [--attach auto|manual]".into()),
    };
    // The socket must never exist with wider permissions, not even between bind and chmod.
    // SAFETY: umask only sets the process file mode mask.
    unsafe { libc::umask(0o077) };
    let path = stellwerk_proto::socket_path(|k| std::env::var_os(k), cfg!(target_os = "macos"))?;
    stellwerkd::remove_stale_socket(&path)?;
    tokio::runtime::Runtime::new()?.block_on(run(path, auto))
}

async fn run(path: PathBuf, auto: bool) -> Result<()> {
    let listener = UnixListener::bind(&path)?;
    eprintln!("stellwerkd: listening on {}", path.display());

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let sig_path = path.clone();
    tokio::spawn(async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        eprintln!("stellwerkd: shutting down; a second signal exits at once");
        let _ = stop_tx.send(());
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        let _ = std::fs::remove_file(&sig_path);
        std::process::exit(130);
    });

    let stop = async {
        let _ = stop_rx.await;
    };
    let served = stellwerkd::serve(listener, hw::Real, Timing::default(), auto, true, stop).await;
    let _ = std::fs::remove_file(&path);
    Ok(served?)
}
