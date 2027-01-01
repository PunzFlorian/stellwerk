//! stellwerkd: the only process holding OS claims on boards. Owns leases, serves the API.
//!
//! Usage: `stellwerkd [--attach auto|manual | --version]`. The API listens on a Unix socket at
//! `$STELLWERK_SOCKET`, else `$XDG_RUNTIME_DIR/stellwerk.sock` (Linux) or
//! `$TMPDIR/stellwerk.sock` (macOS). The socket file stays after exit; the next start
//! replaces it.

use std::path::PathBuf;
use std::process::ExitCode;

use stellwerkd::{Timing, hw};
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
        ["--version" | "-V"] => {
            println!("stellwerkd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => return Err("usage: stellwerkd [--attach auto|manual | --version]".into()),
    };
    // The socket must never exist with wider permissions, not even between bind and chmod.
    // SAFETY: umask only sets the process file mode mask.
    unsafe { libc::umask(0o077) };
    let path = stellwerk_proto::socket_path(|k| std::env::var_os(k), cfg!(target_os = "macos"))?;
    tokio::runtime::Runtime::new()?.block_on(run(path, auto))
}

async fn run(path: PathBuf, auto: bool) -> Result<()> {
    let listener = stellwerkd::bind_socket(&path)?;
    eprintln!("stellwerkd: listening on {}", path.display());

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        eprintln!("stellwerkd: shutting down; a second signal exits at once");
        let _ = stop_tx.send(());
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        std::process::exit(130);
    });

    let stop = async {
        let _ = stop_rx.await;
    };
    // Nothing removes the socket on exit: by then it may belong to a newer daemon.
    Ok(stellwerkd::serve(listener, hw::Real, Timing::default(), auto, true, stop).await?)
}
