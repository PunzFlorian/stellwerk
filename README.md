# Stellwerk

Exclusive, leased access to connected ESP32 boards for agents and tools.

A Stellwerk (signal box) sets one route at a time, and its interlocking keeps two
trains off the same track. This project does the same for dev boards: a daemon claims
each connected board's USB serial and JTAG, so nothing can reach it directly. Agents
and tools ask the daemon for a time-limited lease and flash, reset and talk to the
board through it. Without a lease, the answer is "busy, held by X", not a silently
overwritten flash.

Status: early. The daemon, the `stw` CLI and `stw mcp` work.

## Layout

```
crates/
  stellwerk-core/    leases and board registry, pure logic, no IO
  stellwerk-hw/      discovery, exclusive claim, flash/reset (probe-rs), serial
  stellwerk-proto/   request/response types shared by daemon and clients
  stellwerkd/        daemon: holds the claims and leases, serves the API
  stw/               CLI client, and `stw mcp` (MCP server over stdio)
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

### Agents (MCP)

`stw mcp` serves MCP over stdio. Register it with Claude Code:

```sh
claude mcp add stellwerk -- stw mcp --holder claude
```

Tools: `list_boards`, `claim_board`, `release_board`, `flash`, `reset`,
`serial_read`, `serial_write`. The server keeps lease tokens to itself and renews each
lease while the agent uses its board. It releases a lease on `release_board`, after
10 minutes without a tool call on that board, and when the client closes stdin. Others
see the holder as `claude (mcp <pid>)`.

`stw` with no arguments lists every command. Both find the socket in
`$STELLWERK_SOCKET`, else `stellwerk.sock` in `$TMPDIR` (macOS) or
`$XDG_RUNTIME_DIR`.

## Scope (v1)

- ESP32 with built-in USB-Serial-JTAG, on macOS and Linux
- Leases with TTL, renewal and holder info; dropped when the daemon restarts
- Local only: HTTP+JSON over a Unix socket, plus MCP for agents

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
