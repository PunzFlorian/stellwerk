//! stellwerkd: the only process holding OS claims on boards. Owns leases, serves the API.
//!
//! Usage: `stellwerkd [--attach auto|manual]`. The API listens on a Unix socket at
//! `$STELLWERK_SOCKET`, else `$XDG_RUNTIME_DIR/stellwerk.sock` (Linux) or
//! `$TMPDIR/stellwerk.sock` (macOS).

mod api;
mod daemon;
mod error;
mod hw;
mod ring;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, mpsc};

use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

use daemon::{Event, Shared, Timing};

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
    let path = socket_path(|k| std::env::var_os(k), cfg!(target_os = "macos"))?;
    remove_stale_socket(&path)?;
    tokio::runtime::Runtime::new()?.block_on(run(path, auto))
}

async fn run(path: PathBuf, auto: bool) -> Result<()> {
    let (events_tx, events_rx) = mpsc::channel();
    let shared = Arc::new(Shared::new(events_tx.clone()));
    let listener = UnixListener::bind(&path)?;
    eprintln!("stellwerkd: listening on {}", path.display());
    let discovery =
        daemon::spawn_discovery(hw::Real, shared.clone(), events_rx, Timing::default(), auto);
    watch_usb(events_tx.clone());

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (sig_shared, sig_path) = (shared.clone(), path.clone());
    tokio::spawn(async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        eprintln!("stellwerkd: shutting down; a second signal exits at once");
        sig_shared.shutdown.send_replace(true);
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        let _ = std::fs::remove_file(&sig_path);
        std::process::exit(130);
    });

    let mut stop = shared.shutdown.subscribe();
    let served = axum::serve(listener, api::router(shared.clone()))
        .with_graceful_shutdown(async move {
            let _ = stop.wait_for(|s| *s).await;
        })
        .await;
    // Requests have finished, a running flash included. Now drop every board.
    let _ = events_tx.send(Event::Shutdown);
    let _ = tokio::task::spawn_blocking(move || discovery.join()).await;
    let _ = std::fs::remove_file(&path);
    Ok(served?)
}

/// Rescan on every USB hotplug event. The discovery thread also rescans every 2 s, which
/// covers events nusb drops.
fn watch_usb(events: mpsc::Sender<Event>) {
    std::thread::spawn(move || {
        let watch = match nusb::watch_devices() {
            Ok(w) => w,
            Err(e) => return eprintln!("usb hotplug watch unavailable ({e}); polling only"),
        };
        for _ in futures_lite::stream::block_on(watch) {
            if events.send(Event::Rescan).is_err() {
                return;
            }
        }
    });
}

fn socket_path(var: impl Fn(&str) -> Option<std::ffi::OsString>, macos: bool) -> Result<PathBuf> {
    if let Some(p) = var("STELLWERK_SOCKET").filter(|p| !p.is_empty()) {
        return Ok(p.into());
    }
    let dir = if macos { "TMPDIR" } else { "XDG_RUNTIME_DIR" };
    match var(dir).filter(|d| !d.is_empty()) {
        Some(d) => Ok(Path::new(&d).join("stellwerk.sock")),
        None => Err(format!("set STELLWERK_SOCKET or {dir}").into()),
    }
}

/// Remove a socket file left by a dead daemon. Only a refused connect proves it is dead;
/// if anything answers, or the path is something else, leave it and fail.
fn remove_stale_socket(path: &Path) -> Result<()> {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(format!("another daemon answers on {}", path.display()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            Ok(std::fs::remove_file(path)?)
        }
        Err(e) => Err(format!("{}: {e}", path.display()).into()),
    }
}
