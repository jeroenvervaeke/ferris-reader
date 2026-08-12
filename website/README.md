# Ferris Reader website

The site is self-contained under `website/` and served by a minimal Axum binary.
Its browser installer is Rust compiled to WebAssembly; only the generated
`wasm-bindgen` loader is JavaScript.

Run locally:

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.127 --locked
cargo build --release -p ferris-reader-web-flasher --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir public/wasm \
  target/wasm32-unknown-unknown/release/ferris_reader_web_flasher.wasm
cargo run
```

Open <http://127.0.0.1:8080/>. Override the listener or static directory with
`BIND` and `PUBLIC_DIR`.

Run with Docker from this directory:

```bash
docker build -t ferris-reader-website .
docker run --rm -p 8080:8080 ferris-reader-website
```

## Browser installer

The installer supports unlocked, unencrypted Xteink X3 and X4 readers using
USB VID `303a`, PID `1001`, a 16 MB flash, and two non-overlapping OTA app
partitions. It requires HTTPS or localhost and a desktop browser with Web
Serial. Device access is requested only after the user presses Connect.

Deployments place a released `ferris-reader-x3.bin` and a same-origin
`firmware/release.json` beside the site. The browser checks the manifest's
SHA-256, the ESP32-C3 image header, the device security state, and the live
partition table. It writes only the inactive app slot, verifies its MD5 on the
reader, then updates one redundant OTA metadata sector. A failed verification
never selects the new image.

The first browser install preserves the original app in slot A. If the new app
does not boot, install `espflash`, connect the reader, then restore slot A by
erasing only the OTA selection metadata from the repository root:

```bash
cd firmware
espflash erase-parts --chip esp32c3 --before usb-reset \
  --partition-table partitions.csv otadata
```

USB-locked or encrypted readers are intentionally unsupported because the
browser cannot guarantee this recovery path. Benchmark bars remain visibly
marked as placeholders.
