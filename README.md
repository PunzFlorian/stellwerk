# Stellwerk

Exclusive, leased access to connected ESP32 boards for agents and tools.

A Stellwerk (signal box) sets one route at a time, and its interlocking keeps two
trains off the same track. This project does the same for dev boards: a daemon claims
each connected board's USB serial and JTAG, so nothing can reach it directly. Agents
and tools ask the daemon for a time-limited lease and flash, reset and talk to the
board through it. Without a lease, the answer is "busy, held by X", not a silently
overwritten flash.

Status: early. The daemon and the `stw` CLI work; `stw mcp` is not built yet.

## Layout

```
crates/
  stellwerk-core/    leases and board registry, pure logic, no IO
  stellwerk-hw/      discovery, exclusive claim, flash/reset (probe-rs), serial
  stellwerk-proto/   request/response types shared by daemon and clients
  stellwerkd/        daemon: holds the claims and leases, serves the API
  stw/               CLI client; later `stw mcp` (MCP server over stdio)
```

## Usage

Start `stellwerkd`, then use `stw`.

```sh
stw discover                     # boards and who holds them
B=3C:84:27:00:00:01              # a board's USB serial, from discover
T=$(stw claim $B --ttl 10m --purpose "test fix")   # prints the lease token
stw flash $B --token $T firmware.elf \
  --bootloader bootloader.bin --partitions partitions.csv --app-partition ota_0
stw monitor $B --token $T        # serial output; stdin lines go to the board
stw release $B --token $T
```

`stw` with no arguments lists every command. Both find the socket in
`$STELLWERK_SOCKET`, else `stellwerk.sock` in `$TMPDIR` (macOS) or
`$XDG_RUNTIME_DIR`.

## Scope (v1)

- ESP32 with built-in USB-Serial-JTAG, on macOS and Linux
- Leases with TTL, renewal and holder info; dropped when the daemon restarts
- Local only: HTTP+JSON over a Unix socket, plus MCP for agents
