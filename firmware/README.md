# ferris-firmware (ESP32-C3)

The Embassy shell around `ferris-core` for the Xteink X4/X3. Separate cargo
workspace because it targets `riscv32imc-unknown-none-elf`.

```bash
rustup target add riscv32imc-unknown-none-elf
cargo build --release

# flash + monitor (requires: cargo install espflash)
cargo run --release
```

Status: compiles and links; panel and buttons are stubs. Next steps, in order:

1. GPIO input task (pin map from freeink-sdk / CrossPoint C++) feeding the
   `EVENTS` channel, with debounce + long-press detection.
2. SPI e-ink driver implementing `ferris_hal::EinkPanel`, including the X3
   panel-mode quirks (`HalDisplay` in the C++ firmware is the reference).
3. Device fingerprint probe (I2C: BQ27220 / RTC / IMU) to detect X3 vs X4 at
   boot, cached in NVS — mirrors `HalGPIO.cpp`.
4. Serial logging (esp-println) + esp-backtrace panic handler.
