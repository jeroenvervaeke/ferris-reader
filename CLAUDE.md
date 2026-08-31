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

**Real hardware (the build detects Xteink X3/X4 at boot):**

```bash
(cd firmware && cargo build --release)
./scripts/provision-reader.sh /dev/ttyACM1
```

The provisioning script performs read-only identity, security, flash-size, and
partition-table checks before writing the reviewed rollback bootloader.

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
`gray`, `scene`, `tree`, `shot`, `trace on|off`, and the file-management
verbs `put`/`get`/`ls`/`rm`/`mkdir`/`stat` (see `firmware/README.md`).
`scene` shows the lowered, positioned draw primitives; `tree` shows the
widget tree before layout (structure, spacing, per-node measured height);
`gray` opens the grayscale test card (`press back` leaves it) — note `shot`
dumps the 1bpp *base* frame, where gray content reads black; the 4 tones
exist only on the glass (emulator `gray_frame()`/PNGs compose them for
assertions).

### Real book fixtures

The device's own library is the best decode/profiling corpus (real spine
shapes, image counts, and the multi-MB sizes that expose SD costs). Pull it
into the **gitignored** `ereader-books/` — books are user data, never
committed — over the same serial channel:

```bash
P=/dev/ttyACM1
cargo run -p ferris-debug -- --port $P ls /                 # author folders live at the SD root
cargo run -p ferris-debug -- --port $P ls "/Author, Name"   # paths may contain spaces
cargo run -p ferris-debug -- --port $P --out ereader-books/book.epub get "/Author, Name/Title.epub"
```

`ls`/`get` respect the sticky-handle contract and stream in bounded chunks;
`get` is byte-exact (length-checked host-side). A whole-library copy takes a
while — the channel runs ~50 KB/s, and a big textbook is minutes — but it is
hands-off. To re-profile a **cold** decode, either leave Settings → "Disable
cache" On (every open re-decodes; see below) or `rm` that book's
`/ferris/cache/<hash>` files first.

### TTFR benchmark and fixed-memory profiler

The reproducible hardware benchmark uses
`testdata/books/pg30155-images.epub` at `/pg30155-images.epub` with this
mid-book encoded position (page 180/397, section 21, local offset 3,081). This
is command syntax, not an unstamped `/ferris/progress.txt` line:

```text
9223372127049092105.0 /pg30155-images.epub
```

The default **direct** benchmark sends `benchmark disabled|enabled
<block.within> <book-path>` over serial. Firmware opens from any screen with
the explicit position, fixed large-font/grayscale/portrait settings, and a
session-only forced cache mode. It never changes or persists the user's
settings or progress. The host verifies the fixture and image boundary and
rejects any Half or Full base refresh. Run at least five samples per mode:

```bash
scripts/benchmark-ttfr.sh --cache disabled
scripts/benchmark-ttfr.sh --cache enabled
```

Also record the **production** Library-Confirm path. First leave the standard
fixture selected in Library at the exact position above, with a bookmark
stamped by the running cache format. An old line without a format stamp is not
valid setup: open the selected book once and leave it with Back so firmware
rewrites it (the current format appears as `@14`). Set the live font/image/
text-antialias/rotation options and Settings -> Disable cache for the series,
then run:

```bash
scripts/benchmark-ttfr.sh --path production --cache disabled
scripts/benchmark-ttfr.sh --path production --cache enabled
```

Production mode uses the existing `ttfr` command: real Confirm behavior,
normal UI refresh policy, live settings, and live cache mode. Cold opens use a
Full refresh for their first readable page; ready warm opens use a counting
Fast refresh and remain subject to periodic Full escalation. The host requires
the opened path/position and fast-fragment bookmark policy to match the fixture,
the reported cache mode to match `--cache`, settings to stay stable, and every
run to return to Library through logical Back before the next sample.

Disabled mode rebuilds on every measured open. Before either enabled-mode
series, warm the book outside timing and wait until serial `status` reports
`build=no`; the host requires `cache_ready_at_start=true` in every enabled run.
Both measurement paths write `ferris-reader.ttfr.v1` records under
`benchmarks/ttfr/results/`, and must contain readable and complete milestones,
phase totals, entire-run SD totals, cache state, and every base refresh. The
record's source fields come from the flashed firmware, including a fingerprint
of the exact firmware inputs; they do not describe the host checkout. The
schema and formatted comparison tooling are in `benchmarks/ttfr/schema-v1.json`
and `scripts/compare-ttfr.py`. Compare only records with the same measurement
path and cache mode; historical v1 Fast-only records remain valid direct-path
records.

For bottleneck work, flash the diagnostic-only build and use the separate
profile workflow:

```bash
(cd firmware && cargo build --release --features bench-profile)
./scripts/provision-reader.sh /dev/ttyACM1
scripts/profile-ttfr.sh --cache disabled
scripts/profile-ttfr.sh --cache enabled
```

`bench-profile` adds selected RAII spans around open/resume/pagination/decode/
image/render work and explicit generation-tagged SD wall timers. It aggregates
calls, inclusive time, self time, minimum, and maximum as spans close: the X3
build uses a 596-byte fixed table and a 0-byte event buffer. It deliberately
does not use `tracing-core`, whose dispatcher requires pointer-sized atomics
the ESP32-C3 target lacks. The feature is absent from production builds, and
profiled firmware is forbidden from writing a normal TTFR record.

Profile records use `ferris-reader.ttfr-profile.v1`, live under
`benchmarks/ttfr/profiles/`, and are compared with
`scripts/compare-ttfr-profiles.py`. Compare only profile records with profile
records. The initial hardware profiles found cold-cache SD reads/writes plus
image/build CPU to be the main costs; warm-cache TTFR is dominated by FAT
metadata walking during `pagemap.load`. Exact records, current measurements,
schemas, and interpretation are maintained in `docs/ttfr.md` and
`benchmarks/ttfr/README.md`.

### Verify pixels, not state

When a claim is about **what the user sees**, prove it against the glass, not
against app state — the two can diverge (the render debounce defers repaints,
and a render error is silently swallowed):

- `scene`/`tree` describe app state; `shot` is the actual panel pixels. For
  "does X show on screen", capture a `shot` PNG and look at it.
- Every dump is answered *after* any pending frame presents, and carries a
  content fingerprint: `scene`'s header `fb=0x<hash>` equals the last
  `[TRACE] rendered ... fb=0x<hash>` line exactly when the dump matches the
  glass. `trace on` also logs `[TRACE] dirty activity=<a>` at the moment the
  app has a change the panel hasn't painted yet — the window where state and
  screen disagree.
- Injected serial presses present **immediately**, bypassing the 300ms
  physical-press debounce — timing or repaint behaviour measured by injection
  understates what a finger experiences. Physical-only effects need the
  emulator's frame-pixel tests (assert on `frame(&emu)`, not `scene()`) or the
  user's hands.
- **Passive listening**: put the tty in raw mode first —
  `stty -F /dev/ttyACM1 raw -echo min 1 time 0` then `cat /dev/ttyACM1`.
  The `ferris-debug` REPL only reads serial after sending a command, so it
  cannot be used as a monitor; and never run `cat` and `ferris-debug`
  concurrently — they steal each other's bytes.
- The firmware logs `[DBG] perf <label> <ms>ms bg=<bool>` for any main-loop
  action over 40ms; `bg=` is the quickest way to see whether background
  decode/page-map work is pending.
- Before trusting on-device decode/resume behaviour, check
  **Settings → "Disable cache"**: it persists across sessions and flashes, and
  silently turns every open into a full re-decode with the page-map skipped.

## Memory discipline — avoid allocations, reuse/pool

The device heap is 256 KB and fragments badly after a decode; transient
allocations at the wrong moment were the root cause of a whole class of
on-device freezes (#53) and invisible images (#57). In `ferris-core` code
that runs on device:

- **Avoid allocating on hot paths** (render passes, decode slices, page
  turns). Prefer a buffer that already exists.
- **Reuse/pool where possible**: long-lived buffers are carved **once, while
  the heap is whole** (session open / boot) and handed back for reuse — see
  `book::InflatePool` (DEFLATE windows, the JPEG build box, `warm_pool`) and
  the app-owned render band scratch (`render::warm_band_scratch`,
  `App::band_scratch`). New scratch needs should join one of these, not
  allocate ad hoc.
- Any allocation that must happen is **fallible** (`try_reserve`) and
  degrades gracefully (skip the frame, show a placeholder, retry later) —
  never an infallible growth that can panic the executor.

Memory behaviour is testable **on the host against the device's real
allocator**: `crates/ferris-devheap` reroutes the app core's allocations (the
emulator brackets every `App` call; host-only modelling is exempted) into a
256 KB arena run by the exact `linked_list_allocator` version the firmware's
`esp-alloc` LLFF heap wraps — real first-fit fragmentation, not byte counting.
See `crates/ferris-emulator/tests/device_heap.rs` (whole reading session in
the arena; refused allocations must degrade gracefully, infallible-alloc
deaths abort with the failing size) next to the older counting/capping suites
(`memory_budget`, `oom_survival`, `ui_alloc`), which remain as precise
regression counters. Caveat: the 64-bit host makes pointer-dense structures
up to 2× dearer, so a passing 256 KB arena is stricter than the device;
`ferris_devheap::POINTER_WIDTH_HEADROOM` documents the escape hatch.

## Firmware clippy

Run `cargo clippy` (not `--all-targets`) inside `firmware/`: it is `#![no_std]`
`no_main`, so `--all-targets` fails trying to build a `test` harness.

## Book cache format — bump `CACHE_FORMAT`

An EPUB is decoded into a structured block cache on the SD card — one file per
spine section (`/ferris/cache/<hash>/N.fbk`), streaming and bounded-memory —
and paged from there (`ferris-core::doc::structured`). Decoding is **incremental
and resumable**: `open_epub` decodes nothing itself (#48 — the open turn stays
bounded; on a cold cache the reader shows the progress banner until the first
background slice reveals content) and hands back a `Builder` the reader steps
in the background; the marker (`/ferris/cache/<hash>.don`,
`"<CACHE_FORMAT> <complete> <total> [<extra_start> <extra_len>]"`) records how
many sections are done, so a close stops decoding and the next open resumes. A
marker whose format stamp differs from the running firmware rebuilds the book
from scratch.

Reading positions are **section-encoded** (`doc::structured::SECTION_POS_TAG`:
section index + offset within that section's cache file), which lets a cold
open decode the saved place's section **first, out of order** — the optional
`<extra_start> <extra_len>` marker pair records that out-of-order run. After
the place's section, the build covers a `RestoreWindow` (default ~5 pages
forward, then ~2 back — the run grows downward for the backward step), so the
reader's immediate Next *and* Prev hit decoded content; only then does it march
forward to the end and backfill the rest. Within the target section, image
pixel decodes are held until its text is done and then run saved-page-first.
`cargo bench -p ferris-emulator --bench decode` measures it: a restore 25
sections deep costs the same as a fresh open (~one section), not the whole
prefix.

**Bump `CACHE_FORMAT` (in `crates/ferris-core/src/book/mod.rs`) whenever an
already-built cache would decode wrong under the new code** — i.e. any change to
the on-disk block format or the code that produces/reads it: the wire layout in
`doc::structured`, the block kinds emitted by `book::epub::xhtml`, or a bugfix in
the XHTML→blocks pass whose output should reach existing books. Bumping forces
every cached book to regenerate on next open; skipping it leaves readers paging
stale caches built by the old format. It is a manual, format-level version — it
is **not** tied to the firmware version, so ordinary releases don't needlessly
re-cache every book.

For *local iteration* on the decoder there is a **Settings → "Disable cache"**
toggle that re-decodes every open without touching `CACHE_FORMAT` or the card —
use it while developing, and still bump `CACHE_FORMAT` in the commit that ships
the format change.
