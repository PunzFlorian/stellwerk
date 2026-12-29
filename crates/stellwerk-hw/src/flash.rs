//! Writing an ESP-IDF image: check its files, let `otadata` decide whether the bootloader
//! will start the app, then write and reset.

use std::path::PathBuf;

use esp_idf_part::PartitionTable;
use probe_rs::flashing::{
    self, DownloadOptions, FlashAlgorithm, FlashLoader, FlashProgress, Flasher,
};
use probe_rs::{MemoryInterface, Session};
use probe_rs_espressif::image_format::IdfLoader;

use crate::{Error, Esp32Board, Result, otadata, with_causes};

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

impl Esp32Board {
    /// Check the files of `image` without touching the board. Like espflash, it panics on
    /// some broken files.
    pub fn check_image(&self, image: &IdfImage) -> Result<()> {
        check_image(&self.chip, image).map(drop)
    }

    /// Write `image` and reset, if the bootloader will then start it. Touches only the
    /// sectors the image covers and, if it selects another app, the one of `otadata`.
    pub fn flash(&mut self, image: &IdfImage) -> Result<Flashed> {
        let chip = self.chip.clone();
        self.before_restart()?;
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
        crate::restart(self)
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

/// Every flash uses these. The esp32s3 flash algorithm erases 64 KiB sectors, so
/// a write at 0x0 erases 0x0-0xffff, which holds NVS (0x9000) and phy_init. Without
/// `keep_unwritten_bytes` those are wiped; this erased a team board's settings once.
fn options() -> DownloadOptions<'static> {
    let mut options = DownloadOptions::default();
    options.keep_unwritten_bytes = true;
    options
}

#[cfg(test)]
mod tests;
