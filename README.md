<h1 align="center">
  <img src="assets/icon.svg" width="56" align="absmiddle" alt="">
  Stellwerk
</h1>

<p align="center">
  Share ESP32-S3 boards between agents, scripts and people, without getting in each other's way.
</p>

Stellwerk gives agents and tools time-limited leases on connected ESP32-S3 boards: only the
holder can flash, reset or release a board. A daemon holds the boards, and everyone works with them through it:

- **Flash** an ESP-IDF build: bootloader, partition table and app
- **Reset** a board, read its serial output live and send input to it
- **Watch** the serial output of a board that someone else is using, unless their lease is private
- **Keep a serial program connected** all the time, on a [virtual serial port](#virtual-serial-port)
- **Work in parallel** on several boards, each with its own lease
- **Connect agents** over MCP with `stw mcp`

While someone holds a board, every other claim gets `busy, held by <holder>`, or waits in
line with `stw claim --wait`. Two agents flashing the same board no longer overwrite each
other silently.

<p align="center">
  <img src="assets/stellwerk.gif" width="800" alt="Client 1 claims board 1 through stellwerkd and flashes it. Client 2 also tries to claim it and gets: busy, held by client 1. After client 1 releases the board, client 2 claims it. A second board joins, and both clients flash in parallel.">
</p>

**Early (0.1). ESP32-S3 with built-in USB-Serial-JTAG. Tested on macOS. Linux builds
and passes CI, but is untested with a board and ships no udev rule. No Windows. Local
only: no network access.**

## Usage

```sh
stellwerkd                              # in its own terminal: claims every connected board
stw discover                            # list boards and who holds them
B=3C:84:27:00:00:01                     # a board's USB serial number, from discover
T=$(stw claim $B --purpose "test fix")  # take a 10-minute lease, keep its token
# write an ESP-IDF build, then reset the board
stw flash $B --token $T firmware.elf --bootloader bootloader.bin --partitions partitions.csv
stw monitor $B --token $T               # serial output from now on; stdin goes to the board
stw release $B --token $T               # free the board for the next claim
```

To flash with only the ELF, put a `stellwerk.toml` in your firmware project. Paths in it are
relative to the file:

```toml
bootloader = "bootloader.bin"
partitions = "partitions.csv"
```

`stw flash` looks for it in the directory of the ELF and upward, up to the root of the Git
repository, and says which file it used. The flags win over the file. If your target directory
is outside the project, the file is not found; pass the flags. A file that belongs to another
user (except root) is refused. Without `--app-partition`, the app goes to `factory`, or to
`ota_0` if there is no factory partition.

`stw monitor` shows output from the moment it starts. To see the boot log, leave it
running in a second terminal, then flash or run `stw reset $B --token $T`.

Without `--token`, `stw monitor` claims a free board and releases it on exit. With
`--token`, it keeps renewing your lease and does not release it. Either way the board
stays taken while it runs, also in the background (`stw monitor $B > log &`).

If the board is busy, `stw claim $B --wait` waits in line until it has the lease, and
`--wait 10m` gives up after 10 minutes. stdout has only the token, so
`T=$(stw claim $B --wait) && stw flash $B --token $T ...` works.

`stw discover` prints a header, then one line per board. The `NAME` column is there only if a
listed board has a name.

```
SERIAL             CHIP     STATE     LEASE                                                               NAME
3C:84:27:00:00:01  esp32s3  attached  -
3C:84:27:00:00:02  esp32s3  attached  held by claude (mcp 48213) (test fix, public read, expires in 52s)  sensor-board
```

### Board names

A name works wherever a USB serial number does: `stw claim sensor-board`. Your names are in
`~/.config/stellwerk/config.toml`, or in `stellwerk/config.toml` in `$XDG_CONFIG_HOME`. To use
the names of a team, include the `stellwerk.toml` of its project:

```toml
[[include]]
path = "~/path/to/project/stellwerk.toml"

[boards]
my-own-board = "3C:84:27:00:00:05"
```

The project has the same `[boards]` block in its `stellwerk.toml`, next to the paths for
`stw flash`. Its names count only where the file is included, and then in every directory.
What they mean depends on the branch that is checked out there. `stw` reads the files on each
use. An older `stw` refuses to flash with a `stellwerk.toml` that has `[boards]`: update it first.

A name has lowercase letters, digits, `-` and `_`, and starts with a letter. If a board has
several names, all work, and `stw` shows the one from the first included file. A name for two
different boards is an error; use the serial number, or give the board another name in your
`config.toml`. If a name moves to another board, leases and places in line stay with the first.

### Virtual serial port

`stellwerkd` holds the real serial port. For a program that keeps a board's port open all the
time, each attached board has a virtual one:

```
<socket path without .sock>.ports/<USB serial>
$TMPDIR/stellwerk.ports/3C:84:27:00:00:01        # macOS, default socket
$XDG_RUNTIME_DIR/stellwerk.ports/3C:84:27:00:00:01  # Linux, default socket
```

- **Give the program this path.** Virtual ports are not in the system's list of serial ports.
  On macOS, also set baud rate 0: other rates fail with `Not a typewriter` in common serial
  libraries. The rate has no effect.
- **One program per port.** Several would each get only parts of the output. To only watch, use
  `stw monitor`.
- The port stays open during a flash or a reset. If the board is unplugged or detached, or the
  daemon stops, the program sees a disconnect; later the same path works again.

| Board | Program reads | Program writes |
|---|---|---|
| free, or under a public lease | yes | yes |
| under a private lease | no | thrown away |
| during a flash or reset | nothing to read | thrown away |

If the board takes no more input, the program has to wait; nothing is dropped. A message that is
only half sent when a private lease, a flash or a reset begins or ends arrives cut. If the program
has left and a `serial_write` then times out, what the board has not read of the program's input is
lost too.

**A public lease does not keep the program off the board.** Its input can disturb your work. If
nothing else may talk to the board, claim it with `--private`; `stw monitor --private` does that
too.

While a program has the port open, `stw monitor` and `serial_write` cannot send under a public
lease (`port_in_use`), also if the program only listens.

To keep others from flashing or resetting a free board, for example while the program sends a
firmware update, claim it as usual, without `--private`. The program can still write, and nobody
else gets the board until you release it.

#### Guard

If somebody else has the board, the program can protect such an operation with a guard, after its
user has agreed. The guard lasts as long as this request to the daemon's socket stays open:

```sh
curl -N --unix-socket $TMPDIR/stellwerk.sock http://stellwerk/boards/$B/guard \
  --json '{"name": "updater", "purpose": "firmware update"}'
{"lease":{"holder":"claude (mcp 48213)","purpose":"test fix","read":"public","expires_in_secs":52}}
```

The first line of the answer has the lease on the board at that moment, or `null`. If it is not the
holder that the user agreed to, close the connection.

- **Refused meanwhile:** flash, reset and input from `stw monitor` or `serial_write` with
  `guarded`, new claims and `stw detach` with `busy`. Both name the program. The holder keeps the
  lease and can read, renew and release.
- **It ends** when the connection closes, also after a crash, after 10 minutes at the latest, and
  when the daemon stops. It cannot be extended. Shutting down only the sending side of the
  connection ends it too.
- **If the lease ends first,** the board stays guarded. People in line keep their places, and the
  next one gets the board after the guard.
- **There is no guard** over a private lease or another guard, or on a free board with people in
  line (`busy`), or while a flash, a reset or a serial write runs (`running`).

## Install

### From a release

Pick your platform: `aarch64-apple-darwin` (macOS, Apple Silicon), `x86_64-apple-darwin`
(macOS, Intel), `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`.

```sh
P=aarch64-apple-darwin
U=https://github.com/PunzFlorian/stellwerk/releases/latest/download
curl -fL -O $U/stellwerk-$P.tar.gz -O $U/SHA256SUMS
shasum -a 256 --check --ignore-missing SHA256SUMS
tar xzf stellwerk-$P.tar.gz
sudo install -d /usr/local/bin
sudo install stellwerk-$P/stw stellwerk-$P/stellwerkd /usr/local/bin
```

- **macOS**: the programs are not signed with an Apple developer certificate. Downloaded and
  unpacked in a terminal, as above, they start normally. Downloaded with a browser and unpacked
  in Finder, macOS blocks them. Check the sums, then run
  `xattr -dr com.apple.quarantine stellwerk-$P` before `install`.
- **Linux**: needs glibc 2.35 or newer (Ubuntu 22.04, Debian 12) and `libudev.so.1`
  (Debian/Ubuntu: `libudev1`), which every distribution with systemd has.

### From source

Needs Rust 1.95 or newer. On Linux, install the udev headers and `pkg-config` first
(Debian/Ubuntu: `libudev-dev pkg-config`).

```sh
git clone https://github.com/PunzFlorian/stellwerk
cd stellwerk
cargo install --locked --path crates/stellwerkd
cargo install --locked --path crates/stw
```

## How it works

A Stellwerk (signal box) sets one route at a time, and its interlocking keeps two
trains off the same track. Here the daemon `stellwerkd` is the signal box. It claims
each board's USB serial port and JTAG interface, so `esptool`, `probe-rs` or a serial
monitor can no longer open it. `stw` is a client: it talks to the daemon over a Unix
socket at `$STELLWERK_SOCKET`, else `stellwerk.sock` in `$TMPDIR` (macOS) or
`$XDG_RUNTIME_DIR` (Linux). Only the OS user running the daemon can open the socket.

To use a board, you take a lease. A lease has a holder, a purpose and a TTL of at
most 10 minutes. `stw renew` extends it and never shortens it. `stw release` ends it.
While a lease is live, every other claim fails with
`busy, held by <holder> (<purpose>, expires in <n>s)`. Others can still read the
serial output with `stw monitor <board>`, unless the lease was taken with `--private`;
then the message also says `private read`. A program on the
[virtual serial port](#virtual-serial-port) can also send to the board during a lease, but not
during a private one.
Leases do not survive a daemon restart.

With `stw claim --wait`, clients get a busy board in the order they asked for it. While
someone waits, a claim without `--wait` gets `busy`, even if the board is free for a moment.
Ctrl-C leaves the line. If the board is unplugged, the line stays; if it is detached or the
daemon stops, the wait ends with an error. If the client is gone when its turn comes, the
daemon releases the board again at once.

While a flash, a reset or a serial write runs, the lease cannot be released, and it stays
live even if its time runs out. It then ends together with the operation, unless you
renewed it. Ctrl-C on `stw flash` ends only the client: a flash that has started runs to
its end. A serial write stops when its client disconnects, or when the lease time left at
its start is used up. The board is free up to about 2 seconds later, when the rest of the
input is discarded.

`stw reset` and `stw flash` also discard input that the firmware has not read yet.

`stw flash` makes sure that the bootloader starts the app it wrote. After an over-the-air
update, `otadata` can select another OTA slot. If the bootloader starts the app's partition
without `otadata` (`factory`, or `ota_0` if there is no factory partition), `stw flash` clears
`otadata` and says so. If not, it refuses the flash. It goes by the partition table you flash,
not by the one on the board. If the flash is interrupted, the board may start another old app,
or none; flash again.

## Commands

| Command | What it does |
|---|---|
| `stw discover` | List boards, their state and their lease |
| `stw claim` | Take a lease and print its token; `--wait` waits in line for a busy board |
| `stw wait` | Wait until an agent that waits over MCP has its board; for its background shell |
| `stw renew` | Extend a lease |
| `stw release` | End a lease |
| `stw flash` | Flash an ESP-IDF build: bootloader, partition table, app; then reset |
| `stw reset` | Reset the board |
| `stw monitor` | Show serial output and send stdin lines, until Ctrl-C |
| `stw detach`, `stw attach` | Let go of a free board for other tools, or take it back |

`stw` with no arguments prints every command with its flags. `<board>` is the USB
serial number from `stw discover`, or a [name](#board-names). Durations are `Ns` or `Nm`. `stw` exits with 3 if
the board is `busy`, also when the time limit of `--wait` is reached, and with 1 on any
other error.
`stellwerkd --attach manual` claims no board on its own; use `stw attach <board>`.

For agents, `stw mcp` is an MCP server over stdio:

```sh
claude mcp add stellwerk -- stw mcp --holder claude
```

Its tools are `list_boards`, `claim_board`, `release_board`, `flash`, `reset`,
`serial_read` and `serial_write`. The server renews its leases itself, and releases one
after 10 minutes without a tool call on that board.

`claim_board` with `wait` puts the agent in line for a busy board without blocking it. The
answer has the place in line and a `stw wait` command to run in the background. The command
ends with exit code 0 when it is the agent's turn, and with 1 if the turn has passed or the
place is gone. The board is then held for the agent for 2 minutes: it calls `claim_board`
again to take it, or `release_board` to give it up. `stw wait` only reports, it takes no
lease. When the MCP session ends, its places in line are gone.

## Troubleshooting

`stellwerkd not reachable at <path> (is it running? set STELLWERK_SOCKET to use another socket)`:
start `stellwerkd`, or point `STELLWERK_SOCKET` at the socket it uses.

`board is held by another process`: another program has the board's serial port or
JTAG interface open. Close it; the daemon claims the board once it is free.

`no live lease for this token`: the lease ran out or was released, or the token is
wrong. Claim again; if someone else has the board by now, the claim says who.

`serial write timed out, part of it may still arrive: the firmware is not reading its console, or too slowly for the time left on the lease`:
the firmware took none of the input for 2 seconds, or not all of it in the lease time
left when the write started. The board stays attached. The daemon discards the rest and
reopens the serial port, up to about 2 seconds in which output of the board can get lost. Up
to 64 bytes are on the board by then: they reach the firmware if it reads again before
the next `stw reset` or `stw flash`.

`lease expires in <n>s, renew first`: a flash needs at least 60 seconds left on the
lease. Run `stw renew`.

`flash, reset and serial input are blocked by <name> (<purpose>), for at most <n> s`, or
`busy, guarded by <name> (<purpose>), for at most <n> s`: a program runs an operation on the
board that must not be interrupted, see [guard](#guard). Your lease stays as it was. Try again
when the operation has ended.

`a program is connected to the board's serial port; to send yourself, release the board and claim it as private`:
see [virtual serial port](#virtual-serial-port). `stw monitor` goes on showing the output.

`nothing written, board restarted: the bootloader would start <x>, not the new app in <y>.`:
flash the partition it names, or let the firmware switch to `<y>`. It says `may start` if
`<y>` is an update that the firmware has not confirmed yet.

`warning: otadata is not in the ESP-IDF format; left as it is, <x> should start`: the flash
worked. The bootloader ignores such content; if the board starts something else, erase
that partition.

`an operation (flash, reset or serial write) is still running on this board, release it when that ends`:
the lease stays as it was. Run `stw release` again once the operation has ended.

`no board named "<name>" in <files>`: the message lists the names that `stw` knows, and the
included files that do not exist. `stw discover` shows the serial number, which always works.

`<name> is now <new>, but you have <old> by that name; release_board <old> first` (MCP): the
name was moved to another board while the agent had a lease or a place in line on the first.
Without either, it says `<name> is now <new>, it was <old>; call again if you mean <new>` once.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
