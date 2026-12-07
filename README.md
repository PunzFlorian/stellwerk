# Stellwerk

Exclusive, leased access to connected ESP32 boards for agents and tools.

A Stellwerk (signal box) sets one route at a time, and its interlocking keeps two
trains off the same track. This project does the same for dev boards: a daemon claims
each connected board's USB serial and JTAG, so nothing can reach it directly. Agents
and tools ask the daemon for a time-limited lease and flash, reset and talk to the
board through it. Without a lease, the answer is "busy, held by X", not a silently
overwritten flash.

Status: early design, nothing usable yet.

## Planned layout

```
crates/
  stellwerk-core/    leases and board registry, pure logic, no IO
  stellwerk-hw/      discovery, exclusive claim, flash/reset (probe-rs), serial
  stellwerk-proto/   request/response types shared by daemon and clients
  stellwerkd/        daemon: holds the claims and leases, serves the API
  stw/               CLI client, and `stw mcp` (MCP server over stdio)
```

## Planned usage

```sh
stw ls                                  # boards and who holds them
stw claim drive-control --ttl 10m       # take a lease
stw flash drive-control firmware.elf
stw monitor drive-control
stw release drive-control
```

## Scope (v1)

- ESP32 with built-in USB-Serial-JTAG, on macOS and Linux
- Leases with TTL, renewal and holder info; dropped when the daemon restarts
- Local only: HTTP+JSON over a Unix socket, plus MCP for agents
