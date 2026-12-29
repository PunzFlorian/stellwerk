//! Fake hardware for tests: devices, attach outcomes and serial input are set in a
//! shared [`World`]. Nothing here touches USB.

use std::collections::VecDeque;
use std::io;
use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use stellwerk_proto::FlashRequest;

use crate::Timing;
use crate::hw::{AttachError, Board, Flashed, Hw, IdfImage, Result};

/// Discovery timing fast enough for tests: unplugs show within about 10 ms.
pub const TIMING: Timing = Timing {
    backstop: Duration::from_millis(10),
    held_retry: Duration::from_millis(10),
    backoff_min: Duration::from_millis(1),
    backoff_max: Duration::from_millis(10),
};

/// What a device does when the daemon attaches it.
#[derive(Clone, Copy, PartialEq)]
pub enum Behaviour {
    Ok,
    Held,
    Unsupported,
    /// Attach fails; the daemon keeps retrying.
    Fail,
    /// Attach panics.
    Panic,
}

#[derive(Default)]
pub struct World {
    /// Connected devices: serial, key, behaviour on attach.
    pub devices: Vec<(String, u32, Behaviour)>,
    pub attaches: u32,
    pub log: Vec<String>,
    /// The last image written.
    pub flashed: Option<FlashRequest>,
    /// Bytes the board will "send" on its serial port.
    pub input: VecDeque<u8>,
    /// The next flash is refused for a bad file.
    pub bad_image: bool,
    /// Checking an image waits while this is set.
    pub hold_image: bool,
    /// The next flash fails, and something may be written.
    pub fail_flash: bool,
    /// The next flash is refused with this text, before anything is written.
    pub refuse_flash: Option<String>,
    /// The next flash fails with this text, before anything is written.
    pub fail_before_write: Option<String>,
    /// The next flash succeeds with this note.
    pub flash_note: Option<String>,
    /// The next flash panics.
    pub panic_flash: bool,
    /// The next serial write times out.
    pub block_write: bool,
    /// Commands on the board wait while this is set; a serial write can still be stopped.
    pub hold: bool,
    /// A stopped serial write waits while this is set, like one that reopens the port.
    pub hold_reopen: bool,
    /// Commands that reached the board.
    pub started: u32,
    /// The firmware does not read its serial input. The driver then holds what is sent.
    pub hang: bool,
    pub driver: Vec<u8>,
    /// What the firmware has read of the input from the virtual port.
    pub received: Vec<u8>,
    /// The next serial read panics.
    pub panic_read: bool,
}

/// What the fake USB driver holds at most.
pub const DRIVER: usize = 3000;

impl World {
    /// The firmware reads its input, unless it hangs.
    fn deliver(&mut self) {
        if !self.hang {
            self.received.append(&mut self.driver);
        }
    }
}

/// The fake [`Hw`]; clones share one [`World`].
#[derive(Clone, Default)]
pub struct Fake(Arc<Mutex<World>>);

impl Fake {
    /// Survives a poisoned lock: a failed assert holding it must not abort the test
    /// binary from `FakeBoard::drop`.
    pub fn world(&self) -> std::sync::MutexGuard<'_, World> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a command and wait out `hold`. Returns false if `stop` ended the wait.
    fn begin(&self, stop: &dyn Fn() -> bool) -> bool {
        self.world().started += 1;
        while self.world().hold {
            if stop() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

impl Hw for Fake {
    type Key = u32;

    fn scan(&self) -> Result<Vec<(String, u32)>> {
        Ok(self
            .world()
            .devices
            .iter()
            .map(|(s, k, _)| (s.clone(), *k))
            .collect())
    }

    fn attach(&self, key: u32) -> std::result::Result<Box<dyn Board>, AttachError> {
        let mut w = self.world();
        let behaviour = w.devices.iter().find(|d| d.1 == key).ok_or("gone")?.2;
        match behaviour {
            Behaviour::Held => Err(AttachError::HeldElsewhere),
            Behaviour::Unsupported => Err(AttachError::Unsupported("IDCODE [0x00005c25]".into())),
            Behaviour::Panic => panic!("fake attach panic"),
            Behaviour::Fail => Err("no CDC port".into()),
            Behaviour::Ok => {
                w.attaches += 1;
                Ok(Box::new(FakeBoard(self.clone())))
            }
        }
    }
}

/// An error that does not show its cause, like those of probe-rs.
#[derive(Debug)]
struct UsbError(io::Error);

impl std::fmt::Display for UsbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("usb transfer failed")
    }
}

impl std::error::Error for UsbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub struct FakeBoard(Fake);

impl Drop for FakeBoard {
    fn drop(&mut self) {
        self.0.world().log.push("released".into());
    }
}

impl Board for FakeBoard {
    fn check_image(&self, image: &IdfImage) -> Result<()> {
        while self.0.world().hold_image {
            std::thread::sleep(Duration::from_millis(1));
        }
        if std::mem::take(&mut self.0.world().bad_image) {
            return Err(format!("{}: not found", image.bootloader.display()).into());
        }
        Ok(())
    }

    fn flash(&mut self, image: &IdfImage) -> Result<Flashed> {
        self.0.world().driver.clear();
        self.0.begin(&|| false);
        let mut w = self.0.world();
        if std::mem::take(&mut w.fail_flash) {
            return Err(UsbError(io::ErrorKind::BrokenPipe.into()).into());
        }
        if std::mem::take(&mut w.panic_flash) {
            panic!("fake flash panic");
        }
        if let Some(why) = w.refuse_flash.take() {
            w.log.push("reset".into());
            return Ok(Flashed::Refused(why));
        }
        if let Some(why) = w.fail_before_write.take() {
            w.log.push("reset".into());
            return Ok(Flashed::Failed(why));
        }
        w.log.push(format!("flash {}", image.elf.display()));
        w.flashed = Some(FlashRequest {
            elf: image.elf.clone(),
            bootloader: image.bootloader.clone(),
            partition_table: image.partition_table.clone(),
            app_partition: image.app_partition.clone(),
        });
        Ok(Flashed::Done(w.flash_note.take()))
    }

    fn reset(&mut self) -> Result<()> {
        self.0.world().driver.clear();
        self.0.begin(&|| false);
        self.0.world().log.push("reset".into());
        Ok(())
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut w = self.0.world();
        w.deliver();
        if std::mem::take(&mut w.panic_read) {
            panic!("fake read panic");
        }
        if w.input.is_empty() {
            drop(w);
            std::thread::sleep(Duration::from_millis(2));
            return Err(io::ErrorKind::TimedOut.into());
        }
        let n = buf.len().min(w.input.len());
        for (b, i) in buf.iter_mut().zip(w.input.drain(..n)) {
            *b = i;
        }
        Ok(n)
    }

    fn write(&mut self, data: &[u8], stop: &dyn Fn() -> bool) -> io::Result<()> {
        if !self.0.begin(stop) {
            while self.0.world().hold_reopen {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.0.world().log.push("reopened".into());
            return Err(io::ErrorKind::TimedOut.into());
        }
        let text = String::from_utf8_lossy(data).into_owned();
        let mut w = self.0.world();
        if std::mem::take(&mut w.block_write) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        w.log.push(format!("write {text}"));
        Ok(())
    }

    fn try_write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut w = self.0.world();
        w.deliver();
        let n = data.len().min(DRIVER - w.driver.len());
        w.driver.extend(&data[..n]);
        w.deliver();
        Ok(n)
    }

    fn discard_sent(&mut self) -> io::Result<()> {
        self.0.world().driver.clear();
        Ok(())
    }

    fn clear_input(&mut self) -> io::Result<()> {
        let mut w = self.0.world();
        w.input.clear();
        w.log.push("clear input".into());
        Ok(())
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        None
    }
}
