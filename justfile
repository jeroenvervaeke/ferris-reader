# Build the app-only image used by the browser installer and cable recovery.
bin:
    cd firmware && cargo build --locked --release
    mkdir -p target
    espflash save-image --chip esp32c3 --flash-size 16mb --partition-table firmware/partitions.csv --target-app-partition app0 firmware/target/riscv32imc-unknown-none-elf/release/ferris-firmware target/ferris-reader-x3.bin
