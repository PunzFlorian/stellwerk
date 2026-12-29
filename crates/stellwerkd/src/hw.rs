//! The daemon's view of the hardware, so tests can run it on a fake.

use std::io;
use std::os::fd::BorrowedFd;
use std::time::Duration;

use stellwerk_hw::Esp32Board;
pub use stellwerk_hw::{AttachError, Error, Flashed, IdfImage, Result, with_causes};

/// An attached board. Owned by one board thread.
pub trait Board: Send {
    /// Check the files of `image` without touching the board. It may panic on broken files.
    fn check_image(&self, image: &IdfImage) -> Result<()>;
    /// Write `image` and reset, or refuse and reset if the new app would not start. An
    /// `Err` means that something may be written, or that the board may not run.
    fn flash(&mut self, image: &IdfImage) -> Result<Flashed>;
    fn reset(&mut self) -> Result<()>;
    /// Serial output, waiting up to about 100 ms; `TimedOut` means nothing arrived.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// Send serial input until the firmware stops taking it or `stop` returns true;
    /// `TimedOut` means the firmware did not take all of it. By then the rest is discarded,
    /// except for up to 64 bytes on the board that the firmware may still read.
    fn write(&mut self, data: &[u8], stop: &dyn Fn() -> bool) -> io::Result<()>;
    /// Send what the serial port takes of `data` right now, without waiting.
    fn try_write(&mut self, data: &[u8]) -> io::Result<usize>;
    /// Discard what `try_write` sent and the firmware has not read, except for up to 64
    /// bytes on the board. Takes about 0.1 s if something was sent since the last time.
    /// `flash` and `reset` discard all of it.
    fn discard_sent(&mut self) -> io::Result<()>;
    /// Drop serial input the OS has buffered but the daemon has not read yet.
    fn clear_input(&mut self) -> io::Result<()>;
    /// The serial port, to wait for output together with something else. None if a read
    /// does not wait: old output is left, or the port is gone. A write can change it.
    fn fd(&self) -> Option<BorrowedFd<'_>>;
}

pub trait Hw: Send + 'static {
    /// Identifies one plug-in of a device; a replug gives a new key.
    type Key: Copy + Eq + Send + 'static;
    /// Connected supported-looking devices: USB serial and key.
    fn scan(&self) -> Result<Vec<(String, Self::Key)>>;
    fn attach(&self, key: Self::Key) -> std::result::Result<Box<dyn Board>, AttachError>;
}

pub struct Real;

/// How long to wait for the CDC tty to appear after the USB device.
const CDC_WAIT: Duration = Duration::from_secs(3);

impl Hw for Real {
    type Key = nusb::DeviceId;

    fn scan(&self) -> Result<Vec<(String, Self::Key)>> {
        stellwerk_hw::scan()
    }

    fn attach(&self, key: Self::Key) -> std::result::Result<Box<dyn Board>, AttachError> {
        Ok(Box::new(Esp32Board::attach(key, CDC_WAIT)?))
    }
}

impl Board for Esp32Board {
    fn check_image(&self, image: &IdfImage) -> Result<()> {
        Esp32Board::check_image(self, image)
    }

    fn flash(&mut self, image: &IdfImage) -> Result<Flashed> {
        Esp32Board::flash(self, image)
    }

    fn reset(&mut self) -> Result<()> {
        Esp32Board::reset(self)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Esp32Board::read(self, buf)
    }

    fn write(&mut self, data: &[u8], stop: &dyn Fn() -> bool) -> io::Result<()> {
        Esp32Board::write(self, data, stop)
    }

    fn try_write(&mut self, data: &[u8]) -> io::Result<usize> {
        Esp32Board::try_write(self, data)
    }

    fn discard_sent(&mut self) -> io::Result<()> {
        Esp32Board::discard_sent(self)
    }

    fn clear_input(&mut self) -> io::Result<()> {
        Esp32Board::clear_input(self)
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        Esp32Board::fd(self)
    }
}
