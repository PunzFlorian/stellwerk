//! Board discovery, exclusive claim, flash/reset, serial.
//!
//! Step 1 (proof) state: one concrete ESP32 board with built-in USB-Serial-JTAG.
//! The `Board` trait and the fake impl come once the proof holds.

use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use nusb::MaybeFuture;
use probe_rs::flashing::{self, BinLoader, BinOptions, DownloadOptions, ImageLoader};
use probe_rs::probe::Probe;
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
pub struct Esp32Board {
    pub serial: String,
    pub chip: String,
    device: nusb::Device,
    // Each session gets a clone; the OS claim ends only when this one drops too.
    jtag: nusb::Interface,
    pub cdc: Box<dyn SerialPort>,
    pub cdc_path: String,
}

impl Esp32Board {
    /// Claim the board with USB serial number `serial` (the chip's MAC).
    pub fn claim(serial: &str, chip: &str) -> Result<Self> {
        static PLUGIN: Once = Once::new();
        PLUGIN.call_once(probe_rs_espressif::register_plugin);

        let info = nusb::list_devices()
            .wait()?
            .find(|d| {
                d.vendor_id() == ESPRESSIF_VID
                    && d.product_id() == USB_SERIAL_JTAG_PID
                    && d.serial_number() == Some(serial)
            })
            .ok_or_else(|| format!("no ESP USB-JTAG device with serial {serial}"))?;
        let jtag_number = info
            .interfaces()
            .find(|i| i.class() == 0xff)
            .ok_or("no vendor (JTAG) interface")?
            .interface_number();
        let device = info.open().wait()?;
        let jtag = device.claim_interface(jtag_number).wait()?;

        let cdc_path = serialport::available_ports()?
            .into_iter()
            .find(|p| {
                matches!(&p.port_type, SerialPortType::UsbPort(u)
                    if u.vid == ESPRESSIF_VID && u.serial_number.as_deref() == Some(serial))
                    && !p.port_name.starts_with("/dev/tty.")
            })
            .map(|p| p.port_name)
            .ok_or_else(|| format!("no CDC port with serial {serial}"))?;
        // serialport opens exclusive by default on unix (TIOCEXCL).
        let cdc = serialport::new(&cdc_path, 115_200)
            .timeout(Duration::from_millis(100))
            .open()?;

        Ok(Self {
            serial: serial.into(),
            chip: chip.into(),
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

    pub fn reset(&mut self) -> Result<()> {
        self.with_session(|s| Ok(s.core(0)?.reset()?))
    }

    /// Write `image` and reset. Touches only the sectors the image covers.
    pub fn flash(&mut self, image: &IdfImage, blank_otadata: Option<u64>) -> Result<()> {
        self.with_session(|s| {
            if let Some(addr) = blank_otadata {
                let ff = std::env::temp_dir().join("stellwerk-otadata-ff.bin");
                std::fs::write(&ff, [0xffu8; 0x2000])?;
                download_bin(s, &ff, addr)?;
            }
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

fn download_bin(s: &mut Session, path: &Path, base: u64) -> Result<()> {
    let loader = BinLoader(BinOptions {
        base_address: Some(base),
        skip: 0,
    });
    download(s, path, loader)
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
