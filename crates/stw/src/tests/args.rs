//! Functions in `main.rs`: arguments, durations, paths and the board table.

use super::*;

#[test]
fn durations() {
    assert_eq!(parse_ttl("10m").unwrap(), 600);
    assert_eq!(parse_ttl("45s").unwrap(), 45);
    assert_eq!(parse_ttl("0s").unwrap(), 0); // the daemon rejects it
    for bad in [
        "",
        "s",
        "m",
        "10",
        "10h",
        "1.5m",
        "+5s",
        "-5s",
        " 5s",
        "99999999999999999999m",
    ] {
        assert!(parse_ttl(bad).is_err(), "{bad:?}");
    }
    assert!(parse_ttl(&format!("{}m", u64::MAX / 2)).is_err());
}

#[test]
fn paths_become_absolute() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(absolute("fw.elf").unwrap(), cwd.join("fw.elf"));
    assert_eq!(absolute("build/a.bin").unwrap(), cwd.join("build/a.bin"));
    assert_eq!(absolute("/abs/fw.elf").unwrap(), Path::new("/abs/fw.elf"));
}

#[test]
fn args_mix_flags_and_positionals() {
    let argv = "flash B --token t fw.elf --bootloader b.bin --private";
    let mut a = Args::parse(argv.split(' ').map(String::from).collect()).unwrap();
    assert_eq!(a.pos, ["flash", "B", "fw.elf"]);
    assert!(a.private);
    assert_eq!(a.need("token").unwrap(), "t");
    assert!(a.need("partitions").is_err());
    let unused = a.done().unwrap_err().to_string();
    assert_eq!(unused, "not used by this command: --bootloader, --private");
    a.claim("stw claim", 60);
    a.get("bootloader");
    assert!(a.done().is_ok());
    assert!(Args::parse(vec!["--token".into()]).is_err());
    assert!(Args::parse(vec!["--nope".into(), "x".into()]).is_err());
}

#[test]
fn wait_takes_only_a_duration() {
    for (argv, wait) in [
        (&["claim", "--wait", ID][..], ""),
        (&["claim", ID, "--wait"], ""),
        (&["claim", "--wait", "10m", ID], "10m"),
        (&["claim", ID, "--wait", "10m"], "10m"),
        (&["claim", ID, "--wait", "--private"], ""),
    ] {
        let mut a = Args::parse(argv.iter().map(|s| s.to_string()).collect()).unwrap();
        assert_eq!(a.pos, ["claim", ID], "{argv:?}");
        assert_eq!(a.get("wait").as_deref(), Some(wait), "{argv:?}");
    }
    // Not a duration, so a third positional: a usage error, not a wait without a limit.
    let a = Args::parse(["claim", ID, "--wait", "10"].map(String::from).into()).unwrap();
    assert_eq!(a.pos, ["claim", ID, "10"]);
}

#[test]
fn discover_columns_align() {
    let board = |id: &str, chip: Option<&str>, state, lease| proto::Board {
        id: id.into(),
        chip: chip.map(Into::into),
        state,
        lease,
    };
    let boards = [
        board(
            ID,
            Some("esp32s3"),
            proto::BoardState::Attached,
            Some(lease_info("bob")),
        ),
        board(
            "AA:02",
            Some("IDCODE [0x5c25]"),
            proto::BoardState::Unsupported,
            None,
        ),
        board("AA:03", None, proto::BoardState::Absent, None),
    ];
    assert_eq!(
        board_table(&boards, &Names::default()),
        "SERIAL             CHIP             STATE        LEASE\n\
         02:00:00:00:00:01  esp32s3          attached     held by bob (test, public read, expires in 60s)\n\
         AA:02              IDCODE [0x5c25]  unsupported  -\n\
         AA:03              -                absent       -\n"
    );
    assert_eq!(
        board_table(&[], &Names::default()),
        "SERIAL  CHIP  STATE  LEASE\n"
    );

    let h = Home::new();
    h.config(&format!("[boards]\nsensor-board = \"{ID}\"\n"));
    assert_eq!(
        board_table(&boards, &h.get().load().unwrap()),
        "SERIAL             CHIP             STATE        LEASE                                            NAME\n\
         02:00:00:00:00:01  esp32s3          attached     held by bob (test, public read, expires in 60s)  sensor-board\n\
         AA:02              IDCODE [0x5c25]  unsupported  -\n\
         AA:03              -                absent       -\n"
    );
}
