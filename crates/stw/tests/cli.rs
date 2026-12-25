//! `stw` as a process: exit codes, and what goes to stdout.

use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};

fn stw(socket: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_stw"))
        .args(args)
        .env("STELLWERK_SOCKET", socket)
        .env("XDG_CONFIG_HOME", "/nonexistent")
        .output()
        .unwrap()
}

#[test]
fn help_and_version_succeed() {
    for args in [
        &["--help"][..],
        &["-h"],
        &["claim", "-h"],
        &["flash", "--help"],
    ] {
        let o = stw("/nonexistent", args);
        assert!(o.status.success(), "{args:?}");
        assert!(o.stdout.starts_with(b"usage:"), "{args:?}");
        assert!(o.stderr.is_empty(), "{args:?}");
    }
    for arg in ["--version", "-V"] {
        let o = stw("/nonexistent", &[arg]);
        assert!(o.status.success(), "{arg}");
        let want = format!("stw {}\n", env!("CARGO_PKG_VERSION"));
        assert_eq!(String::from_utf8(o.stdout).unwrap(), want);
    }
}

#[test]
fn errors_exit_1() {
    // The last one is a claim with the purpose "--help", not a call for help.
    for args in [
        &[][..],
        &["--nope"],
        &["claim", "AA:01", "--purpose", "--help"],
    ] {
        let o = stw("/nonexistent", args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
    }
}

#[test]
fn busy_exits_3() {
    let path = std::env::temp_dir().join(format!("stw-cli-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        assert!(s.read(&mut [0; 4096]).unwrap() > 0);
        let body = r#"{"code":"busy","message":"busy, held by alice"}"#;
        let len = body.len();
        write!(
            s,
            "HTTP/1.1 409 Conflict\r\ncontent-length: {len}\r\n\r\n{body}"
        )
        .unwrap();
    });
    let o = stw(path.to_str().unwrap(), &["detach", "AA:01"]);
    let _ = std::fs::remove_file(path);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(o.stderr, b"stw: busy, held by alice\n");
}
