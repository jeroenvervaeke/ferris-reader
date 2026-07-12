# ferris-reader

ESP32-C3 e-reader for the Xteink X3/X4, inspired by CrossPoint and the default
(freeink-sdk) firmware. Two cargo workspaces:

- **root** (`crates/`): `ferris-hal` (hardware traits), `ferris-core` (the
  `#![no_std]` deterministic app state machine — no clocks, threads, or
  hardware), `ferris-emulator` (host harness), `ferris-debug` (host CLI for the
  on-device serial channel).
- **`firmware/`**: a *separate* workspace targeting
  `riscv32imc-unknown-none-elf` — the Embassy shell that drives the same
  `ferris_core::App` the emulator does.

## Testing — always both

Any change to `ferris-core` behaviour must be verified on the **emulator** *and*
on **real hardware**. Neither substitutes for the other: the emulator proves the
logic deterministically; the device proves it survives the real panel, buttons,
and timing.

**Emulator (host workspace):**

```bash
cargo fmt --all
cargo clippy --all-targets
cargo test --all-targets        # ferris-core lib + emulator UI-flow tests
```

The emulator drives the exact same `App` the firmware runs; UI-flow tests live
in `crates/ferris-emulator/tests/`. Interactive front-end:
`cargo run -p ferris-emulator -- --device x3 --sd <dir>`.

**Real hardware (this build targets the Xteink X3):**

```bash
cd firmware
cargo build --release
espflash flash --port /dev/ttyACM1 target/riscv32imc-unknown-none-elf/release/ferris-firmware
```

Then drive it **as an AI, without physically touching the device**, over the
serial debug channel — inject button presses, dump the screen as structured
data, capture framebuffer screenshots, toggle a render trace. Full command list
and the `ferris-debug` host CLI usage are in **`firmware/README.md` → "Serial
debug channel"**. In short:

```bash
cargo run -p ferris-debug -- --port /dev/ttyACM1 scene             # dump the screen as data
cargo run -p ferris-debug -- --port /dev/ttyACM1 tree              # dump the widget tree (pre-layout)
cargo run -p ferris-debug -- --port /dev/ttyACM1 --out s.png shot  # capture a PNG
cargo run -p ferris-debug -- --port /dev/ttyACM1 press confirm     # inject a tap
cargo run -p ferris-debug -- --port /dev/ttyACM1 long back         # inject a long-press
```

The X3's USB-Serial-JTAG usually enumerates as `/dev/ttyACM1` (verify with
`lsusb` for `303a:1001`); commands are `press|long <btn>`, `tilt fwd|back`,
`scene`, `tree`, `shot`, `trace on|off`. `scene` shows the lowered,
positioned draw primitives; `tree` shows the widget tree before layout
(structure, spacing, per-node measured height).

## Firmware clippy

Run `cargo clippy` (not `--all-targets`) inside `firmware/`: it is `#![no_std]`
`no_main`, so `--all-targets` fails trying to build a `test` harness.
