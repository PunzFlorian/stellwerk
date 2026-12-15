//! Board discovery, exclusive claim, flash/reset, serial.
//!
//! ESP32-S3 with built-in USB-Serial-JTAG only. The daemon reaches the hardware through
//! [`scan`] and [`Esp32Board::attach`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use nusb::MaybeFuture;
use probe_rs::flashing::{self, DownloadOptions, ImageLoader};
use probe_rs::probe::{JtagAccess, Probe};
use probe_rs::{Permissions, Session};
use probe_rs_espressif::espusbjtag::EspUsbJtag;
use probe_rs_espressif::image_format::IdfLoader;
use serialport::{SerialPort, SerialPortType};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

const ESPRESSIF_VID: u16 = 0x303a;
const USB_SERIAL_JTAG_PID: u16 = 0x1001;

/// ESP-IDF image layout for a flash: second-stage bootloader, partition table and the
/// app partition the ELF goes to.
pub struct IdfImage {
    pub elf: PathBuf,
    pub bootloader: PathBuf,
    pub partition_table: PathBuf,
    pub app_partition: String,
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
    pub cdc: Box<dyn SerialPort>,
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
    pub fn clear_input(&mut self) -> std::io::Result<()> {
        Ok(self.cdc.clear(serialport::ClearBuffer::Input)?)
    }

    pub fn reset(&mut self) -> Result<()> {
        self.with_session(|s| Ok(s.core(0)?.reset()?))
    }

    /// Write `image` and reset. Touches only the sectors the image covers.
    pub fn flash(&mut self, image: &IdfImage) -> Result<()> {
        self.with_session(|s| {
            let loader = IdfLoader {
                bootloader: Some(image.bootloader.clone()),
                partition_table: Some(image.partition_table.clone()),
                target_app_partition: Some(image.app_partition.clone()),
                ..Default::default()
            };
            download(s, &image.elf, loader)?;
            Ok(s.core(0)?.reset()?)
        })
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
fn open_cdc(serial: &str) -> serialport::Result<(Box<dyn SerialPort>, String)> {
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
        .open()?;
    Ok((cdc, path))
}

/// Every flash goes through here. The esp32s3 flash algorithm erases 64 KiB sectors, so
/// a write at 0x0 erases 0x0-0xffff, which holds NVS (0x9000) and phy_init. Without
/// `keep_unwritten_bytes` those are wiped; this erased a team board's settings once.
fn download(s: &mut Session, path: &Path, loader: impl ImageLoader) -> Result<()> {
    let mut options = DownloadOptions::default();
    options.keep_unwritten_bytes = true;
    Ok(flashing::download_file_with_options(
        s, path, loader, options,
    )?)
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

    #[test]
    fn parse_idcodes_riscv_and_bypass() {
        // One BYPASS bit, then an ESP32-C3 TAP, then fill.
        let bits = bits_of(&[(0, 1), (0x5c25, 32), (u32::MAX, 32)]);
        assert_eq!(parse_idcodes(&bits), [0x5c25]);
        assert!(parse_idcodes(&bits_of(&[(u32::MAX, 32)])).is_empty());
    }
}
