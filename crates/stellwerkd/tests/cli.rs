//! `stellwerkd` as a process: the arguments after which no daemon starts.

use std::process::{Command, Output};

/// No socket can exist at this path, so even a daemon that starts by mistake fails before it
/// looks for boards.
fn stellwerkd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_stellwerkd"))
        .args(args)
        .env("STELLWERK_SOCKET", "/dev/null/stellwerk.sock")
        .output()
        .unwrap()
}

#[test]
fn version_succeeds() {
    for arg in ["--version", "-V"] {
        let o = stellwerkd(&[arg]);
        assert!(o.status.success(), "{arg}");
        let want = format!("stellwerkd {}\n", env!("CARGO_PKG_VERSION"));
        assert_eq!(String::from_utf8(o.stdout).unwrap(), want);
        assert!(o.stderr.is_empty(), "{arg}");
    }
}

#[test]
fn unknown_arguments_are_refused() {
    for args in [
        &["--verison"][..],
        &["manual"],
        &["--attach"],
        &["--attach", "never"],
        &["--attach", "manual", "--nope"],
    ] {
        let o = stellwerkd(args);
        assert_eq!(o.status.code(), Some(1), "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
        // The usage text, not an error about the socket.
        assert!(o.stderr.starts_with(b"stellwerkd: usage:"), "{args:?}");
    }
}
