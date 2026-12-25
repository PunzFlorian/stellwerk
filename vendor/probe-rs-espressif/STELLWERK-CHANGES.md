# Stellwerk changes to probe-rs-espressif

This is probe-rs-espressif 0.32.0 from crates.io (probe-rs git 48f5e4d5), licensed
MIT OR Apache-2.0 (see LICENSE-MIT, LICENSE-APACHE). Stellwerk modified it as follows.
The commit "Vendor probe-rs-espressif 0.32.0 unmodified" holds the original; the
commits after it hold these changes.

- `src/espusbjtag/protocol.rs`: split `ProtocolHandler::new_from_selector` into a
  device lookup and claim, `find_jtag_interface` (the interface scan, moved out
  unchanged) and `new_from_claimed` (the setup after the claim, unchanged). Added
  `ProtocolHandler::new_from_interface`, which takes an already claimed
  `nusb::Interface` and runs the same setup on it. It does not clear endpoint halts:
  on macOS `clear_halt` timed out (0xe00002d6) on every second reuse.
  `new_from_claimed` returns a failed USB write as an error; it used to panic.
- `src/espusbjtag/mod.rs`: added `EspUsbJtag::from_interface`.
- `src/image_format.rs`: added `IdfLoader::check`, which builds the image without a board,
  so a bad file is found before the CPU is reset and halted, and returns the image's
  partition table.

Why: a probe-rs `Session` owns its probe and releases the USB interface when dropped,
so a daemon that wants to keep the interface claimed between sessions has to build each
probe on a clone of an interface it holds.
