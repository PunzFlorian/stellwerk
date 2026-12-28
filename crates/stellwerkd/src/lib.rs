//! The daemon as a library: [`serve`] runs it on any [`Hw`], so the binary runs it on
//! USB and tests on [`fake`] hardware.

mod api;
mod daemon;
mod error;
#[cfg(any(test, feature = "fake"))]
pub mod fake;
pub mod hw;
mod port;
mod ring;
#[cfg(test)]
mod tests;

use std::fs::File;
use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use tokio::net::UnixListener;

pub use daemon::Timing;
use daemon::{Event, Shared};
use hw::Hw;

/// Serve the API on `listener` until `stop` completes, then let running requests
/// finish (a flash included) and drop every board. `usb_watch` rescans on USB hotplug
/// events; without it, discovery rescans every `timing.backstop`.
///
/// The virtual port of each board is `<listener's path without ".sock">.ports/<board id>`.
pub async fn serve<H: Hw>(
    listener: UnixListener,
    hw: H,
    timing: Timing,
    auto: bool,
    usb_watch: bool,
    stop: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let (events_tx, events_rx) = mpsc::channel();
    let address = listener.local_addr()?;
    let path = address.as_pathname().ok_or(io::ErrorKind::InvalidInput)?;
    let ports = ports_path(path);
    port::prepare_dir(&ports)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", ports.display())))?;
    let shared = Arc::new(Shared::new(events_tx.clone(), ports));
    let discovery = daemon::spawn_discovery(hw, shared.clone(), events_rx, timing, auto);
    if usb_watch {
        watch_usb(events_tx.clone());
    }

    let stop_shared = shared.clone();
    tokio::spawn(async move {
        stop.await;
        stop_shared.shutdown.send_replace(true);
    });

    let mut stopped = shared.shutdown.subscribe();
    let served = axum::serve(listener, api::router(shared.clone()))
        .with_graceful_shutdown(async move {
            let _ = stopped.wait_for(|s| *s).await;
        })
        .await;
    // Requests have finished, a running flash included. Now drop every board.
    let _ = events_tx.send(Event::Shutdown);
    let _ = tokio::task::spawn_blocking(move || discovery.join()).await;
    served
}

/// Only `.sock` is cut off: daemons on `stw.a` and `stw.b` must not share a directory.
fn ports_path(socket: &Path) -> PathBuf {
    let base = match socket.extension() {
        Some(e) if e == "sock" => socket.with_extension(""),
        _ => socket.to_owned(),
    };
    let mut path = base.into_os_string();
    path.push(".ports");
    path.into()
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

/// Bind the API socket at `path`, replacing one left by a dead daemon. A lock on
/// `<path>.lock` keeps two starting daemons from removing each other's socket. The lock
/// file stays: a daemon could still be waiting on a deleted one.
pub fn bind_socket(path: &Path) -> Result<UnixListener, Box<dyn std::error::Error + Send + Sync>> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    // Never empty or follow what is already there: the path may be in a shared directory.
    let lock = File::options()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .and_then(|f| f.lock().map(|()| f))
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path)?;
    drop(lock);
    Ok(listener)
}

/// Remove a socket file left by a dead daemon. Only a refused connect proves it is dead;
/// if anything answers, or the path is something else, leave it and fail.
fn remove_stale_socket(path: &Path) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(format!("another daemon answers on {}", path.display()).into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            // Linux also refuses a connect to a regular file.
            if !std::fs::metadata(path)?.file_type().is_socket() {
                return Err(format!("{} is not a socket", path.display()).into());
            }
            Ok(std::fs::remove_file(path)?)
        }
        Err(e) => Err(format!("{}: {e}", path.display()).into()),
    }
}
