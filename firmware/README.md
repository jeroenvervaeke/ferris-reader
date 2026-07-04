# ferris-firmware (ESP32-C3)

The Embassy shell around `ferris-core` for the Xteink X4/X3. Separate cargo
workspace because it targets `riscv32imc-unknown-none-elf`.

File map:

| File | Owns |
|---|---|
| `main.rs` | bring-up + wiring: RTOS/heap, buses, pins, task spawns, app loop policy |
| `runner.rs` | the event channel + receive/update/present loop |
| `panel.rs` | UC8253 driver (init, LUT/CDI selection, DTM planes, busy waits) |
| `luts.rs` | OEM waveform tables — reference data, do not hand-review the bytes |
| `input.rs` | ADC-ladder buttons: band tables, debounce, press edges |
| `probe.rs` | X3 I2C fingerprint (BQ27220/DS3231/QMI8658) + battery readout |
| `hw.rs` | pin/register constants (pins are documentation; I2C constants are consumed) |

```bash
rustup target add riscv32imc-unknown-none-elf
cargo build --release

# flash + monitor (requires: cargo install espflash)
cargo run --release
```

This build is hardcoded for the **Xteink X3** (UC8253 792x528).

What it does on real hardware:

- **Serial logging** over USB-Serial-JTAG (esp-println) + panic backtraces
  (esp-backtrace). `cargo run --release` gives you the live monitor.
- **E-ink display** via the UC8253 driver ported from the freeink-sdk
  production driver (`Uc8253X3Driver.cpp` + `EpdBus.cpp`): verbatim OEM init
  and waveform LUTs (byte-diffed against the SDK source), FULL/HALF/FAST
  banks with the X3's DTM1/DTM2 plane bookkeeping, two initial full syncs
  with the conditioning pass, two-phase BUSY waits. Grayscale banks are not
  ported yet.
- **Buttons** via the Xteink ADC ladder (freeink-sdk `InputManager`):
  Back/Confirm/Left/Right on GPIO1, Up/Down on GPIO2 (11dB, band tables from
  the SDK), power on GPIO3 active-low; 5ms debounce at a 15ms poll. The
  input task keeps polling *during* refreshes because the panel driver
  awaits Embassy timers instead of blocking.
- **X3 I2C probe + battery** (SDA=20/SCL=0 @400kHz, semantics from CrossPoint
  `HalGPIO.cpp`): BQ27220 / DS3231 / QMI8658 signatures logged at boot,
  battery %/mV/mA readout.

Expected serial output on a healthy X3: `[HW] X3 probe: pass1=3(...)
pass2=3(...)`, a sane `[BAT]` line, `[PANEL] UC8253 initialized (792x528)`,
then `[PANEL] wait complete: X3_DRF (...)` lines as the boot splash and home
menu draw. Buttons navigate the menu; Up from the top wraps to About.

Not ported yet: IMU tilt input, long-press semantics, grayscale, deep sleep
wiring, SD card. Timing note: this firmware has compiled cleanly against the
real SDK sources but has not yet been verified on physical hardware — treat
the first flash as bring-up, with the serial monitor attached.
