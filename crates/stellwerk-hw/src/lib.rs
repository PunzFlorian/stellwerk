//! Board discovery, exclusive claim, flash/reset, serial.
//!
//! ESP32-S3 with built-in USB-Serial-JTAG only. The daemon reaches the hardware through
//! [`scan`] and [`Esp32Board::attach`].

mod otadata;

use std::collections::HashSet;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use esp_idf_part::PartitionTable;
use nusb::MaybeFuture;
use probe_rs::flashing::{
    self, DownloadOptions, FlashAlgorithm, FlashLoader, FlashProgress, Flasher,
};
use probe_rs::probe::{JtagAccess, Probe};
use probe_rs::{MemoryInterface, Permissions, Session};
use probe_rs_espressif::espusbjtag::EspUsbJtag;
use probe_rs_espressif::image_format::IdfLoader;
use serialport::{ClearBuffer, SerialPort, SerialPortType, TTYPort};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

const ESPRESSIF_VID: u16 = 0x303a;
const USB_SERIAL_JTAG_PID: u16 = 0x1001;

/// How long a serial write may go without the firmware taking any of it. A slow write
/// that keeps moving may take longer, until the caller stops it; the board thread does
/// nothing else meanwhile.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// ESP-IDF image layout for a flash: second-stage bootloader, partition table and the
/// app partition the ELF goes to.
pub struct IdfImage {
    pub elf: PathBuf,
    pub bootloader: PathBuf,
    pub partition_table: PathBuf,
    /// Default: the app partition that starts without `otadata`.
    pub app_partition: Option<String>,
}

/// How a flash ended, unless what is on the flash or whether the board runs is unknown.
#[derive(Debug, PartialEq)]
pub enum Flashed {
    /// The image is written and the board reset. Carries what the caller should know.
    Done(Option<String>),
    /// Nothing was written, as the new app would not start; the board was reset.
    Refused(String),
    /// It failed for this reason before anything was written; the board was reset.
    Failed(String),
}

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

    /// Check the files of `image` without touching the board. Like espflash, it panics on
    /// some broken files.
    pub fn check_image(&self, image: &IdfImage) -> Result<()> {
        check_image(&self.chip, image).map(drop)
    }

    /// Write `image` and reset, if the bootloader will then start it. Touches only the
    /// sectors the image covers and, if it selects another app, the one of `otadata`.
    pub fn flash(&mut self, image: &IdfImage) -> Result<Flashed> {
        let chip = self.chip.clone();
        self.with_session(|s| match check_image(&chip, image) {
            Ok((table, app)) => flash(s, &table, image, &app),
            Err(e) => not_written(s, e),
        })
    }
}

/// The steps of a flash that touch the chip, so tests can run without one.
trait Chip {
    type Staged;
    fn read_otadata(&mut self, at: u32) -> Result<[otadata::Entry; 2]>;
    /// Prepare to write `image`, whose partition table has to be `table`, to the partition
    /// `app`, and to clear the `otadata` at `clear` with it. Writes nothing yet, but stops
    /// the app.
    fn stage(
        &mut self,
        image: &IdfImage,
        app: &str,
        table: &[u8],
        clear: Option<u32>,
    ) -> Result<Self::Staged>;
    fn write(&mut self, staged: Self::Staged) -> Result<()>;
    fn reset(&mut self) -> Result<()>;
}

/// Write `image` with the partition table `table` to the partition `app`. That table counts, not the one on the
/// board: it is the one the bootloader finds afterwards.
fn flash(chip: &mut impl Chip, table: &[u8], image: &IdfImage, app: &str) -> Result<Flashed> {
    use otadata::Plan;
    let at = otadata::find(table);
    let entries = at.map_or(Ok(otadata::EMPTY), |at| chip.read_otadata(at));
    let (clear, note) = match entries.and_then(|e| otadata::plan(table, app, &e)) {
        Err(e) => return not_written(chip, e),
        Ok(Plan::Write) => (None, None),
        Ok(Plan::Warn(note)) => (None, Some(note)),
        Ok(Plan::Clear(note)) => (at, Some(note)),
        Ok(Plan::Refuse(why)) => {
            // Reading stopped the app.
            chip.reset()?;
            return Ok(Flashed::Refused(why));
        }
    };
    let staged = match chip.stage(image, app, table, clear) {
        Ok(staged) => staged,
        Err(e) => return not_written(chip, e),
    };
    chip.write(staged)?;
    chip.reset()?;
    Ok(Flashed::Done(note))
}

/// The end of a flash that failed with `e` before [`Chip::write`]: the old app runs again.
fn not_written(chip: &mut impl Chip, e: Error) -> Result<Flashed> {
    match chip.reset() {
        Ok(()) => Ok(Flashed::Failed(with_causes(&*e))),
        // `e` says more than the error of the reset.
        Err(_) => Err(e),
    }
}

impl Chip for Session {
    type Staged = FlashLoader;

    /// probe-rs keeps its flash read to itself, so this calls the flash algorithm's read
    /// function as a vendor function.
    fn read_otadata(&mut self, at: u32) -> Result<[otadata::Entry; 2]> {
        const READ: &str = "ReadFlash";
        let target = self.target();
        let mut raw = target.flash_algorithms[0].clone();
        let read = raw.pc_read.ok_or("the flash algorithm cannot read")?;
        raw.vendor_functions.insert(READ.into(), read);
        let core = &target.cores[0].name;
        let algorithm = FlashAlgorithm::assemble_from_raw_with_core(&raw, core, target)?;
        let buffer = algorithm.page_buffers[0];
        let mut flasher = Flasher::new(target, 0, &raw)?;

        let mut entries = otadata::EMPTY;
        let len = entries[0].len() as u64;
        let codes = flasher.run_verify(self, &mut FlashProgress::empty(), |f, _| {
            let mut read = |i: u64| {
                let from = u64::from(at) + i * u64::from(otadata::SECTOR);
                f.call_vendor_function(READ, [Some(from), Some(len), Some(buffer + i * len), None])
            };
            Ok([read(0)?, read(1)?])
        })?;
        if codes != [0, 0] {
            return Err(format!("reading otadata failed: {codes:?}").into());
        }
        self.core(0)?.read(buffer, entries.as_flattened_mut())?;
        Ok(entries)
    }

    fn stage(
        &mut self,
        image: &IdfImage,
        app: &str,
        table: &[u8],
        clear: Option<u32>,
    ) -> Result<FlashLoader> {
        let mut staged = flashing::build_loader(self, &image.elf, loader(image, app), None)?;
        check_table(&staged, table)?;
        if let Some(at) = clear {
            clear_otadata(&mut staged, at)?;
        }
        Ok(staged)
    }

    fn write(&mut self, staged: FlashLoader) -> Result<()> {
        Ok(staged.commit(self, options())?)
    }

    fn reset(&mut self) -> Result<()> {
        Ok(self.core(0)?.reset()?)
    }
}

/// probe-rs read the partition table file again. With another table, `otadata` may be
/// elsewhere, and clearing it could wipe NVS.
fn check_table(staged: &FlashLoader, table: &[u8]) -> Result<()> {
    if staged.data().any(|(_, d)| d.ends_with(table)) {
        return Ok(());
    }
    Err("the partition table file changed during the flash".into())
}

/// With the image, not after it: `otadata` is usually in the first 64 KiB, and this way
/// they are erased only once.
fn clear_otadata(staged: &mut FlashLoader, at: u32) -> Result<()> {
    Ok(staged.add_data(at.into(), &[0xff; otadata::SIZE])?)
}

fn loader(image: &IdfImage, app: &str) -> IdfLoader {
    IdfLoader {
        bootloader: Some(image.bootloader.clone()),
        partition_table: Some(image.partition_table.clone()),
        target_app_partition: Some(app.into()),
        ..Default::default()
    }
}

/// Returns the partition table in its binary form and the name of the app partition.
fn check_image(chip: &str, image: &IdfImage) -> Result<(Vec<u8>, String)> {
    // espflash does not name the file it cannot read.
    for p in [&image.elf, &image.bootloader, &image.partition_table] {
        std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let app = match &image.app_partition {
        Some(name) => name.clone(),
        // Not espflash's default: that is the partition named "factory", else the first app.
        None => {
            let table = PartitionTable::try_from(std::fs::read(&image.partition_table)?)?;
            otadata::default_app(&table.to_bin()?)?
        }
    };
    let table = loader(image, &app).check(chip, &std::fs::read(&image.elf)?)?;
    otadata::app(&table, &app)?;
    Ok((table, app))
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

/// Every flash uses these. The esp32s3 flash algorithm erases 64 KiB sectors, so
/// a write at 0x0 erases 0x0-0xffff, which holds NVS (0x9000) and phy_init. Without
/// `keep_unwritten_bytes` those are wiped; this erased a team board's settings once.
fn options() -> DownloadOptions<'static> {
    let mut options = DownloadOptions::default();
    options.keep_unwritten_bytes = true;
    options
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// An ELF for Xtensa with no code and one section, named so that espflash accepts it.
    fn tiny_elf() -> Vec<u8> {
        let names = b"\0.rodata_desc\0\0\0";
        let mut elf = vec![0u8; 52];
        elf[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
        for (at, v) in [(16, 2), (18, 94), (20, 1), (32, 52 + 16), (40, 52)] {
            elf[at] = v;
        }
        // Section header size, count, and the index of the name table.
        for (at, v) in [(46, 40), (48, 2), (50, 1)] {
            elf[at] = v;
        }
        elf.extend(names);
        elf.extend([0; 40]);
        for v in [1u32, 3, 0, 0, 52, names.len() as u32, 0, 0, 1, 0] {
            elf.extend(v.to_le_bytes());
        }
        elf
    }

    #[test]
    fn check_image_finds_bad_files() {
        let dir = std::env::temp_dir().join(format!("stellwerk-hw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, data: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            p
        };
        // Header with one 16-byte segment, then padding, checksum and hash.
        let mut boot = vec![0u8; 96];
        (boot[0], boot[1], boot[28]) = (0xe9, 1, 16);
        let table = b"nvs,data,nvs,0x9000,0x6000,\nfactory,app,factory,0x10000,0x700000,\n";
        let good = || IdfImage {
            elf: file("app.elf", &tiny_elf()),
            bootloader: file("boot.bin", &boot),
            partition_table: file("table.csv", table),
            app_partition: Some("factory".into()),
        };
        let check = |image: IdfImage| {
            std::panic::catch_unwind(|| check_image("esp32s3", &image).map_err(|e| e.to_string()))
                .unwrap_or_else(|_| Err("panicked".into()))
        };
        let (table, app) = check(good()).unwrap();
        assert_eq!(otadata::app(&table, &app).unwrap(), 0);
        // espflash would take ota_1 here, the first app.
        let slots = IdfImage {
            partition_table: file(
                "slots.csv",
                b"ota_1,app,ota_1,0x10000,0x10000,\nslot_a,app,ota_0,0x20000,0x100000,\n",
            ),
            app_partition: None,
            ..good()
        };
        assert_eq!(check(slots).unwrap().1, "slot_a");
        let nvs = IdfImage {
            partition_table: file(
                "data.csv",
                b"x,data,nvs,0x9000,0x7000,\nfactory,app,factory,0x10000,0x700000,\n",
            ),
            app_partition: Some("x".into()),
            ..good()
        };
        assert_eq!(check(nvs).unwrap_err(), "x is not an app partition");

        let missing = dir.join("missing.bin");
        let bad = [
            IdfImage {
                elf: missing.clone(),
                ..good()
            },
            IdfImage {
                bootloader: missing.clone(),
                ..good()
            },
            IdfImage {
                partition_table: missing.clone(),
                ..good()
            },
        ];
        for image in bad {
            let e = check(image).unwrap_err();
            assert!(e.starts_with(&missing.display().to_string()), "{e}");
        }
        let bad = [
            IdfImage {
                elf: file("empty", b""),
                ..good()
            },
            IdfImage {
                bootloader: file("empty", b""),
                ..good()
            },
            IdfImage {
                bootloader: file("short", &boot[..40]),
                ..good()
            },
            IdfImage {
                partition_table: file("empty", b""),
                ..good()
            },
            IdfImage {
                app_partition: Some("ota_7".into()),
                ..good()
            },
        ];
        for image in bad {
            assert!(check(image).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Records the steps of a flash. Those that start with one of the last field fail.
    struct Log([otadata::Entry; 2], Vec<String>, &'static [&'static str]);

    impl Log {
        fn step(&mut self, step: String) -> Result<()> {
            let fails = self.2.iter().find(|f| step.starts_with(**f));
            self.1.push(step);
            fails.map_or(Ok(()), |f| Err(format!("{f} failed").into()))
        }
    }

    impl Chip for Log {
        type Staged = Option<u32>;
        fn read_otadata(&mut self, at: u32) -> Result<[otadata::Entry; 2]> {
            self.step(format!("read {at:#x}"))?;
            Ok(self.0)
        }
        fn stage(
            &mut self,
            _: &IdfImage,
            _: &str,
            _: &[u8],
            clear: Option<u32>,
        ) -> Result<Option<u32>> {
            self.step("stage".into())?;
            Ok(clear)
        }
        fn write(&mut self, clear: Option<u32>) -> Result<()> {
            self.step(format!("write, clear {clear:x?}"))
        }
        fn reset(&mut self) -> Result<()> {
            self.step("reset".into())
        }
    }

    fn run_flash(
        table: &[u8],
        target: &str,
        entries: [otadata::Entry; 2],
        fail: &'static [&'static str],
    ) -> (Result<Flashed>, String) {
        let image = IdfImage {
            elf: "/fw/app.elf".into(),
            bootloader: "/fw/boot.bin".into(),
            partition_table: "/fw/table.csv".into(),
            app_partition: None,
        };
        let mut chip = Log(entries, vec![], fail);
        let r = flash(&mut chip, table, &image, target);
        (r, chip.1.join("; "))
    }

    #[test]
    fn flash_steps() {
        use otadata::tests::{entry, table, two_slots};
        let run = |table: &[u8], target: &str, entries| {
            let (r, log) = run_flash(table, target, entries, &[]);
            (r.unwrap(), log)
        };
        let ota_1 = [otadata::EMPTY[0], entry(2, 2)];

        let (r, log) = run(&two_slots(), "ota_1", ota_1);
        assert_eq!(r, Flashed::Done(None));
        assert_eq!(log, "read 0xd000; stage; write, clear None; reset");

        let (r, log) = run(&two_slots(), "ota_0", ota_1);
        assert!(matches!(r, Flashed::Done(Some(n)) if n.contains("cleared")));
        assert_eq!(log, "read 0xd000; stage; write, clear Some(d000); reset");

        let (r, log) = run(&two_slots(), "ota_0", [[0x5a; 32]; 2]);
        assert!(matches!(r, Flashed::Done(Some(n)) if n.starts_with("warning: ")));
        assert_eq!(log, "read 0xd000; stage; write, clear None; reset");

        // Refused: nothing is written, and the old app runs again.
        let (r, log) = run(&two_slots(), "ota_1", otadata::EMPTY);
        assert!(matches!(r, Flashed::Refused(_)));
        assert_eq!(log, "read 0xd000; reset");

        // Without otadata there is nothing to read.
        let plain = table(&[(0, 0, 0x10000, "factory"), (0, 0x10, 0x110000, "ota_0")]);
        let (r, log) = run(&plain, "factory", ota_1);
        assert_eq!(
            (r, &*log),
            (Flashed::Done(None), "stage; write, clear None; reset")
        );
        let (r, log) = run(&plain, "ota_0", ota_1);
        assert!(matches!(r, Flashed::Refused(_)));
        assert_eq!(log, "reset");
    }

    #[test]
    fn only_a_failure_before_the_write_is_failed() {
        let run = |fail| {
            let table = otadata::tests::two_slots();
            let (r, log) = run_flash(&table, "ota_0", otadata::EMPTY, fail);
            (r.map_err(|e| e.to_string()), log)
        };
        let failed = |why: &str| Ok(Flashed::Failed(why.into()));
        let error = |why: &str| Err(why.to_string());
        let written = "read 0xd000; stage; write, clear None";

        assert_eq!(
            run(&["read"]),
            (failed("read failed"), "read 0xd000; reset".into())
        );
        assert_eq!(
            run(&["stage"]),
            (failed("stage failed"), "read 0xd000; stage; reset".into())
        );
        // The board does not run again.
        assert_eq!(
            run(&["read", "reset"]),
            (error("read failed"), "read 0xd000; reset".into())
        );
        assert_eq!(
            run(&["stage", "reset"]),
            (error("stage failed"), "read 0xd000; stage; reset".into())
        );
        // Something may be written.
        assert_eq!(run(&["write"]), (error("write failed"), written.into()));
        assert_eq!(
            run(&["reset"]),
            (error("reset failed"), format!("{written}; reset"))
        );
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

    /// Clearing writes otadata and nothing around it; probe-rs puts the rest of the erased
    /// sector back, NVS included.
    #[test]
    fn clearing_leaves_nvs_alone() {
        probe_rs_espressif::register_plugin();
        let registry = probe_rs::config::Registry::from_builtin_families();
        let target = registry.get_target_by_name("esp32s3").unwrap();
        let mut staged = target.flash_loader();
        // The partition table and an app around NVS (0x9000) and otadata.
        staged.add_data(0x8000, &[1; 0xc00]).unwrap();
        staged.add_data(0x10000, &[2; 64]).unwrap();
        clear_otadata(&mut staged, 0xd000).unwrap();
        let data = &staged.flash_builder().data;
        let ranges: Vec<_> = data.iter().map(|(a, d)| (*a, d.len())).collect();
        assert_eq!(ranges, [(0x8000, 0xc00), (0xd000, 0x2000), (0x10000, 64)]);
        assert!(data[&0xd000].iter().all(|b| *b == 0xff));
        assert!(options().keep_unwritten_bytes);
    }

    #[test]
    fn another_table_is_an_error() {
        probe_rs_espressif::register_plugin();
        let registry = probe_rs::config::Registry::from_builtin_families();
        let target = registry.get_target_by_name("esp32s3").unwrap();
        let mut staged = target.flash_loader();
        staged.add_data(0x0, &[3; 0x100]).unwrap();
        staged.add_data(0x8000, &[1; 0xc00]).unwrap();
        staged.add_data(0x10000, &[2; 64]).unwrap();
        check_table(&staged, &[1; 0xc00]).unwrap();
        assert!(check_table(&staged, &[4; 0xc00]).is_err());
    }

    #[test]
    fn parse_idcodes_riscv_and_bypass() {
        // One BYPASS bit, then an ESP32-C3 TAP, then fill.
        let bits = bits_of(&[(0, 1), (0x5c25, 32), (u32::MAX, 32)]);
        assert_eq!(parse_idcodes(&bits), [0x5c25]);
        assert!(parse_idcodes(&bits_of(&[(u32::MAX, 32)])).is_empty());
    }
}
