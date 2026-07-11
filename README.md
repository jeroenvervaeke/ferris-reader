# ferris-reader

Open-source Rust firmware for the ESP32-C3-based Xteink **X4** and **X3**
e-readers, built on [Embassy](https://embassy.dev/), with a first-class
emulator so the entire UI can be exercised in tests without hardware.
Heavily inspired by [CrossPoint Reader](https://github.com/jeroenvervaeke/crosspoint-reader)
(and built on the hardware knowledge in it and the freeink-sdk), but an
independent implementation, not a port.

## The one architectural rule

**`ferris-core` never touches hardware or time.** The application (activities,
rendering, book engine) is a deterministic state machine behind the
`ferris-hal` traits: input events go in, framebuffer refreshes come out.

Two shells drive that same core:

| Shell | Where | Time & IO |
|---|---|---|
| `firmware/` | ESP32-C3 device | Embassy tasks, esp-hal drivers |
| `crates/ferris-emulator` | your desktop / CI | emulated panel + injected events |

Because the emulator runs the *real* application, a UI-flow test is just:

```rust
let mut emu = Emulator::new(DeviceProfile::x3());
emu.finish_boot();
for _ in 0..3 {
    emu.tilt(TiltDirection::Forward)?; // X3-only input — rejected on an X4 profile
}
emu.press(Button::Confirm);            // Library -> ... -> About, then enter it
assert_eq!(emu.activity(), "about");
assert_eq!(emu.last_refresh(), Some(RefreshMode::Full));
```

No display, no clock, no flakiness — and every step can dump a PNG of the
screen exactly as a reader would see it.

## Crate map

```
crates/
  ferris-hal        no_std   the core<->platform contract: device models +
                             derived capabilities/geometry, buttons, tilt,
                             refresh modes, PackedFrame, the EinkPanel and
                             Storage traits
  ferris-core       no_std   framebuffer (1bpp, orientation-aware), activities
                             (home, library browser, recent books, settings),
                             App state machine (no executors, channels, or time)
  ferris-emulator   std      X3/X4 device profiles, recording panel, host-FS +
                             in-memory Storage, UI-flow test harness, PNG
                             snapshots, interactive web front-end
firmware/           no_std   ESP32-C3 shell: esp-hal + esp-rtos (Embassy executor),
                             UC8253 driver, input task, event loop; separate cargo
                             workspace (riscv32imc target) — see firmware/README.md
```

## Quickstart

```bash
# run all UI-flow tests headless (writes screen PNGs to target/tmp/ui-snapshots/)
cargo test --workspace

# drive the emulated device interactively in your browser
cargo run -p ferris-emulator -- --device x3   # or x4
# then open http://127.0.0.1:3456/  (arrows/Enter/Backspace; T/G = tilt on X3)
# mount a host directory as the SD card (books + persisted state live in it):
cargo run -p ferris-emulator -- --device x3 --sd ./my-library

# build the ESP32-C3 firmware (needs: rustup target add riscv32imc-unknown-none-elf)
cd firmware && cargo build --release
# flash with espflash: cargo run --release
```

## Devices

Both targets are ESP32-C3 (single-core RISC-V, ~380KB usable RAM, no PSRAM)
with the same board pinout and a single 1bpp framebuffer. Differences are
modeled in `DeviceProfile` (facts from the freeink-sdk `BoardConfig.h`):

| | X4 | X3 |
|---|---|---|
| Panel | SSD1677, 800x480 (48,000B frame) | UC8253, 792x528 (52,272B frame) |
| IMU (tilt page turn) | – | ✓ QMI8658 |
| Fuel gauge | – (ADC estimate) | ✓ BQ27220 |
| External RTC | – | ✓ DS3231 |
| Panel quirks | baseline | dual-plane DTM bookkeeping, ~770ms full syncs |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design, the
feature roadmap, and the emulator fidelity roadmap.

## Status

Working vertical slice: boot → home menu → library/recent → **read a TXT
book** (streamed page-by-page, position saved per book), plus settings and
about, navigable on both X3 and X4 profiles. The firmware carries a real
UC8253 e-ink driver, ADC-ladder button input, and SD-card storage ported
from the freeink-sdk production sources ([firmware/README.md](firmware/README.md)
has the file map and expected serial output). The EPUB engine, grayscale,
and IMU tilt input are next — see the roadmap.

## License

MIT, same as CrossPoint Reader.
