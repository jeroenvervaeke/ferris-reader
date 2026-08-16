# Ferris Reader website

The site is self-contained under `website/` and served by a minimal Axum binary.
Its browser installer is Rust compiled to WebAssembly; only the generated
`wasm-bindgen` loader is JavaScript.

First stage the exact firmware bundle from the repository root. The staging
script derives the manifest size, checksums, and ESP app identity from the
binary instead of trusting an old local manifest:

```bash
just bin
python3 website/scripts/web_release.py stage \
  target/ferris-reader-x3.bin website/public/firmware \
  --version "local-$(git rev-parse --short HEAD)" \
  --commit "$(git rev-parse HEAD)"
python3 website/scripts/web_release.py check website/public/firmware
```

Both files are intentionally ignored by Git. Re-run staging after every
firmware build.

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

Run with Docker from the repository root:

```bash
docker build -t ferris-reader-website website
docker run --rm -p 8080:8080 ferris-reader-website
```

The Docker build runs the same bundle validator and refuses missing, stale, or
mismatched firmware. Its container smoke test is
`website/scripts/test_container.sh`; it also proves both invalid-bundle builds
fail before starting the tested image.

Published firmware builds are pinned and GitHub-provenanced, not hermetic. The
website workflow requires the approved asset checksum, release/tag commit, and
SLSA provenance from the exact firmware publisher workflow. Remaining external
trust roots are GitHub's hosted Ubuntu 24.04 image, Actions and `gh` attestation
services, crates.io, and the pinned action and tool registries.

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

The rollback bootloader automatically restores the previous app if a new app
does not boot. For cable recovery, build the desired release and use the same
gated provisioning path from the repository root:

```bash
(cd firmware && cargo build --release)
./scripts/provision-reader.sh /dev/ttyACM1
```

USB-locked or encrypted readers are intentionally unsupported because the
browser cannot guarantee this recovery path. Benchmark bars remain visibly
marked as placeholders.
