//! Which app the ESP-IDF bootloader starts, from the partition table and `otadata`.
//!
//! Follows `bootloader_utility_get_selected_boot_partition` in ESP-IDF v5.5:
//! <https://github.com/espressif/esp-idf/blob/v5.5/components/bootloader_support/src/bootloader_utility.c#L378>

use crate::{Error, Result};

/// The partition holds one entry at the start of each of its two flash sectors.
pub const SECTOR: u32 = 0x1000;
pub const SIZE: usize = 2 * SECTOR as usize;

/// `esp_ota_select_entry_t`: ota_seq, a 20 byte label, ota_state, CRC of ota_seq.
pub type Entry = [u8; 32];
pub const EMPTY: [Entry; 2] = [[0xff; 32]; 2];

// ota_state. A bootloader with rollback turns PENDING_VERIFY into ABORTED before it selects.
const PENDING_VERIFY: u32 = 1;
const INVALID: u32 = 3;
const ABORTED: u32 = 4;

// Partition types and subtypes.
const APP: u8 = 0;
const FACTORY: u8 = 0;
const OTA_0: u8 = 0x10;
const DATA: u8 = 1;
const DATA_OTA: u8 = 0;

/// What a flash of one app partition has to do so that the new app starts.
#[derive(Debug, PartialEq)]
pub enum Plan {
    Write,
    /// Write, but tell the caller this.
    Warn(String),
    /// Clear `otadata` too, and tell the caller this.
    Clear(String),
    /// The app would not start, for this reason.
    Refuse(String),
}

/// One row of a binary partition table.
struct Partition<'a>(&'a [u8; 32]);

impl Partition<'_> {
    fn is(&self, ty: u8, subtype: u8) -> bool {
        self.0[2..4] == [ty, subtype]
    }

    fn offset(&self) -> u32 {
        word(self.0, 4)
    }

    fn name(&self) -> String {
        let name = self.0[12..28].split(|b| *b == 0).next().unwrap_or_default();
        String::from_utf8_lossy(name).into_owned()
    }
}

/// The rows of `table`, up to its checksum row or end marker.
fn partitions(table: &[u8]) -> impl Iterator<Item = Partition<'_>> {
    let rows = table.as_chunks().0.iter();
    rows.take_while(|r| r[..2] == [0xaa, 0x50]).map(Partition)
}

/// Where `otadata` is, if there is one.
pub fn find(table: &[u8]) -> Option<u32> {
    let mut all = partitions(table);
    all.find(|p| p.is(DATA, DATA_OTA)).map(|p| p.offset())
}

/// The subtype of the app partition `name`.
pub fn app(table: &[u8], name: &str) -> Result<u8> {
    let p = partitions(table).find(|p| p.name() == name && p.0[2] == APP);
    p.map(|p| p.0[3])
        .ok_or_else(|| Error::from(format!("{name} is not an app partition")))
}

/// The subtype of the app that starts without `otadata`.
fn default(table: &[u8]) -> u8 {
    match partitions(table).any(|p| p.is(APP, FACTORY)) {
        true => FACTORY,
        false => OTA_0,
    }
}

/// The name of the app partition that starts without `otadata`.
pub fn default_app(table: &[u8]) -> Result<String> {
    let subtype = default(table);
    let p = partitions(table).find(|p| p.is(APP, subtype));
    p.map(|p| p.name()).ok_or_else(|| {
        "no factory or ota_0 partition in the partition table; name an app partition".into()
    })
}

/// What to do to flash the app partition `target`, with `otadata` as it is on the board.
pub fn plan(table: &[u8], target: &str, otadata: &[Entry; 2]) -> Result<Plan> {
    let app = app(table, target)?;
    let name = |subtype| {
        let p = partitions(table).find(|p| p.is(APP, subtype));
        p.map_or_else(|| format!("ota_{}", subtype - OTA_0), |p| p.name())
    };
    let default = default(table);
    let slots = partitions(table).filter(|p| p.0[2] == APP && p.0[3] & 0xf0 == OTA_0);
    let slots = slots.count() as u32;
    let starts = |skip: &[u32]| {
        let usable = otadata
            .iter()
            .filter(|e| valid(e) && !skip.contains(&word(*e, 24)));
        match usable.map(|e| word(e, 0)).max() {
            Some(seq) if slots > 0 => OTA_0 + (seq.wrapping_sub(1) % slots) as u8,
            _ => default,
        }
    };
    // Whether the bootloader on the board has rollback is not known, so the app has to
    // start either way.
    let starts = [
        starts(&[INVALID, ABORTED]),
        starts(&[INVALID, ABORTED, PENDING_VERIFY]),
    ];
    let default_name = name(default);
    Ok(match starts.into_iter().find(|s| *s != app) {
        None if otadata != &EMPTY && !otadata.iter().any(valid) => Plan::Warn(format!(
            "warning: otadata is not in the ESP-IDF format; left as it is, {target} should start"
        )),
        None => Plan::Write,
        Some(other) if app == default => Plan::Clear(format!(
            "otadata selected {}; cleared it, so {target} starts",
            name(other)
        )),
        Some(other) => Plan::Refuse(format!(
            "the bootloader {} start {}, not the new app in {target}. Flash {default_name}, or switch slots from the firmware",
            if starts.contains(&app) {
                "may"
            } else {
                "would"
            },
            name(other)
        )),
    })
}

fn valid(e: &Entry) -> bool {
    let seq = word(e, 0);
    seq != u32::MAX && word(e, 28) == crc(seq)
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `esp_rom_crc32_le(UINT32_MAX, &seq, 4)`: CRC-32, but starting from 0.
fn crc(seq: u32) -> u32 {
    let step = |c: u32, _| (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg());
    !(0..32).fold(seq, step)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NEW: u32 = 0;
    const VALID: u32 = 2;
    const UNDEFINED: u32 = u32::MAX;
    const NONE: Entry = [0xff; 32];
    const JUNK: Entry = [0x5a; 32];

    /// A binary table of (type, subtype, offset, name).
    pub(crate) fn table(rows: &[(u8, u8, u32, &str)]) -> Vec<u8> {
        let mut t = Vec::new();
        for (ty, subtype, offset, name) in rows {
            let mut r = [0; 32];
            r[..4].copy_from_slice(&[0xaa, 0x50, *ty, *subtype]);
            r[4..8].copy_from_slice(&offset.to_le_bytes());
            r[12..12 + name.len()].copy_from_slice(name.as_bytes());
            t.extend(r);
        }
        t.extend([0xff; 32]);
        t
    }

    pub(crate) fn two_slots() -> Vec<u8> {
        table(&[
            (1, 2, 0x9000, "nvs"),
            // Found by type, not by name.
            (1, 0, 0xd000, "boot_choice"),
            (0, 0x10, 0x10000, "ota_0"),
            (0, 0x11, 0x110000, "ota_1"),
        ])
    }

    fn with_factory() -> Vec<u8> {
        table(&[
            (1, 0, 0xd000, "otadata"),
            (0, 0, 0x10000, "factory"),
            (0, 0x10, 0x110000, "ota_0"),
            (0, 0x11, 0x210000, "ota_1"),
        ])
    }

    pub(crate) fn entry(seq: u32, state: u32) -> Entry {
        let mut e = NONE;
        e[..4].copy_from_slice(&seq.to_le_bytes());
        e[24..28].copy_from_slice(&state.to_le_bytes());
        e[28..].copy_from_slice(&crc(seq).to_le_bytes());
        e
    }

    /// As Python's `binascii.crc32(struct.pack('I', seq), 0xFFFFFFFF)`, which ESP-IDF's
    /// otatool.py uses.
    #[test]
    fn crc_is_the_one_of_esp_idf() {
        let want = [0xffffffff, 0x4743989a, 0x55f63774, 0xed4a5011];
        assert_eq!([0, 1, 2, 3].map(crc), want);
    }

    #[test]
    fn finds_partitions_by_type() {
        assert_eq!(find(&two_slots()), Some(0xd000));
        assert_eq!(find(&table(&[(0, 0, 0x10000, "otadata")])), None);
        assert_eq!(app(&two_slots(), "ota_1").unwrap(), 0x11);
        for name in ["nvs", "boot_choice", "ota_7"] {
            let e = app(&two_slots(), name).unwrap_err().to_string();
            assert_eq!(e, format!("{name} is not an app partition"));
        }
    }

    #[test]
    fn default_app_goes_by_subtype() {
        assert_eq!(default_app(&two_slots()).unwrap(), "ota_0");
        assert_eq!(default_app(&with_factory()).unwrap(), "factory");
        let named = [
            (1, 2, 0x9000, "factory"),
            (0, 0x11, 0x10000, "ota_1"),
            (0, 0x10, 0x110000, "slot_a"),
        ];
        assert_eq!(default_app(&table(&named)).unwrap(), "slot_a");
        let e = default_app(&table(&named[..2])).unwrap_err().to_string();
        assert!(e.starts_with("no factory or ota_0 partition"), "{e}");
    }

    /// Every target with every kind of `otadata`: W write, ! write and warn, C clear,
    /// R refuse.
    #[test]
    fn every_combination() {
        let e = entry;
        // Targets: ota_0, ota_1 without a factory partition; factory, ota_0, ota_1 with one.
        let cases = [
            ("empty", [NONE, NONE], "WR WRR"),
            ("ota_0", [e(1, UNDEFINED), NONE], "WR CWR"),
            ("ota_1", [NONE, e(2, UNDEFINED)], "CW CRW"),
            ("ota_1, then ota_0", [e(3, VALID), e(2, VALID)], "WR CWR"),
            ("ota_0, then ota_1", [e(3, VALID), e(4, VALID)], "CW CRW"),
            ("ota_1 new", [e(1, VALID), e(2, NEW)], "CW CRW"),
            // With rollback the bootloader goes back to ota_0, without it starts ota_1.
            (
                "ota_1 pending",
                [e(1, VALID), e(2, PENDING_VERIFY)],
                "CR CRR",
            ),
            ("only ota_1 pending", [NONE, e(2, PENDING_VERIFY)], "CR CRR"),
            ("only ota_0 pending", [e(1, PENDING_VERIFY), NONE], "WR CRR"),
            (
                "old ota_1 pending",
                [e(3, VALID), e(2, PENDING_VERIFY)],
                "WR CWR",
            ),
            ("ota_1 aborted", [e(1, VALID), e(2, ABORTED)], "WR CWR"),
            ("ota_1 invalid", [e(1, VALID), e(2, INVALID)], "WR CWR"),
            ("both bad", [e(1, INVALID), e(2, ABORTED)], "WR WRR"),
            ("junk", [JUNK, JUNK], "!R !RR"),
            (
                "half written",
                [
                    NONE,
                    [&[2, 0, 0, 0][..], &[0xff; 28]]
                        .concat()
                        .try_into()
                        .unwrap(),
                ],
                "!R !RR",
            ),
            ("junk and ota_1", [JUNK, e(2, VALID)], "CW CRW"),
        ];
        for (what, otadata, want) in cases {
            let got = |table: &[u8], targets: &[&str]| -> String {
                let plans = targets.iter().map(|t| plan(table, t, &otadata).unwrap());
                plans
                    .map(|p| match p {
                        Plan::Write => 'W',
                        Plan::Warn(_) => '!',
                        Plan::Clear(_) => 'C',
                        Plan::Refuse(_) => 'R',
                    })
                    .collect()
            };
            let two = got(&two_slots(), &["ota_0", "ota_1"]);
            let factory = got(&with_factory(), &["factory", "ota_0", "ota_1"]);
            assert_eq!(format!("{two} {factory}"), want, "{what}");
        }
        // No OTA slots: whatever otadata says, the bootloader starts the factory app.
        let one = table(&[(1, 0, 0xd000, "otadata"), (0, 0, 0x10000, "factory")]);
        let p = plan(&one, "factory", &[e(2, VALID), NONE]).unwrap();
        assert_eq!(p, Plan::Write);
    }

    #[test]
    fn messages() {
        let ota_1 = [NONE, entry(2, VALID)];
        let pending = [NONE, entry(2, PENDING_VERIFY)];
        let plan = |target, otadata| plan(&two_slots(), target, otadata).unwrap();
        assert_eq!(
            plan("ota_0", &ota_1),
            Plan::Clear("otadata selected ota_1; cleared it, so ota_0 starts".into())
        );
        assert_eq!(
            plan("ota_0", &[JUNK, NONE]),
            Plan::Warn(
                "warning: otadata is not in the ESP-IDF format; left as it is, ota_0 should start"
                    .into()
            )
        );
        assert_eq!(
            plan("ota_1", &EMPTY),
            Plan::Refuse("the bootloader would start ota_0, not the new app in ota_1. Flash ota_0, or switch slots from the firmware".into())
        );
        assert_eq!(
            plan("ota_1", &pending),
            Plan::Refuse("the bootloader may start ota_0, not the new app in ota_1. Flash ota_0, or switch slots from the firmware".into())
        );
    }
}
