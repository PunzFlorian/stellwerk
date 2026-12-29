//! The virtual serial port of a board: a PTY that a serial program can keep open all the
//! time while the daemon holds the real port. It has the board's output that everyone may
//! read, and what the program writes goes to the board, except under a private lease and
//! during a flash or reset.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};

/// Output kept for a program that reads too slowly: about 4 s at full USB speed. A PTY
/// itself holds only about 1 KB on macOS.
const QUEUE: usize = 1 << 20;
/// The most that is read from the program at once. While the board has not taken it, the
/// daemon reads no more: the PTY fills up, and the program has to wait.
const INPUT: usize = 4096;
/// More than a PTY holds.
const REST: usize = 1 << 16;
/// Longest wait for the board or the program, as long as a read of the real port.
const WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};
/// Far longer than bytes need through a PTY.
const LATE: Duration = Duration::from_millis(10);
const NO_WAIT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 0,
};

/// Create the directory for the links to the ports, or empty it of the links that a crashed
/// daemon left: the system reuses the names of PTYs, so they may lead to someone's terminal.
pub fn prepare_dir(dir: &Path) -> io::Result<()> {
    own_dir(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // A daemon that is still ending removes its links at the same time.
        match entry.file_type() {
            Ok(t) if t.is_symlink() => remove(&entry.path())?,
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Create `dir` if it is missing, and check that nobody else can change it.
fn own_dir(dir: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        r => return r,
    }
    // Not through a symlink: whoever owns the directory decides where the ports lead.
    let meta = fs::symlink_metadata(dir)?;
    let own = meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw();
    if !own || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(
            "not a directory that only you can open; remove it",
        ));
    }
    Ok(())
}

/// Remove a file that may be gone already.
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Held while a link is checked and changed: after a replug, the old board thread may still
/// be ending while the new one starts.
fn links() -> MutexGuard<'static, ()> {
    static LINKS: Mutex<()> = Mutex::new(());
    LINKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Make `link` lead to `name`. An old link is replaced in one step, for a program that opens
/// it right now.
pub fn set_link(link: &Path, name: &Path) -> io::Result<()> {
    let (Some(dir), Some(file)) = (link.parent(), link.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    own_dir(dir)?;
    // No board id starts with a dot.
    let mut new = OsString::from(".");
    new.push(file);
    let new = dir.join(new);
    let _links = links();
    remove(&new)?;
    symlink(name, &new)?;
    fs::rename(&new, link)
}

/// Owned by one board thread. No call waits for the program.
pub struct Port {
    pty: File,
    /// The program's side of the PTY.
    name: PathBuf,
    link: PathBuf,
    /// Output that the PTY has not taken yet.
    queue: VecDeque<u8>,
    /// What the program wrote and the board has not taken yet.
    pub input: Vec<u8>,
    /// Whether a process had the port open at the last look.
    open: bool,
    /// A process has had the port open, so on Linux the next program needs a new PTY.
    used: bool,
    /// Making that PTY failed. Logged once.
    failed: bool,
    /// Output was dropped, and the program has not caught up since.
    behind: bool,
}

impl Port {
    /// A new port for board `id`, linked in `dir`.
    pub fn new(dir: &Path, id: &str) -> io::Result<Self> {
        // The id comes from the device and becomes a file name.
        let plain = |c: char| c.is_ascii_alphanumeric() || ":-_.".contains(c);
        if id.is_empty() || id.starts_with('.') || !id.chars().all(plain) {
            return Err(io::Error::other("its USB serial cannot be a file name"));
        }
        Self::at(dir.join(id))
    }

    fn at(link: PathBuf) -> io::Result<Self> {
        let pty = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        grantpt(&pty)?;
        unlockpt(&pty)?;
        rustix::io::ioctl_fionbio(&pty, true)?;
        let name = ptsname(&pty, Vec::new())?.into_bytes();
        let name = PathBuf::from(OsString::from_vec(name));
        // The system lets the group `tty` write to it.
        fs::set_permissions(&name, Permissions::from_mode(0o600))?;
        // Linux tells that nobody has it open only after it was open once.
        OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&name)?;
        set_link(&link, &name)?;
        Ok(Self {
            pty: pty.into(),
            name,
            link,
            queue: VecDeque::new(),
            input: Vec::new(),
            open: false,
            used: false,
            failed: false,
            behind: false,
        })
    }

    /// Serve the program, if there is one. Then this also waits until `board` has output or
    /// the program needs something. Returns false if `board` has nothing to read. Then
    /// `input` is what the board should get.
    pub fn turn(&mut self, board: Option<BorrowedFd>) -> bool {
        let (mut wanted, mut from_board) = (PollFlags::IN, PollFlags::IN);
        let full = !self.input.is_empty();
        if full {
            wanted = PollFlags::empty();
            from_board |= PollFlags::OUT;
        }
        if !self.queue.is_empty() {
            wanted |= PollFlags::OUT;
        }
        let mut fds = vec![PollFd::new(&self.pty, wanted)];
        fds.extend(board.map(|b| PollFd::from_borrowed_fd(b, from_board)));
        let wait = self.open && board.is_some();
        if poll(&mut fds, Some(if wait { &WAIT } else { &NO_WAIT })).is_err() {
            return true;
        }
        let program = fds[0].revents();
        let output = |b: &PollFd| !b.revents().difference(PollFlags::OUT).is_empty();
        let output = fds.get(1).is_none_or(output);
        // macOS tells that the program left only if asked for input too.
        if program.contains(PollFlags::HUP) || full && self.hung_up() {
            self.open = false;
            self.clear();
            self.read_rest();
            // macOS itself drops the old output and the lock, so the PTY can stay. There,
            // opening a link can also fail while it is replaced.
            if cfg!(target_os = "linux")
                && (self.used || self.left_locked())
                && let Err(e) = self.renew()
            {
                // The next turn tries again.
                if !std::mem::replace(&mut self.failed, true) {
                    eprintln!("{}: {e}", self.link.display());
                }
            }
            return true;
        }
        self.open = true;
        self.used = true;
        if program.contains(PollFlags::IN) {
            self.read();
        }
        self.send();
        output || !wait
    }

    /// A new PTY for the next program: on Linux, the old one still has output for the last
    /// program, and stays locked if that one had locked it.
    pub fn renew(&mut self) -> io::Result<()> {
        let mut new = Self::at(self.link.clone())?;
        if self.hung_up() {
            // A program may have come and gone just before the link changed.
            self.read_rest();
            new.input = std::mem::take(&mut self.input);
            *self = new;
            return Ok(());
        }
        // A program opened the old PTY just before the link changed. It keeps that one.
        set_link(&self.link, &self.name)
    }

    /// Whether nobody has the port open.
    pub fn hung_up(&self) -> bool {
        let mut fds = [PollFd::new(&self.pty, PollFlags::IN)];
        poll(&mut fds, Some(&NO_WAIT)).is_err() || fds[0].revents().contains(PollFlags::HUP)
    }

    /// Whether a program locked the port and left before any look saw it.
    fn left_locked(&self) -> bool {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOCTTY)
            .open(&self.name)
            .is_err_and(|e| e.kind() == io::ErrorKind::ResourceBusy)
    }

    /// Pass on output that everyone may read.
    pub fn push(&mut self, data: &[u8]) {
        // The program may have come since the last look.
        if !self.open && self.hung_up() {
            return;
        }
        self.open = true;
        self.used = true;
        if self.queue.len() + data.len() > QUEUE {
            if !self.behind {
                eprintln!(
                    "{}: the program reads too slowly, output dropped",
                    self.link.display()
                );
            }
            self.behind = true;
            self.queue.clear();
        }
        self.queue.extend(data);
        self.send();
    }

    /// Add to `input`. Returns false if there was nothing.
    fn read(&mut self) -> bool {
        let mut buf = [0; INPUT];
        let n = self.pty.read(&mut buf).unwrap_or(0);
        self.input.extend(&buf[..n]);
        n > 0
    }

    /// Add all that the program has written so far to `input`. On Linux, a read can find
    /// nothing while older bytes are still on their way through the PTY, so for a moment this
    /// waits for more. It does not wait if nobody has the port open.
    pub fn read_rest(&mut self) {
        let start = Instant::now();
        while self.input.len() < REST {
            if self.read() {
                continue;
            }
            let Some(left) = LATE.checked_sub(start.elapsed()) else {
                break;
            };
            let left = Timespec::try_from(left).expect("a short time");
            let mut fds = [PollFd::new(&self.pty, PollFlags::IN)];
            if !poll(&mut fds, Some(&left)).is_ok_and(|n| n > 0) || !self.read() {
                break;
            }
        }
    }

    /// Throw away what the program has written so far.
    pub fn drop_input(&mut self) {
        self.read_rest();
        self.input.clear();
    }

    /// Drop the output that the PTY has not taken yet.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.behind = false;
    }

    fn send(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        // macOS starts every first open with echo on: the board's output would come back as
        // the program's input.
        if let Ok(mut t) = tcgetattr(&self.pty)
            && t.local_modes.contains(LocalModes::ECHO)
        {
            t.make_raw();
            let _ = tcsetattr(&self.pty, OptionalActions::Now, &t);
        }
        // An error means that the PTY is full or that the program left: `turn` sees which.
        while let Ok(n @ 1..) = self.pty.write(self.queue.as_slices().0) {
            self.queue.drain(..n);
        }
        if self.queue.is_empty() {
            self.behind = false;
        }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        let _links = links();
        if fs::read_link(&self.link).is_ok_and(|to| to == self.name) {
            let _ = fs::remove_file(&self.link);
        }
    }
}
