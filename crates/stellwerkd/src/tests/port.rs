//! The virtual port: what a program on it sees, and that it never holds up the board.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rustix::termios::{LocalModes, ioctl_tiocexcl, tcgetattr};
use stellwerk_core::{ReadPolicy, Token};

use super::*;
use crate::hw::{Board, Flashed, IdfImage, Result};
use crate::port::{Port, prepare_dir, set_link};

/// Generous, for loaded CI machines; waits end as soon as their condition holds.
const DEADLINE: Duration = Duration::from_secs(20);

fn open(path: &Path, flags: i32) -> File {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    o.custom_flags(libc::O_NOCTTY | flags).open(path).unwrap()
}

/// What the program can read right now, until the port is empty or gone.
fn read_now(program: &mut File) -> Vec<u8> {
    let (mut out, mut buf) = (Vec::new(), [0; 4096]);
    while let Ok(n @ 1..) = program.read(&mut buf) {
        out.extend(&buf[..n]);
    }
    out
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

impl Daemon {
    fn link(&self) -> std::path::PathBuf {
        self.shared.ports.join(B)
    }

    /// Open the port once it is there, and wait until the daemon has seen it: the board's
    /// output reaches the program from then on.
    async fn program(&self) -> File {
        until("the link", || self.link().exists()).await;
        let mut program = open(&self.link(), libc::O_NONBLOCK);
        until("output for the program", || {
            self.feed(b".");
            !read_now(&mut program).is_empty()
        })
        .await;
        until("all output read", || self.fake.world().input.is_empty()).await;
        // Nothing marks the end of the dots that are still on their way.
        self.feed(b"|");
        read_to(&mut program, b"|", || ()).await;
        program
    }
}

/// What the program reads until `end`. `each` runs before each look.
async fn read_to(program: &mut File, end: &[u8], each: impl Fn()) -> Vec<u8> {
    let mut got = Vec::new();
    until("the last bytes for the program", || {
        each();
        got.extend(read_now(program));
        got.ends_with(end)
    })
    .await;
    got
}

async fn expect(program: &mut File, want: &[u8]) {
    let mut got = Vec::new();
    until("all bytes for the program", || {
        got.extend(read_now(program));
        got.len() >= want.len()
    })
    .await;
    assert_eq!(got, want);
}

/// The program changes no setting of the port, as `cat` would not.
#[tokio::test]
async fn output_arrives_unchanged_and_input_is_thrown_away() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let mut program = d.program().await;
    let all: Vec<u8> = (0..=255).collect();
    d.feed(&all);
    expect(&mut program, &all).await;
    // With echo, output would come back as the program's input.
    let modes = tcgetattr(&program).unwrap().local_modes;
    assert!(!modes.contains(LocalModes::ECHO));

    // Far more than a PTY holds, so this ends only if the daemon reads it.
    let mut writer = open(&d.link(), 0);
    let writing = std::thread::spawn(move || writer.write_all(&[b'x'; 100_000]));
    until("the writes end", || writing.is_finished()).await;
    writing.join().unwrap().unwrap();
    assert_eq!(d.fake.world().log, [""; 0]);
}

/// Under each private lease the board sends only `S`. Some of it is still unread when the
/// lease ends.
#[tokio::test]
async fn private_output_never_reaches_the_program() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let mut program = d.program().await;
    let token = d.claim("public", 600).await;
    d.feed(b"public");
    expect(&mut program, b"public").await;
    d.release(&token).await;

    let serial = format!("/boards/{B}/serial?wait_ms=20");
    let mut seen = Vec::new();
    // One lease ends and the next one follows; the last one runs out.
    for ttl in [600, 600, 600, 3] {
        let token = d.claim("private", ttl).await;
        // Again and again: the daemon drops what comes before it has seen the lease.
        let start = Instant::now();
        while d.call(Method::GET, &serial, Some(&token), None).await.2 == b"" {
            assert!(start.elapsed() < DEADLINE);
            d.feed(b"S");
        }
        d.feed(&[b'S'; 20_000]);
        seen.extend(read_now(&mut program));
        if ttl == 600 {
            d.release(&token).await;
        }
    }
    while !d.board(B).await["lease"].is_null() {
        seen.extend(read_now(&mut program));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    seen.extend(read_to(&mut program, b"after", || d.feed(b"after")).await);
    assert!(!seen.contains(&b'S'), "{}", String::from_utf8_lossy(&seen));
}

/// A program that has the port open and does not read, with more output than the daemon
/// keeps for it.
#[tokio::test]
async fn stuck_program_holds_up_nothing() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let mut program = d.program().await;
    let token = d.claim("public", 600).await;
    d.feed(&vec![b'x'; 5 << 19]);
    until("all output read", || d.fake.world().input.is_empty()).await;
    d.feed(b"end");
    let serial = format!("/boards/{B}/serial");
    let mut others = Vec::new();
    while !others.ends_with(b"end") {
        others = d.call(Method::GET, &serial, None, None).await.2;
    }
    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    d.release(&token).await;
    // It goes on with the newest output once it reads again.
    let got = read_to(&mut program, b"end", || ()).await;
    assert!(got.len() < 1_200_000, "{}", got.len());

    // At a private lease, what it has not read is dropped, but for what is in the PTY.
    d.feed(&vec![b'x'; 300_000]);
    until("all output read", || d.fake.world().input.is_empty()).await;
    let token = d.claim("private", 600).await;
    d.reset_works(&token).await;
    d.release(&token).await;
    let got = read_to(&mut program, b"new", || d.feed(b"new")).await;
    assert!(got.len() < 100_000, "{}", got.len());

    d.feed(&vec![b'x'; 1 << 16]);
    d.shared.events.send(daemon::Event::Shutdown).unwrap();
    until("the board let go", || {
        d.fake.world().log.last().is_some_and(|l| l == "released")
    })
    .await;
    assert!(d.link().symlink_metadata().is_err());
}

#[tokio::test]
async fn link_follows_the_board() {
    let d = start(&[(B, 1, Behaviour::Ok)], true);
    let gone = |mut program: File, link| async move {
        until("the program sees the end", || {
            read_now(&mut program);
            !matches!(program.read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        })
        .await;
        until("no link", || fs::symlink_metadata(&link).is_err()).await;
    };
    let program = d.program().await;
    let mode = fs::metadata(d.link()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // Flash and reset keep the port open.
    let token = d.claim("public", 600).await;
    assert_eq!(d.flash(Some(&token)).await.0, StatusCode::NO_CONTENT);
    d.reset_works(&token).await;
    d.release(&token).await;
    let mut program = program;
    d.feed(b"boot");
    expect(&mut program, b"boot").await;

    let (detach, attach) = (format!("/boards/{B}/detach"), format!("/boards/{B}/attach"));
    d.call(Method::POST, &detach, None, None).await;
    assert!(d.link().symlink_metadata().is_err(), "link after detach");
    gone(program, d.link()).await;
    d.call(Method::POST, &attach, None, None).await;
    assert!(d.link().exists(), "no link after attach");

    let program = d.program().await;
    d.fake.world().devices.clear();
    gone(program, d.link()).await;
    d.fake.world().devices = vec![(B.into(), 2, Behaviour::Ok)];
    d.program().await;
}

/// After a replug, the thread of the old plug may end after the new one has started.
#[test]
fn late_end_of_the_old_port_keeps_the_new_link() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let old = Port::new(&dir, B).unwrap();
    let new = Port::new(&dir, B).unwrap();
    let to = fs::read_link(dir.join(B)).unwrap();
    drop(old);
    assert_eq!(fs::read_link(dir.join(B)).unwrap(), to);
    drop(new);
    assert!(fs::read_link(dir.join(B)).is_err());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn next_program_gets_nothing_old() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let mut port = Port::new(&dir, B).unwrap();
    port.turn(None);
    port.push(b"nobody listens");
    let mut first = open(&dir.join(B), libc::O_NONBLOCK);
    port.turn(None);
    // More than the PTY takes, so some of it stays in the queue.
    port.push(&[b'x'; 100_000]);
    first.write_all(b"last words").unwrap();
    // Common serial libraries do this. A program that crashes does not undo it.
    ioctl_tiocexcl(&first).unwrap();
    drop(first);
    port.turn(None);
    port.turn(None);
    port.push(b"nobody listens");

    let mut next = open(&dir.join(B), libc::O_NONBLOCK);
    port.turn(None);
    port.push(b"new");
    port.turn(None);
    assert_eq!(read_now(&mut next), b"new");
    fs::remove_dir_all(&dir).unwrap();
}

/// What happens between two looks of the daemon.
#[test]
fn short_visits_and_quick_reopens() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let link = dir.join(B);
    let mut port = Port::new(&dir, B).unwrap();

    // Nobody saw this program, which locked the port and crashed.
    let short = open(&link, 0);
    ioctl_tiocexcl(&short).unwrap();
    drop(short);
    port.turn(None);
    let mut program = open(&link, libc::O_NONBLOCK);
    // Output that comes before the next look.
    port.push(b"first");
    assert_eq!(read_now(&mut program), b"first");

    // A program closed the port, and opened it again while the daemon made a new one.
    port.renew().unwrap();
    port.push(b"second");
    assert_eq!(read_now(&mut program), b"second");
    let mut same = open(&link, libc::O_NONBLOCK);
    port.push(b"third");
    assert_eq!(read_now(&mut same), b"third");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "only Linux changes the link")]
fn changing_link_can_always_be_opened() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let (link, to) = (dir.join(B), ["one", "two"].map(|f| dir.join(f)));
    for to in &to {
        fs::write(to, "").unwrap();
        set_link(&link, to).unwrap();
    }
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let opening = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            File::open(&link).unwrap();
        }
    });
    for i in 0..3000 {
        set_link(&dir.join(B), &to[i % 2]).unwrap();
    }
    done.store(true, Ordering::Relaxed);
    opening.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "only Linux needs a new port")]
fn failed_new_port_is_tried_again() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let mut port = Port::new(&dir, B).unwrap();
    let program = open(&dir.join(B), 0);
    port.turn(None);
    drop(program);
    fs::remove_dir_all(&dir).unwrap();
    fs::write(&dir, "in the way").unwrap();
    port.turn(None);
    fs::remove_file(&dir).unwrap();
    port.turn(None);
    let mut next = open(&dir.join(B), libc::O_NONBLOCK);
    port.push(b"new");
    assert_eq!(read_now(&mut next), b"new");
    fs::remove_dir_all(&dir).unwrap();
}

/// One daemon starts while the last one still removes its links.
#[test]
fn start_during_the_end_of_another() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let ending = dir.clone();
    let other = std::thread::spawn(move || {
        for i in 0..3000 {
            let link = ending.join(format!("b{}", i % 20));
            let _ = symlink("/nowhere", &link);
            let _ = fs::remove_file(&link);
        }
    });
    while !other.is_finished() {
        prepare_dir(&dir).unwrap();
    }
    other.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sockets_do_not_share_a_directory() {
    for (socket, ports) in [
        ("/t/stellwerk.sock", "/t/stellwerk.ports"),
        ("/t/stw.a", "/t/stw.a.ports"),
        ("/t/stw.b", "/t/stw.b.ports"),
        ("/t/x.ports", "/t/x.ports.ports"),
    ] {
        assert_eq!(crate::ports_path(Path::new(socket)), Path::new(ports));
    }
}

/// Another program's terminal can have the PTY name that a crashed daemon's link has.
#[test]
fn start_removes_old_links_only() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let mode = fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    symlink("/dev/null", dir.join("02:00:00:00:00:09")).unwrap();
    symlink("/nowhere", dir.join(B)).unwrap();
    fs::write(dir.join("notes.txt"), "keep").unwrap();
    prepare_dir(&dir).unwrap();
    let left: Vec<_> = fs::read_dir(&dir).unwrap().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(fs::read_to_string(dir.join("notes.txt")).unwrap(), "keep");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn directory_that_others_can_change_is_refused() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let link = dir.with_extension("link");
    let _ = fs::remove_file(&link);
    symlink(&dir, &link).unwrap();
    assert!(prepare_dir(&link).is_err());
    fs::remove_file(&link).unwrap();
    for mode in [0o750, 0o701, 0o722] {
        fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
        assert!(prepare_dir(&dir).is_err(), "{mode:o}");
    }
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// The serial comes from the device. Without a port, the board still works.
#[tokio::test]
async fn odd_serial_gets_no_port() {
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    for id in ["", ".", "..", ".hidden", "../up", "a/b", "a\nb", "ä"] {
        assert!(Port::new(&dir, id).is_err(), "{id:?}");
    }
    fs::remove_dir_all(&dir).unwrap();

    let d = start(&[("a b", 1, Behaviour::Ok)], true);
    d.wait_state("a b", "attached").await;
    d.feed(b"boot");
    let serial = "/boards/a%20b/serial?wait_ms=5000";
    let (_, _, got) = d.call(Method::GET, serial, None, None).await;
    assert_eq!(got, b"boot");
}

/// A board whose serial port is a socket, to wait on like a real one.
struct Stream {
    port: UnixStream,
    /// A write is cut off, and this becomes the port.
    reopened: Option<UnixStream>,
    /// Output from before that.
    unread: Vec<u8>,
}

impl Board for Stream {
    fn check_image(&self, _: &IdfImage) -> Result<()> {
        unreachable!()
    }
    fn flash(&mut self, _: &IdfImage) -> Result<Flashed> {
        unreachable!()
    }
    fn reset(&mut self) -> Result<()> {
        unreachable!()
    }
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.unread.is_empty() {
            return std::mem::take(&mut self.unread).as_slice().read(buf);
        }
        self.port.read(buf).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
            _ => e,
        })
    }
    fn write(&mut self, _: &[u8], _: &dyn Fn() -> bool) -> io::Result<()> {
        self.port = self.reopened.take().unwrap();
        self.unread = b"before".into();
        Err(io::ErrorKind::TimedOut.into())
    }
    fn clear_input(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.unread.is_empty().then(|| self.port.as_fd())
    }
}

/// The PTY takes about 1 KB at a time on macOS. The rest must follow when the program has
/// read that, also if the board is silent, and not at the next timeout of a serial read.
#[tokio::test]
async fn fast_output_arrives_complete_and_in_time() {
    const LEN: usize = 200_000;
    let dir = ports_dir();
    prepare_dir(&dir).unwrap();
    let mut port = Port::new(&dir, B).unwrap();
    let mut program = open(&dir.join(B), libc::O_NONBLOCK);
    let (mut far, near) = UnixStream::pair().unwrap();
    let (mut far2, near2) = UnixStream::pair().unwrap();
    for near in [&near, &near2] {
        near.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
    }
    let mut board = Stream {
        port: near,
        reopened: Some(near2),
        unread: Vec::new(),
    };
    let (events, _events_rx) = mpsc::channel();
    let shared = Arc::new(Shared::new(events, dir.clone()));
    let state = shared.clone();
    let (cmd, inbox) = mpsc::channel();
    let serving = std::thread::spawn(move || {
        daemon::serve_board(B, &mut board, Some(&mut port), &inbox, &shared, 0)
    });

    let data: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
    let start = Instant::now();
    // The first turn sees the program, so it misses nothing.
    tokio::time::sleep(Duration::from_millis(200)).await;
    far.write_all(&data).unwrap();
    expect(&mut program, &data).await;
    // At 1 KB per timeout it would take 20 s.
    assert!(start.elapsed() < Duration::from_secs(8));

    // A cut-off write reopens the real port. The program stays connected and gets the rest
    // of the old output at once, also if the board is silent, and then the new output.
    let token = Token::from_bytes([1; 16]);
    {
        let (mut st, now) = (state.lock(), Instant::now());
        st.reg.reconcile([B]);
        let (read, ttl) = (ReadPolicy::Public, Duration::from_secs(600));
        st.reg
            .claim(B, "a".into(), "p".into(), read, ttl, [1; 16], now)
            .unwrap();
    }
    let (reply, answer) = tokio::sync::oneshot::channel();
    let op = daemon::Op::Write(b"x".into());
    cmd.send(daemon::Msg::Cmd(daemon::Cmd { op, token, reply }))
        .unwrap();
    assert_eq!(answer.await.unwrap().unwrap_err().code, "write_timeout");
    expect(&mut program, b"before").await;
    far2.write_all(b"after").unwrap();
    expect(&mut program, b"after").await;

    cmd.send(daemon::Msg::Quit).unwrap();
    serving.join().unwrap().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
