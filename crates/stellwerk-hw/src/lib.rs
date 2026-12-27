//! Board discovery, exclusive claim, flash/reset, serial.
//!
//! ESP32-S3 with built-in USB-Serial-JTAG only. The daemon reaches the hardware through
//! [`scan`] and [`Esp32Board::attach`].

mod flash;
mod otadata;

use std::collections::HashSet;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use nusb::MaybeFuture;
use probe_rs::probe::{JtagAccess, Probe};
use probe_rs::{Permissions, Session};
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
    pub cdc: TTYPort,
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
            cdc,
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
        Ok(self.cdc.clear(ClearBuffer::Input)?)
    }

    /// Send `data` to the CDC port. `TimedOut`: the firmware stopped taking it, or `stop`
    /// returned true first.
    pub fn write(&mut self, data: &[u8], stop: &dyn Fn() -> bool) -> io::Result<()> {
        write_within(&mut self.cdc, data, WRITE_TIMEOUT, stop)
    }

    pub fn reset(&mut self) -> Result<()> {
        self.with_session(|s| Ok(s.core(0)?.reset()?))
    }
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
        .timeout(Duration::from_millis(100))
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

/// Write `data` to a non-blocking `port` and wait until the OS has passed it on. Gives up
/// after about `limit` in which no byte left the tty's queue, or once `stop` returns true.
/// Both are `TimedOut`: the tty's queue is dropped, but not what the USB driver already
/// took: on macOS about 3 KB reached the firmware after its next reset.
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
