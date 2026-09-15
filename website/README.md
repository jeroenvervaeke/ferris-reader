# Ferris Reader website

The site lives under `website/` and is served by a minimal Axum binary. Its
browser installer and its live emulator are Rust compiled to WebAssembly; the
only hand-written JavaScript is the page glue (`public/app.js`,
`public/emulator.js`, `public/flasher.js`).

## Live emulator

`emulator/` wraps the headless `ferris-emulator` harness (the same
`ferris_core::App` the firmware runs) in a `wasm-bindgen` facade. Nothing runs
server-side: pressing "Launch live emulator" fetches the wasm module and the
books under `public/library/`, seeds them onto an in-memory SD card, and boots
an emulated X3 in the visitor's browser. `public/emulator.js` is the shell —
it owns the boot splash, the dwell heartbeat, the wall clock, inactivity
sleep, and pumps background decoding in time-budgeted batches of bounded
slices (yielding through a `MessageChannel`, which the browser's nested-timer
clamp does not throttle), the roles `crates/ferris-emulator/src/main.rs` plays
with host threads.

"Try your own EPUB" writes a visitor's file onto the same in-memory card and
opens it; the bytes never leave the browser tab.

The books come from the shared test-book corpus `testdata/books` (one copy
for the tests and the site), served under `/library` from `LIBRARY_DIR`
(default `../testdata/books`, i.e. `cargo run` from `website/`; the image sets
`/app/library`). Its README records provenance and licence; the page tests
refuse a library list naming a file that is not in the corpus. The crate's own tests boot the bundled library
and open every book to content, so a book the reader cannot decode fails CI
rather than the demo. Because the crate path-depends on `crates/`, the Docker
image builds from the repository root (`docker build -f website/Dockerfile .`,
scoped by the root `.dockerignore`).

## Firmware

Deployments read the firmware from an S3-compatible release object store, not
from the image: publishing firmware never rebuilds the website. The release
workflow writes an immutable folder per release and then promotes it by
overwriting one small pointer object:

```text
<bucket>/firmware/v0.1.2/ferris-reader-x3.bin
<bucket>/firmware/v0.1.2/ferris-reader-x4.bin
<bucket>/firmware/v0.1.2/release.json
<bucket>/firmware/v0.1.2/RELEASE_NOTES.md, LICENSE, THIRD_PARTY_LICENSES.html
<bucket>/firmware/latest/release.json      <- the promoted release
```

The server follows `latest/release.json`, derives the image key from the
version it names, and caches both objects in memory. It checks the manifest
schema, the firmware identity, and the image size and SHA-256 before caching
or serving anything, and keeps serving the last good release while the object
store is unreachable. Prereleases are uploaded but never promoted.

That checksum is a consistency check, not provenance: the image is verified
against a manifest that lives in the same bucket, so write access to the bucket
is enough to replace both. Treat the bucket's write credentials as able to
change the firmware the installer offers, and keep them to the release workflow.
The GitHub release assets remain independently attested.

Configure it with the variables below; `.env.example` in the repository
root is a fill-in template for both this container and the repository
secrets the release workflow reads:

| Variable | Default | Meaning |
| --- | --- | --- |
| `S3_ENDPOINT` | unset | Bare origin of the object store, for example `https://s3.example.com`. Unset serves `public/firmware` from disk instead. |
| `S3_BUCKET` | — | Bucket holding the release folders. |
| `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY` | — | Read-only credentials; every request is SigV4-signed. |
| `S3_REGION` | `us-east-1` | Signing region. |
| `S3_PREFIX` | `firmware` | Key prefix of the release folders. The release workflow reads the same name as a secret; change both together. |
| `LIBRARY_DIR` | `../testdata/books` | Directory served under `/library` for the live emulator's books. Must exist at startup. |
| `FIRMWARE_TTL_SECONDS` | `300` | How long a promoted release is cached, so also how long a new release takes to appear. |

Addressing is path-style (`<endpoint>/<bucket>/<key>`), which is what RustFS
and MinIO serve by default. Setting any of the other variables without
`S3_ENDPOINT` is a startup error rather than a silent fallback, and so is
running with neither an object store nor a staged local bundle — otherwise the
firmware routes would answer 404 for ever while the site itself kept returning
200, which no liveness probe would catch.

**The bucket has to be seeded before the site is pointed at it.** The upload
step only runs when a push to `master` changes the version, so merging the
change that introduced it does not backfill the release already published.
Until a release is cut and promoted there is no `latest/release.json`, and
every visitor gets a 502 — after plugging in a reader and granting serial
access, since the installer resolves the device chooser first. Either cut a
release, or promote an existing one by hand. Certificate
roots are compiled in, so an `https://` endpoint needs a publicly trusted
certificate; a private CA needs a plain `http://` endpoint on a trusted
network or a proxy in front.

## Local firmware bundle

With no object store configured the site serves `public/firmware` from disk.
Stage the exact firmware bundle from the repository root. The staging script
derives the manifest size, checksums, and ESP app identity from the binary
instead of trusting an old local manifest:

```bash
just bin
python3 website/scripts/web_release.py stage \
  target/ferris-reader-x3.bin website/public/firmware \
  --version "local-$(git rev-parse --short HEAD)" \
  --commit "$(git rev-parse HEAD)"
python3 website/scripts/web_release.py check website/public/firmware
```

Both files are intentionally ignored by Git, and kept out of the image build
context, so a local bundle can never be baked into a published image. Re-run
staging after every firmware build.

Run locally:

```bash
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.127 --locked
cargo build --release -p ferris-reader-web-flasher -p ferris-reader-web-emulator \
  --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir public/wasm \
  target/wasm32-unknown-unknown/release/ferris_reader_web_flasher.wasm
wasm-bindgen --target web --out-dir public/wasm \
  target/wasm32-unknown-unknown/release/ferris_reader_web_emulator.wasm
cargo run
```

Open <http://127.0.0.1:8080/>. Override the listener or static directory with
`BIND` and `PUBLIC_DIR`.

Run with Docker from the repository root:

```bash
docker build -t ferris-reader-website -f website/Dockerfile .
docker run --rm -p 8080:8080 \
  -e S3_ENDPOINT=https://s3.example.com \
  -e S3_BUCKET=ferris-reader \
  -e S3_ACCESS_KEY_ID=... \
  -e S3_SECRET_ACCESS_KEY=... \
  ferris-reader-website
```

Its container smoke test is `website/scripts/test_container.sh`; it proves the
staged local bundle is served, that a configured but unreachable object store
reports a bad gateway instead of falling back or 404ing, and that a
half-configured store refuses to start. What the publisher refuses to stage is
covered by `website/scripts/test_web_release.py`, and what the server refuses
to serve by the `firmware` module's tests.

Published firmware builds are pinned and GitHub-provenanced, not hermetic. The
release workflow validates the ESP app identity and the embedded release commit
before it uploads, and attests the same bytes it publishes. Remaining external
trust roots are GitHub's hosted Ubuntu 24.04 image and its AWS CLI, Actions and
`gh`, the release object store, crates.io, and the pinned action and tool
registries.

## Browser installer

The installer supports unlocked, unencrypted Xteink X3 and X4 readers using
USB VID `303a`, PID `1001`, a 16 MB flash, and two non-overlapping OTA app
partitions. It requires HTTPS or localhost and a desktop browser with Web
Serial. Device access is requested only after the user presses Connect.

The installer only ever fetches same-origin `firmware/release.json` and
`firmware/ferris-reader-x3.bin`; where those bytes come from is the server's
problem, and the page's `connect-src 'self'` policy keeps it that way. The
browser checks the manifest's SHA-256, the ESP32-C3 image header, the device
security state, and the live partition table. It writes only the inactive app
slot, verifies its MD5 on the reader, then updates one redundant OTA metadata
sector. A failed verification never selects the new image.

The rollback bootloader automatically restores the previous app if a new app
does not boot. For cable recovery, build the desired release and use the same
gated provisioning path from the repository root:

```bash
(cd firmware && cargo build --release)
./scripts/provision-reader.sh /dev/ttyACM1
```

USB-locked or encrypted readers are intentionally unsupported because the
browser cannot guarantee this recovery path. The benchmark section stays
hidden until #242 publishes measured results; preview it with
`?view=benchmarks`.
