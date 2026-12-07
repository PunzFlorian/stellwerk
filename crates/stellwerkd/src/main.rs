//! stellwerkd: the only process holding OS claims on boards. Owns leases, serves the API.
//!
//! Step 1 state: only `stellwerkd proof`, which holds one board and takes commands on
//! stdin, to test that the claim holds (docs/proof-plan.md).

use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use stellwerk_hw::{Esp32Board, IdfImage, Reopen};

fn main() -> stellwerk_hw::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, cmd, serial, chip] = &args[..] else {
        return Err("usage: stellwerkd proof <usb-serial> <chip>".into());
    };
    if cmd != "proof" {
        return Err(format!("unknown command {cmd}").into());
    }
    let mut board = Esp32Board::claim(serial, chip)?;
    println!("HOLDING {} jtag+{}", board.serial, board.cdc_path);
    println!("commands: flash <elf> <bootloader> <partitions.csv> <app-partition> [blank-otadata]");
    println!("          reset [n] | read <secs> | quit");

    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let words: Vec<&str> = line.split_whitespace().collect();
        let t = Instant::now();
        match words[..] {
            ["flash", elf, bootloader, table, part, ref rest @ ..] => {
                let image = IdfImage {
                    elf: PathBuf::from(elf),
                    bootloader: PathBuf::from(bootloader),
                    partition_table: PathBuf::from(table),
                    app_partition: part.into(),
                };
                let blank = (rest == ["blank-otadata"]).then_some(0xd000);
                let (r, reopen) = board.flash(&image, blank);
                report("flash", r, &reopen, t);
            }
            ["reset"] | ["reset", _] => {
                let n: u32 = words.get(1).map_or(Ok(1), |n| n.parse())?;
                for i in 0..n {
                    let t = Instant::now();
                    let (r, reopen) = board.reset();
                    report(&format!("reset {}/{n}", i + 1), r, &reopen, t);
                }
            }
            ["read", secs] => {
                let until = Instant::now() + Duration::from_secs(secs.parse()?);
                let (mut total, mut buf) = (0usize, [0u8; 4096]);
                let mut sample = Vec::new();
                while Instant::now() < until {
                    match board.cdc.read(&mut buf) {
                        Ok(n) => {
                            total += n;
                            if sample.len() < 256 {
                                sample.extend_from_slice(&buf[..n]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(e) => {
                            println!("read error: {e}");
                            break;
                        }
                    }
                }
                println!("read {total} bytes; first: {:?}", String::from_utf8_lossy(&sample));
            }
            ["quit"] => break,
            [] => {}
            _ => println!("unknown: {line}"),
        }
    }
    Ok(())
}

fn report(what: &str, r: stellwerk_hw::Result<()>, reopen: &Reopen, t: Instant) {
    println!(
        "{what}: {} in {:?}; reopen gap {:?}, {} failed reopens{}",
        r.map_or_else(|e| format!("ERROR {e}"), |()| "ok".into()),
        t.elapsed(),
        reopen.gap,
        reopen.failures,
        reopen.last_error.as_deref().map_or(String::new(), |e| format!(" (last: {e})")),
    );
}
