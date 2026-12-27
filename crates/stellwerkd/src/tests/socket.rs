//! Binding the Unix socket: stale sockets, other files, and daemons starting together.

/// A fresh directory for a test's socket.
fn socket_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("stellwerkd-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn stale_socket_replaced_live_one_kept() {
    let dir = socket_dir("stale");
    let path = dir.join("s.sock");
    let live = crate::bind_socket(&path).unwrap();
    let e = crate::bind_socket(&path).unwrap_err().to_string();
    assert!(e.contains("another daemon answers"), "{e}");
    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());

    drop(live); // the file stays, nothing listens: stale
    assert!(path.exists());
    let _live = crate::bind_socket(&path).unwrap();
    assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn existing_files_are_kept() {
    let dir = socket_dir("file");
    let path = dir.join("notes.txt");
    std::fs::write(&path, "keep").unwrap();
    assert!(crate::bind_socket(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");

    // The lock file is opened without emptying it, and never through a symlink.
    std::fs::write(dir.join("s.sock.lock"), "keep").unwrap();
    crate::bind_socket(&dir.join("s.sock")).unwrap();
    let lock = std::fs::read_to_string(dir.join("s.sock.lock")).unwrap();
    assert_eq!(lock, "keep");
    std::os::unix::fs::symlink(&path, dir.join("link.lock")).unwrap();
    assert!(crate::bind_socket(&dir.join("link")).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Of daemons starting together on a stale socket, one wins and is reachable.
#[tokio::test]
async fn concurrent_starts_leave_one_reachable_daemon() {
    let dir = socket_dir("race");
    let path = dir.join("s.sock");
    let rt = tokio::runtime::Handle::current();
    for _ in 0..200 {
        let _ = std::fs::remove_file(&path);
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let barrier = std::sync::Barrier::new(4);
        let start = || {
            let _rt = rt.enter();
            barrier.wait();
            crate::bind_socket(&path).ok()
        };
        let bound: Vec<_> = std::thread::scope(|s| {
            let starts: Vec<_> = (0..4).map(|_| s.spawn(start)).collect();
            starts
                .into_iter()
                .filter_map(|t| t.join().unwrap())
                .collect()
        });
        assert_eq!(bound.len(), 1);
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
