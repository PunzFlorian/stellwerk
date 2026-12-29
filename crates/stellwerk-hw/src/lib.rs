//! Board discovery, exclusive claim, flash/reset, serial.
//!
//! ESP32-S3 with built-in USB-Serial-JTAG only. The daemon reaches the hardware through
//! [`scan`] and [`Esp32Board::attach`].

mod flash;
mod otadata;

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use nusb::MaybeFuture;
use nusb::transfer::{ControlIn, ControlType, Recipient};
use probe_rs::probe::{JtagAccess, Probe};
use probe_rs::{MemoryInterface, Permissions, Session};
use probe_rs_espressif::espusbjtag::EspUsbJtag;
use serialport::{ClearBuffer, SerialPort, SerialPortType, TTYPort};

pub use flash::{Flashed, IdfImage};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

const ESPRESSIF_VID: u16 = 0x303a;
const USB_SERIAL_JTAG_PID: u16 = 0x1001;

/// How long a serial write may go without the firmware taking any of it. A slow write
/// that keeps moving may take longer, until the caller stops it; the board thread does
/// nothing else meanwhile.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long opening the port again is tried after closing it. If it fails, the board
/// has to be attached again.
const REOPEN: Duration = Duration::from_secs(1);

/// After a cut-off write, the time slow firmware has to read what the board itself still
/// holds: up to one [`PACKET`].
const SETTLE: Duration = Duration::from_millis(100);

/// The longest read of the serial port.
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// USB-Serial-JTAG registers of the ESP32-S3: the next received byte, and the status with
/// a bit that is set while there is one.
const EP1: u64 = 0x6003_8000;
const EP1_CONF: u64 = 0x6003_8004;
const OUT_EP_DATA_AVAIL: u32 = 1 << 2;
/// The bytes of one USB packet, the most the board holds.
const PACKET: usize = 64;
/// The most packets [`drain`] reads, about 8 s. The macOS driver was measured to hold 44.
const DRAIN_LIMIT: usize = 100;

/// `e` with its causes: the errors of probe-rs often say only which step failed. Leaves
/// out a cause that the text has already.
pub fn with_causes(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let cause = s.to_string();
        if !text.contains(&cause) {
            text = format!("{}: {cause}", text.trim_end_matches('.'));
        }
        source = s.source();
    }
    text
}

/// One ESP32 board, held exclusively: the JTAG interface through a nusb claim kept for
/// the board's whole lifetime, the CDC port through an exclusive (TIOCEXCL) serial open.
///
/// Dropping it takes about 2 s on macOS: after probe-rs reads the JTAG capability
/// descriptor, the CDC driver's next control request waits ~2 s, and closing the port
/// is that request. Measured on an ESP32-S3; it only delays shutdown and detach.
pub struct Esp32Board {
    pub serial: String,
    pub chip: String,
    device: nusb::Device,
    // Each session gets a clone; the OS claim ends only when this one drops too.
    jtag: nusb::Interface,
    /// None only while it is reopened, or if that failed.
    cdc: Option<TTYPort>,
    /// Serial output read before the port was reopened.
    unread: Vec<u8>,
    /// [`Esp32Board::try_write`] sent something, which the USB driver may still hold.
    sent: bool,
    pub cdc_path: String,
}

/// JTAG IDCODE of each ESP32-S3 core TAP (probe-rs target esp32s3.yaml). ESP32 and
/// ESP32-S2 share it but have no USB-Serial-JTAG, so behind 303a:1001 it means ESP32-S3.
pub const ESP32S3_IDCODE: u32 = 0x120034e5;

/// Why [`Esp32Board::attach`] did not attach.
#[derive(Debug)]
pub enum AttachError {
    /// Another process holds the JTAG interface or the CDC port.
    HeldElsewhere,
    /// Not an ESP32-S3. Carries a description of what the IDCODE scan found.
    Unsupported(String),
    Failed(Error),
}

impl<E: Into<Error>> From<E> for AttachError {
    fn from(e: E) -> Self {
        AttachError::Failed(e.into())
    }
}

/// Connected ESP USB-Serial-JTAG devices: USB serial and the per-plug device id, which
/// changes on a replug.
pub fn scan() -> Result<Vec<(String, nusb::DeviceId)>> {
    Ok(nusb::list_devices()
        .wait()?
        .filter(|d| d.vendor_id() == ESPRESSIF_VID && d.product_id() == USB_SERIAL_JTAG_PID)
        .filter_map(|d| Some((d.serial_number()?.to_owned(), d.id())))
        .collect())
}

/// The IDCODEs in a DR scan taken right after a TAP reset, `bits` LSB first. A TAP in
/// BYPASS shifts out one 0 bit; the scan ends at the all-ones fill shifted in.
pub fn parse_idcodes(bits: &[bool]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bits.len() {
        if !bits[i] {
            i += 1;
            continue;
        }
        let Some(word) = bits.get(i..i + 32) else {
            break;
        };
        let id = word
            .iter()
            .rev()
            .fold(0u32, |acc, &b| (acc << 1) | u32::from(b));
        if id == u32::MAX {
            break;
        }
        out.push(id);
        i += 32;
    }
    out
}

impl Esp32Board {
    /// Attach the device with id `id`: claim its JTAG interface, open its CDC port,
    /// waiting up to `cdc_wait` for the tty to appear, then check by IDCODE that it is an
    /// ESP32-S3. A device that is not keeps its CDC port open only for that check.
    /// Nothing here halts or resets the CPU; the IDCODE read only clocks the TAP. It runs
    /// once per plug, and not at all while another process holds the CDC port.
    pub fn attach(
        id: nusb::DeviceId,
        cdc_wait: Duration,
    ) -> std::result::Result<Self, AttachError> {
        static PLUGIN: Once = Once::new();
        PLUGIN.call_once(probe_rs_espressif::register_plugin);

        let info = nusb::list_devices()
            .wait()?
            .find(|d| d.id() == id)
            .ok_or("device left the bus")?;
        let serial = info.serial_number().ok_or("no USB serial")?.to_owned();
        let jtag_number = info
            .interfaces()
            .find(|i| i.class() == 0xff)
            .ok_or("no vendor (JTAG) interface")?
            .interface_number();
        let device = info.open().wait()?;
        let jtag = match device.claim_interface(jtag_number).wait() {
            Ok(i) => i,
            // macOS kIOReturnExclusiveAccess (0xe00002c5), Linux EBUSY.
            Err(e) if e.kind() == nusb::ErrorKind::Busy => return Err(AttachError::HeldElsewhere),
            Err(e) => return Err(e.into()),
        };

        // The CDC port opens before the IDCODE read: after probe-rs reads the JTAG
        // capability descriptor, the macOS CDC driver's next control request waits ~2 s.
        let deadline = Instant::now() + cdc_wait;
        let (cdc, cdc_path) = loop {
            match open_cdc(&serial) {
                Ok(found) => break found,
                // EBUSY or a held flock: another process has the port.
                Err(e) if e.kind() == serialport::ErrorKind::NoDevice => {
                    return Err(AttachError::HeldElsewhere);
                }
                Err(e) if Instant::now() >= deadline => return Err(e.into()),
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        };

        // Plugs whose IDCODE scan found an ESP32-S3. A replug gets a new DeviceId.
        static S3_PLUGS: Mutex<Option<HashSet<nusb::DeviceId>>> = Mutex::new(None);
        let known = |s: &mut Option<HashSet<_>>| s.get_or_insert_default().contains(&id);
        if !known(&mut S3_PLUGS.lock().unwrap_or_else(|e| e.into_inner())) {
            let idcodes = read_idcodes(&device, &jtag)?;
            if idcodes.is_empty() {
                return Err("JTAG scan found no IDCODE".into());
            }
            if !idcodes.contains(&ESP32S3_IDCODE) {
                let found: Vec<_> = idcodes.iter().map(|c| format!("{c:#010x}")).collect();
                return Err(AttachError::Unsupported(format!(
                    "IDCODE [{}]",
                    found.join(", ")
                )));
            }
            let mut plugs = S3_PLUGS.lock().unwrap_or_else(|e| e.into_inner());
            plugs.get_or_insert_default().insert(id);
        }

        Ok(Self {
            serial,
            chip: "esp32s3".into(),
            device,
            jtag,
            cdc: Some(cdc),
            unread: Vec::new(),
            sent: false,
            cdc_path,
        })
    }

    /// Attach a session on a clone of the held JTAG interface and run `f`. Dropping the
    /// session drops only the clone, so the board stays claimed.
    pub fn with_session<T>(&mut self, f: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let esp = EspUsbJtag::from_interface(&self.device, self.jtag.clone())?;
        let mut session = Probe::new(esp).attach(self.chip.as_str(), Permissions::default())?;
        f(&mut session)
    }

    /// Drop CDC input the OS has buffered but nobody has read yet.
    pub fn clear_input(&mut self) -> io::Result<()> {
        self.unread.clear();
        Ok(self.cdc()?.clear(ClearBuffer::Input)?)
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.unread.is_empty() {
            let n = buf.len().min(self.unread.len());
            buf[..n].copy_from_slice(&self.unread[..n]);
            self.unread.drain(..n);
            return Ok(n);
        }
        self.cdc()?.read(buf)
    }

    /// The CDC port, to wait for output. None if [`Esp32Board::read`] would not wait.
    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        wait_fd(&self.cdc, &self.unread)
    }

    fn cdc(&mut self) -> io::Result<&mut TTYPort> {
        self.cdc.as_mut().ok_or(io::ErrorKind::NotConnected.into())
    }

    /// Send `data` to the CDC port. `TimedOut`: the firmware stopped taking it, or `stop`
    /// returned true first. Then this also reopens the port, see [`write_or_reopen`].
    pub fn write(&mut self, data: &[u8], stop: &dyn Fn() -> bool) -> io::Result<()> {
        let open = || Ok(open_cdc(&self.serial)?.0);
        write_or_reopen(
            &mut self.cdc,
            &mut self.unread,
            data,
            WRITE_TIMEOUT,
            stop,
            open,
        )
    }

    /// Send what the tty takes of `data` right now, without waiting.
    pub fn try_write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = write_now(self.cdc()?, data)?;
        self.sent |= n > 0;
        Ok(n)
    }

    /// Discard what [`Esp32Board::try_write`] sent and the firmware has not read, but for up
    /// to one [`PACKET`] on the board. Nothing tells what the USB driver still holds, so this
    /// reopens the port whenever something was sent since the last time.
    pub fn discard_sent(&mut self) -> io::Result<()> {
        if self.sent {
            self.reopen()?;
            std::thread::sleep(SETTLE);
        }
        Ok(())
    }

    fn reopen(&mut self) -> io::Result<()> {
        self.cdc()?.clear(ClearBuffer::Output)?;
        // The ~2 s that the first control request after a JTAG session waits, see
        // [`Esp32Board`], are gone after any request that is not from the CDC driver. This
        // one asks for the device status. If it fails, only the close takes longer.
        let status = ControlIn {
            control_type: ControlType::Standard,
            recipient: Recipient::Device,
            request: 0,
            value: 0,
            index: 0,
            length: 2,
        };
        let _ = self.jtag.control_in(status, REOPEN).wait();
        reopen(&mut self.cdc, || Ok(open_cdc(&self.serial)?.0))?;
        self.sent = false;
        Ok(())
    }

    pub fn reset(&mut self) -> Result<()> {
        self.before_restart()?;
        self.with_session(restart)
    }

    /// Call before a [`restart`]: it can read out what the USB driver holds, but that is slow.
    fn before_restart(&mut self) -> io::Result<()> {
        if !self.sent {
            return Ok(());
        }
        let cdc = self.cdc.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        save_output(cdc, &mut self.unread);
        self.reopen()
    }
}

/// Reset the board, and discard the serial input it was sent before: neither the reset nor
/// closing the port clears what the board already holds.
fn restart(session: &mut Session) -> Result<()> {
    let mut core = session.core(0)?;
    // `Core::reset` is these two steps, with this timeout.
    core.reset_and_halt(Duration::from_millis(500))?;
    // Only a warning: the reset works, and a flash before it did too.
    if let Err(e) = drain(|register| Ok(core.read_word_32(register)?)) {
        eprintln!("serial input from before the reset may still reach the firmware: {e}");
    }
    Ok(core.run()?)
}

/// Read out the serial input the board holds, and what the USB driver sends after it, while
/// the firmware is halted. `read` reads a register. Gives up after [`DRAIN_LIMIT`] packets,
/// for example if a bad JTAG read makes the status bit look set for good.
fn drain(mut read: impl FnMut(u64) -> Result<u32>) -> Result<()> {
    for _ in 0..DRAIN_LIMIT {
        if read(EP1_CONF)? & OUT_EP_DATA_AVAIL == 0 {
            return Ok(());
        }
        // Reading on when it is empty does no harm.
        for _ in 0..PACKET {
            read(EP1)?;
        }
        // Until the next packet is there.
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("the board still reports unread input".into())
}

/// A TAP reset leaves IDCODE in every TAP's instruction register; one DR scan then
/// shifts all of them out. Read-only: no debug register is touched.
fn read_idcodes(device: &nusb::Device, jtag: &nusb::Interface) -> Result<Vec<u32>> {
    let mut esp = EspUsbJtag::from_interface(device, jtag.clone())?;
    esp.tap_reset()?;
    let dr = esp.write_dr(&[0xff; 16], 128)?;
    let bits: Vec<bool> = (0..dr.len()).map(|i| dr[i]).collect();
    Ok(parse_idcodes(&bits))
}

/// Find and open the CDC port of the board with USB serial `serial`. Not found is
/// `Io(NotFound)`; a port another process holds is `NoDevice`.
fn open_cdc(serial: &str) -> serialport::Result<(TTYPort, String)> {
    let path = serialport::available_ports()?
        .into_iter()
        .find(|p| {
            matches!(&p.port_type, SerialPortType::UsbPort(u)
                if u.vid == ESPRESSIF_VID && u.serial_number.as_deref() == Some(serial))
                && !p.port_name.starts_with("/dev/tty.")
        })
        .map(|p| p.port_name)
        .ok_or_else(|| {
            serialport::Error::new(
                serialport::ErrorKind::Io(std::io::ErrorKind::NotFound),
                format!("no CDC port with serial {serial}"),
            )
        })?;
    // serialport opens exclusive by default on unix (TIOCEXCL). Never try_clone it:
    // dropping any clone runs TIOCNXCL and ends exclusivity for the whole tty.
    let cdc = serialport::new(&path, 115_200)
        .timeout(READ_TIMEOUT)
        .open_native()?;
    set_nonblocking(&cdc)?;
    Ok((cdc, path))
}

/// serialport opens the tty blocking, so a write larger than the free buffer space would
/// ignore the port's timeout.
fn set_nonblocking(port: &TTYPort) -> io::Result<()> {
    let fd = port.as_raw_fd();
    // SAFETY: fcntl on a descriptor `port` keeps open.
    let ok = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if ok {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn wait_fd<'a>(port: &'a Option<TTYPort>, unread: &[u8]) -> Option<BorrowedFd<'a>> {
    let port = port.as_ref().filter(|_| unread.is_empty())?;
    // SAFETY: `port` keeps the descriptor open for as long as it is borrowed.
    Some(unsafe { BorrowedFd::borrow_raw(port.as_raw_fd()) })
}

/// [`write_within`]. After a `TimedOut`, close the port and `open` it again: closing makes
/// the USB driver discard what it already took. It takes up to about 2 s on macOS, see
/// [`Esp32Board`], and what the firmware prints meanwhile can get lost. What it printed
/// before goes to `unread`. Up to one [`PACKET`] is on the board by then: the firmware may
/// still read it, until [`restart`] discards it.
fn write_or_reopen(
    port: &mut Option<TTYPort>,
    unread: &mut Vec<u8>,
    data: &[u8],
    limit: Duration,
    stop: &dyn Fn() -> bool,
    open: impl FnMut() -> io::Result<TTYPort>,
) -> io::Result<()> {
    let cdc = port.as_mut().ok_or(io::ErrorKind::NotConnected)?;
    let result = write_within(cdc, data, limit, stop);
    if matches!(&result, Err(e) if e.kind() == io::ErrorKind::TimedOut) {
        save_output(cdc, unread);
        reopen(port, open)?;
        std::thread::sleep(SETTLE);
    }
    result
}

/// Move what the firmware has printed to `unread`: closing `port` would discard it.
fn save_output(port: &mut TTYPort, unread: &mut Vec<u8>) {
    // In parts: the driver hands on what it holds only as the tty's queue empties. The
    // limit is for firmware that never stops printing.
    let end = Instant::now() + Duration::from_millis(50);
    let mut buf = [0; 4096];
    while Instant::now() < end
        && let Ok(n) = port.read(&mut buf)
    {
        unread.extend(&buf[..n]);
    }
}

/// Close `port`, then `open` it again.
fn reopen(
    port: &mut Option<TTYPort>,
    mut open: impl FnMut() -> io::Result<TTYPort>,
) -> io::Result<()> {
    // First the close: the port is exclusive.
    *port = None;
    let deadline = Instant::now() + REOPEN;
    *port = loop {
        match open() {
            Ok(p) => break Some(p),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    Ok(())
}

/// Write what a non-blocking `port` takes of `data` right now.
fn write_now(port: &mut TTYPort, data: &[u8]) -> io::Result<usize> {
    use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    // serialport waits this long for room.
    port.set_timeout(Duration::ZERO)?;
    let written = port.write(data);
    port.set_timeout(READ_TIMEOUT)?;
    match written {
        Err(e) if matches!(e.kind(), Interrupted | TimedOut | WouldBlock) => Ok(0),
        r => r,
    }
}

/// Write `data` to a non-blocking `port` and wait until the OS has passed it on. Gives up
/// after about `limit` in which no byte left the tty's queue, or once `stop` returns true.
/// Both are `TimedOut`: the tty's queue is dropped, but not what the USB driver already
/// took, about 3 KB on macOS.
/// Not `flush()`: that is tcdrain, which has no timeout.
fn write_within(
    port: &mut TTYPort,
    mut data: &[u8],
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> io::Result<()> {
    use io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    let mut deadline = Instant::now() + limit;
    let mut least_left = usize::MAX;
    loop {
        if !data.is_empty() {
            match port.write(data) {
                Ok(n) => data = &data[n..],
                Err(e) if matches!(e.kind(), Interrupted | TimedOut | WouldBlock) => {}
                Err(e) => return Err(e),
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Counts the queue too: a full tty may take no new bytes until it is half empty.
        let left = data.len() + port.bytes_to_write()? as usize;
        if left == 0 {
            return Ok(());
        }
        if left < least_left {
            least_left = left;
            deadline = Instant::now() + limit;
        }
        if Instant::now() >= deadline || stop() {
            port.clear(ClearBuffer::Output)?;
            return Err(TimedOut.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::flashing;

    fn bits_of(words: &[(u32, usize)]) -> Vec<bool> {
        words
            .iter()
            .flat_map(|&(w, n)| (0..n).map(move |i| w >> i & 1 == 1))
            .collect()
    }

    #[test]
    fn parse_idcodes_s3_two_taps_then_fill() {
        let bits = bits_of(&[(ESP32S3_IDCODE, 32), (ESP32S3_IDCODE, 32), (u32::MAX, 32)]);
        assert_eq!(parse_idcodes(&bits), [ESP32S3_IDCODE, ESP32S3_IDCODE]);
    }

    /// More than any OS buffers for a pty.
    const LARGE: usize = 1 << 20;

    fn pty() -> (TTYPort, TTYPort) {
        let (mut far, mut port) = TTYPort::pair().unwrap();
        for p in [&mut far, &mut port] {
            p.set_timeout(Duration::from_millis(100)).unwrap();
        }
        set_nonblocking(&port).unwrap();
        (far, port)
    }

    #[test]
    fn write_nobody_reads_times_out() {
        let (_far, mut port) = pty();
        let start = Instant::now();
        let e = write_within(
            &mut port,
            &vec![b'x'; LARGE],
            Duration::from_millis(300),
            &|| false,
        );
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(port.bytes_to_write().unwrap(), 0);
    }

    #[test]
    fn cut_off_write_reopens_the_port() {
        use io::ErrorKind::TimedOut;
        use std::io::Read;
        let (mut far, port) = pty();
        far.write_all(b"last words").unwrap();
        let (_far2, port2) = pty();
        let new = port2.as_raw_fd();
        let (mut port, mut port2, mut tries) = (Some(port), Some(port2), 0);
        let open = || {
            let mut buf = [0; 4096];
            loop {
                match far.read(&mut buf) {
                    Err(e) if e.kind() == TimedOut => panic!("the old port is still open"),
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            // The first try fails.
            tries += 1;
            let port2 = if tries > 1 { port2.take() } else { None };
            port2.ok_or(io::ErrorKind::NotFound.into())
        };
        let limit = Duration::from_millis(300);
        let mut unread = Vec::new();
        let data = vec![b'x'; LARGE];
        let e = write_or_reopen(&mut port, &mut unread, &data, limit, &|| false, open);
        assert_eq!(e.unwrap_err().kind(), TimedOut);
        assert_eq!(unread, b"last words");
        // A wait for the port would not see what is left to read.
        assert!(wait_fd(&port, &unread).is_none());
        assert_eq!(wait_fd(&port, b"").unwrap().as_raw_fd(), new);
    }

    #[test]
    fn write_now_never_waits() {
        use std::io::Read;
        let (mut far, mut port) = pty();
        let data: Vec<u8> = (0..LARGE).map(|i| (i % 251) as u8).collect();
        let start = Instant::now();
        let (mut sent, mut refused) = (0, 0);
        // On Linux, a full pty may take a little more a moment later.
        while refused < 100 {
            let n = write_now(&mut port, &data[sent..]).unwrap();
            sent += n;
            refused += usize::from(n == 0);
        }
        assert!(sent < LARGE);
        // With the timeout of a read, this would take 10 s.
        assert!(start.elapsed() < Duration::from_secs(5));
        let mut got = vec![0; sent];
        far.read_exact(&mut got).unwrap();
        assert!(got == data[..sent]);
        // A read of the port waits as before.
        assert_eq!(port.timeout(), READ_TIMEOUT);
    }

    #[test]
    fn complete_write_keeps_the_port() {
        use std::io::Read;
        let (mut far, port) = pty();
        // Open until the reader is done.
        let mut port = Some(port);
        let reader = std::thread::spawn(move || far.read(&mut [0; 16]).unwrap());
        let open = || panic!("reopened");
        let limit = Duration::from_secs(20);
        let mut unread = Vec::new();
        write_or_reopen(&mut port, &mut unread, b"hello", limit, &|| false, open).unwrap();
        assert_eq!(reader.join().unwrap(), 5);
    }

    /// Registers of a board whose USB driver still holds `left` bytes: (their number, reads).
    fn drained(mut left: usize) -> (usize, usize) {
        let mut held = left.min(PACKET);
        let mut reads = 0;
        drain(|register| {
            reads += 1;
            if register == EP1_CONF {
                held = left.min(PACKET);
                return Ok(if held > 0 { OUT_EP_DATA_AVAIL } else { 0 });
            }
            assert_eq!(register, EP1);
            if held > 0 {
                held -= 1;
                left -= 1;
            }
            Ok(0)
        })
        .unwrap();
        (left, reads)
    }

    #[test]
    fn drain_reads_out_every_packet() {
        assert_eq!(drained(1).0, 0);
        assert_eq!(drained(2816).0, 0);
        // A normal reset costs one register read.
        assert_eq!(drained(0), (0, 1));
    }

    #[test]
    fn drain_gives_up_if_the_status_never_clears() {
        drain(|_| Ok(u32::MAX)).unwrap_err();
    }

    #[test]
    fn write_arrives_complete() {
        use std::io::Read;
        let (mut far, mut port) = pty();
        let reader = std::thread::spawn(move || {
            let (mut got, mut buf) = (0, [0; 4096]);
            while got < LARGE {
                got += far.read(&mut buf).unwrap();
            }
            got
        });
        write_within(
            &mut port,
            &vec![b'x'; LARGE],
            Duration::from_secs(20),
            &|| false,
        )
        .unwrap();
        assert_eq!(reader.join().unwrap(), LARGE);
    }

    #[test]
    fn write_slow_reader_outlasts_the_limit() {
        use std::io::Read;
        const LEN: usize = 32 << 10;
        let limit = Duration::from_millis(500);
        let (mut far, mut port) = pty();
        let reader = std::thread::spawn(move || {
            let (mut got, mut buf) = (0, [0; 1024]);
            while got < LEN {
                std::thread::sleep(Duration::from_millis(50));
                got += far.read(&mut buf).unwrap();
            }
            got
        });
        let start = Instant::now();
        write_within(&mut port, &[b'x'; LEN], limit, &|| false).unwrap();
        assert!(start.elapsed() > limit);
        assert_eq!(reader.join().unwrap(), LEN);
    }

    #[test]
    fn write_slow_reader_is_stopped() {
        use std::io::Read;
        let (mut far, mut port) = pty();
        let reader = std::thread::spawn(move || {
            let mut buf = [0; 1024];
            // Ends when `port` closes.
            while far.read(&mut buf).is_ok_and(|n| n > 0) {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        let e = write_within(
            &mut port,
            &vec![b'x'; LARGE],
            Duration::from_secs(20),
            &|| start.elapsed() >= Duration::from_millis(300),
        );
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(port.bytes_to_write().unwrap(), 0);
        drop(port);
        reader.join().unwrap();
    }

    #[test]
    fn causes_are_shown_once() {
        #[derive(Debug)]
        struct E(&'static str, Option<Box<E>>);
        impl std::fmt::Display for E {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for E {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_ref().map(|e| &**e as _)
            }
        }
        let e = |text, cause| E(text, Some(Box::new(cause)));
        let table = E("the table does not fit", None);
        assert_eq!(with_causes(&table), "the table does not fit");
        let nested = e(
            "Bad format.",
            e("not an image: the table does not fit", table),
        );
        assert_eq!(
            with_causes(&nested),
            "Bad format: not an image: the table does not fit"
        );
        // probe-rs hides the reason of espflash behind two of its own errors.
        let e = flashing::FileDownloadError::ImageFormatSpecific {
            format: "esp-idf".into(),
            source: "the partition table does not fit".into(),
        };
        assert_eq!(
            with_causes(&e),
            "An error specific to the esp-idf image format has occurred: the partition table does not fit"
        );
    }

    #[test]
    fn parse_idcodes_riscv_and_bypass() {
        // One BYPASS bit, then an ESP32-C3 TAP, then fill.
        let bits = bits_of(&[(0, 1), (0x5c25, 32), (u32::MAX, 32)]);
        assert_eq!(parse_idcodes(&bits), [0x5c25]);
        assert!(parse_idcodes(&bits_of(&[(u32::MAX, 32)])).is_empty());
    }
}
