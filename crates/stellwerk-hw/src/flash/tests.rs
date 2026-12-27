use super::*;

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
