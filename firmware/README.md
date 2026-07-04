# ferris-firmware (ESP32-C3)

The Embassy shell around `ferris-core` for the Xteink X4/X3. Separate cargo
workspace because it targets `riscv32imc-unknown-none-elf`.

```bash
rustup target add riscv32imc-unknown-none-elf
cargo build --release

# flash + monitor (requires: cargo install espflash)
cargo run --release
```

This build is hardcoded for the **Xteink X3**.

Working on real hardware:

- **Serial logging** over USB-Serial-JTAG (esp-println) + panic backtraces
  (esp-backtrace). `cargo run --release` gives you the live monitor.
- **X3 I2C bus** (SDA=20, SCL=0 @400kHz, pins from CrossPoint `HalGPIO.h`)
  with the peripheral fingerprint probe ported from `HalGPIO.cpp`: BQ27220
  fuel gauge (SoC/voltage signature), DS3231 RTC (BCD seconds), QMI8658 IMU
  (WHO_AM_I) — logged at boot, plus a battery %/mV/mA readout.
- **E-ink SPI bus** on the CrossPoint pin map (SCLK=8, MOSI=10, MISO=7,
  CS=21, DC=4, RST=5, BUSY=6), 4-wire command/data transport, hardware
  reset pulse with BUSY-pin observation logged at boot.
- The full render pipeline: the app paints real frames; the panel logs each
  frame's refresh mode and ink coverage over serial.

Blocked on the freeink-sdk sources (`EInkDisplay`, `InputManager`):

1. Panel controller init sequence + waveform/refresh selection + frame
   transmit (incl. the X3 panel mode that `HalDisplay.cpp` selects) —
   `X3Panel::push_frame` logs instead of transmitting until then.
2. Button pin map for the input task (debounce + long-press) feeding
   `EVENTS`.

First things to check on a device over the serial monitor: the `[HW] X3
probe` line should read `pass1=3 ... pass2=3`, `[BAT]` should show a sane
percentage, and `[PANEL] reset pulsed, BUSY=...` records the controller's
busy polarity.
