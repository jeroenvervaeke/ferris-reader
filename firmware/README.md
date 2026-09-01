# ferris-firmware (ESP32-C3)

The Embassy shell around `ferris-core` for the Xteink X4/X3. Separate cargo
workspace because it targets `riscv32imc-unknown-none-elf`.

File map:

| File | Owns |
|---|---|
| `main.rs` | bring-up + wiring: RTOS/heap, buses, pins, task spawns, app loop policy |
| `runner.rs` | the event channel + receive/update/present/persist loop, plus the serial debug channel |
| `panel/` | X3 UC8253 and X4 SSD1677 drivers, plus their shared SPI transport |
| `luts.rs` | OEM waveform tables — reference data, do not hand-review the bytes |
| `input.rs` | ADC-ladder buttons: band tables + sampling (gesture logic lives in ferris-hal `InputTracker`) |
| `power.rs` | battery-idle light sleep, panel quiescence, and Power-button MCU deep sleep/resume |
| `probe.rs` | X3 I2C fingerprint (BQ27220/DS3231/QMI8658) + battery readout |
| `hw.rs` | pin/register constants (pins are documentation; I2C constants are consumed) |

```bash
rustup target add riscv32imc-unknown-none-elf
cargo install espflash --version =4.5.0 --locked
cargo build --release

# flash safely from the repository root
cd ..
./scripts/provision-reader.sh /dev/ttyACM1

# diagnostic-only fixed-memory profiler build
(cd firmware && cargo build --release --features bench-profile)
./scripts/provision-reader.sh /dev/ttyACM1
```

From the repository root, `just bin` builds
`target/ferris-reader-x3.bin`, the app-only release image used by the website
installer and cable recovery. The recipe fails if the image exceeds the
`0x640000`-byte app slot.

Cable flashing explicitly configures the device's 16 MB flash, uses
[`partitions.csv`](partitions.csv), writes `app0`, and clears only `otadata`
so the bootloader selects that slot. NVS and the other data partitions are
preserved. First provision the rollback-capable bootloader with
[`scripts/provision-reader.sh`](../scripts/provision-reader.sh); browser updates
then remain confined to the inactive application slot and OTA metadata.

The build probes the X3-only I2C peripherals at boot and selects either the
**Xteink X3** (UC8253 792x528) or **Xteink X4** (SSD1677 800x480) panel driver.

## Releases

Run the **Release firmware** workflow and choose `major`, `minor`, `patch`, or
`specific` (use `specific` for versions such as `1.0.0-rc.1`). The workflow
opens a version/changelog PR; merging it publishes both model-named binaries,
release notes, the project license, and generated third-party licenses.
Both binary names contain the same firmware because model detection happens at
boot. Pre-release SemVer versions are published as GitHub prereleases.
The repository needs `RELEASE_APP_CLIENT_ID` and the installed GitHub App's PEM
as the `RELEASE_APP_PRIVATE_KEY` Actions secrets; the app needs Contents and
Pull requests read/write access. Release-preparation commits are signed as the
installed App's bot account.

What it does on real hardware:

- **Serial logging** over USB-Serial-JTAG (esp-println) + panic backtraces
  (esp-backtrace). Use a serial monitor after gated provisioning.
- **Serial debug channel** over the *same* USB-Serial-JTAG, so an agent or
  developer can drive the device without touching the buttons. The app loop
  reads newline-terminated commands and answers with `[...]`-prefixed lines
  interleaved with the normal logs:

  | Command | Effect |
  |---|---|
  | `press\|long <btn>` | inject a physical button press (`btn` ∈ back/confirm/left/right/up/down/power) |
  | `back` | dispatch logical Back without applying the physical-button remap (used by benchmark cleanup) |
  | `rotate <pose>` | set the screen rotation (`pose` ∈ portrait/inverted/cw/ccw) |
  | `time HH:MM` | inject a wall-clock reading, as the DS3231 sensor poll would (drives the clock indicator) |
  | `gray` | open the grayscale test card (four labelled tone bands driving the 4-level pipeline); `press back` leaves it. Note `shot` shows the 1bpp *base* frame — gray bands read black in it; the tones live on the glass |
  | `scene` | dump the screen as a structured `[SCENE]` element list (positioned draw primitives). Answered *after* any pending frame presents; the header's `fb=0x<hash>` fingerprints the panel content (it equals the last `rendered` trace's hash exactly when the dump matches the glass) |
  | `tree` | dump the active screen's `[TREE]` widget tree *before* layout (nesting, spacing, per-node measure) |
  | `shot` | dump the framebuffer as base64 (`[SHOT]` lines; it *is* a P4 bitmap) |
  | `trace on\|off` | log `[TRACE]` lines: `dirty activity=<a>` when the app has a new frame the glass does not show yet, and `rendered mode=<m> activity=<a> fb=0x<hash>` when a frame is actually pushed |
  | `status` | one-line reader internals dump (decode progress, image cache, last error, heap) |
  | `ttfr` | from the Library, inject Confirm and report TTFR-readable/complete only after the relevant panel BUSY waits; includes SD totals and phase timing |
  | `benchmark disabled\|enabled <block.within> <book-path>` | start a self-contained TTFR run from any screen with an explicit resume position, fixed display settings, and Fast-only refresh accounting; completion restores user state without persisting benchmark progress |
  | `tocbench <block.within> <book-path>` | start a self-contained Contents run while EPUB decoding is active; reports cold TOC load/open, retained-TOC warm reopen, decoder resume, panel, refresh, and SD-I/O timings, then restores user state |
  | `put <path> <bytes>` / `putc <hex>` / `putd` | upload a file to the SD card: `put` truncates/creates and announces the expected size, each `putc` appends one hex chunk (≤96 bytes) and is acked, `putd` verifies the byte count. For pushing fixture books without touching the card — use the host CLI's `put` below, which paces chunks on the acks |
  | `ls <path>` | list a directory: one `[LS]` line per entry (`d`/`f` flag, size, name), streamed from the scan (never buffered whole). Assert what is on the card without pulling it |
  | `get <path>` | stream a file back to the host as base64 `[GET]` lines (a `bytes=` header, body, `end`) — the download counterpart to `put`, for cache/`.fim`/`.src` inspection. Use the host CLI's `get … --out <local>` below, which decodes and length-checks it |
  | `rm <path>` | delete a file (refuses directories); clean up fixture books and `d<n>.src` spills |
  | `mkdir <path>` | create a directory (succeeds if it exists) |
  | `stat <path>` | probe a file's size (`[STAT] <path> size=<n>`) or report it `missing` — verify an upload without a full `get` |

  `espflash`'s monitor is receive-only, so use the `ferris-debug` host CLI (in
  `crates/ferris-debug`) to send commands and decode a `shot` into a portrait
  PNG. It talks to the CDC-ACM tty directly (via `stty`), so it needs no serial
  crate — just the port (the X3's USB-Serial-JTAG is usually `/dev/ttyACM1`):

  ```bash
  cargo run -p ferris-debug -- --port /dev/ttyACM1 press confirm
  cargo run -p ferris-debug -- --port /dev/ttyACM1 scene
  cargo run -p ferris-debug -- --port /dev/ttyACM1 --out screen.png shot
  cargo run -p ferris-debug -- --port /dev/ttyACM1 put fixture.epub /test/fixture.epub
  cargo run -p ferris-debug -- --port /dev/ttyACM1 ls /ferris/cache
  cargo run -p ferris-debug -- --port /dev/ttyACM1 stat /test/fixture.epub
  scripts/benchmark-ttfr.sh                    # also writes a versioned JSON record
  cargo run -p ferris-debug -- --port /dev/ttyACM1 --book "/Author/Book.epub" tocbench
  scripts/profile-ttfr.sh                      # requires bench-profile firmware
  cargo run -p ferris-debug -- --port /dev/ttyACM1 --out got.fbk get /ferris/cache/<hash>/0.fbk
  cargo run -p ferris-debug -- --port /dev/ttyACM1 rm /test/fixture.epub
  cargo run -p ferris-debug -- --port /dev/ttyACM1           # interactive REPL
  ```

  The command grammar and the scene/framebuffer serializers are the pure,
  host-tested `ferris_core::debug` module; the firmware crate owns the wire I/O
  and `ferris-debug` owns the host end. The reproducible five-run TTFR fixture,
  mid-book bookmark, cache modes, and baseline are in
  [`docs/ttfr.md`](../docs/ttfr.md).
- **E-ink display** via drivers ported from the freeink-sdk production
  drivers (`Uc8253X3Driver.cpp`, `Ssd1677Driver.cpp`, and `EpdBus.cpp`). The
  X3 and X4 panel writes use 20 MHz by default. The optional
  `x4-panel-overclock` feature selects 40 MHz for X4 only; 40 MHz exceeds the
  SSD1677 write specification and must not be enabled without full pixel
  validation. The X4 path uses the stock init and FULL/HALF sequences,
  the validated `0x1C` fast-DU shortcut while the panel is powered (falling
  back to the stock FAST sequence from power-down), active-high BUSY,
  dual-RAM differential refresh, and custom grayscale/revert LUTs. The X3
  path uses verbatim OEM init
  and waveform LUTs (byte-diffed against the SDK source), FULL/HALF/FAST
  banks with the X3's DTM1/DTM2 plane bookkeeping, two initial full syncs
  with the conditioning pass, two-phase BUSY waits. 4-level grayscale via
  the community `gc` nudge bank (~230ms measured): nudge planes into
  DTM1/DTM2 (transmitted un-inverted — plane bits are update flags, not
  ink), gray refresh over the displayed BW base, plane rebase afterwards so
  the next differential stays valid, and a scrub revert as the recovery for
  an interrupted sequence. The OEM `preBwMid` preconditioning bank is
  deliberately not ported (CrossPoint's production grayscale paths don't
  fire it).
- **Buttons** via the Xteink ADC ladder (freeink-sdk `InputManager`):
  Back/Confirm/Left/Right on GPIO1, Up/Down on GPIO2 (11dB, band tables from
  the SDK), power on GPIO3 active-low; 5ms debounce at a 15ms poll. The
  input task keeps polling *during* refreshes because the panel driver
  awaits Embassy timers instead of blocking. Debounce + press/long-press
  classification live in ferris-hal's host-tested `InputTracker`: a tap
  emits `Press` on release, a 500ms hold emits `LongPress` while still held.
- **Settings** persisted as a self-validating blob (magic/version/CRC) at
  `/ferris/settings.bin` on the SD card. Loaded at boot (missing or corrupt →
  defaults), written by the app loop only when a setting actually changes.
  The Settings screen is reachable from the home menu.
- **Battery**: X3 reads the BQ27220 on SDA=20/SCL=0 @400kHz; X4 samples
  GPIO0 through the 2:1 divider documented by freeink-sdk's `XTEINK_X4` board
  profile, averages eight calibrated ADC readings, and smooths successive
  20-second samples before reporting %/mV.
- **X3 I2C probe**: BQ27220 / DS3231 / QMI8658 signatures logged at boot,
  battery %/mV/mA readout.
- **SD card + TXT/EPUB reader** via embedded-sdmmc over the shared SPI bus. The
  file browser lists books; opening a `.txt` streams it page-by-page through
  `Storage::read_at` (seek + read, never the whole file in RAM) and saves the
  reading position per book under `/ferris/`. Opening a `.epub` decodes it once
  into a structured block cache (`/ferris/cache/<hash>.fbk`) — a bounded
  streaming zip+XHTML decode in `ferris-core::book` that keeps headings, rules
  and reading order — and then pages that cache; later opens hit the cache and
  are instant. `.md` still shows a
  "coming soon" notice. Two device-specific details make EPUB work here:
  `SdStorage::read_at` keeps the book's file handle **open** across reads (a
  fresh handle re-walks the FAT from the start each call — O(offset) — which
  turned a decode into minutes), and the heap is 256 KB (128 KB OOM-panicked
  under the ~44 KB inflate window; see `main.rs`). First-open of a large
  image-heavy EPUB takes several seconds; it is one-time per book.

Expected serial output on a healthy X3: `[HW] X3 probe: pass1=3(...)
pass2=3(...); detected Xteink X3`, a sane `[BAT]` line, `[PANEL] UC8253 initialized (792x528)`,
then `[SETTINGS] loaded: Settings { .. }`, then `[PANEL] wait complete:
X3_DRF (...)` lines as the boot splash and home menu draw, and
`[INPUT] Press(<Button>)` / `[INPUT] LongPress(<Button>)` per gesture. An X4
reports low probe scores, `detected Xteink X4`, and
`[PANEL] SSD1677 initialized (800x480)` and `[BAT] X4 ADC: <pct>% <mv>mV`;
it has no RTC/IMU readouts.
Buttons navigate the menu; Up from the top wraps to About; the Settings
screen edits are followed by a `[SETTINGS] saved 16 bytes` line and survive
a power cycle.

Bring-up note (verified on two X3 units): the ADC ladder is only readable
with `AdcCalBasic` calibration enabled. Without it the SAR runs with
init-code 0, every reading sits ~+1660 counts above the freeink-sdk band
tables, and the two highest taps (Back/Confirm) clip into the 4095 idle
rail — they look electrically dead.

Sleep/wake: after the configurable Settings → Light sleep idle delay (Immediate
by default), a battery-powered ESP32-C3 enters 15ms RTC-timed light-sleep slices
between ADC-ladder samples; the ladder has no edge interrupt, so the timer
preserves every front/side button. The panel's high-voltage drive powers off on
the next 10-second idle heartbeat. USB traffic unconditionally keeps both awake
so debug and flashing stay reliable.

A short Power press persists the reader bookmark, locks the physical buttons,
and replaces the button sheet with a square-edged black key banner labeled
"locked" over the retained screen. Both lock and unlock use the
panel's clean full refresh (white scrub, then target drive) so stale black
chrome cannot invert on the new frame. A second short press unlocks and restores
the sheet; application work and transparent MCU light sleep continue while locked. A
long Power press (or configured Auto sleep timeout) paints a separate black
power-off screen with the normal Ferris mark outlined in white, "Ferris reader",
and a rotation-aware "turn on" arrow aimed at the physical Power key; it retains
the current route and rotation in RTC memory, then deep-sleeps both panel and
MCU. GPIO3 is the sole deep-sleep wake source.
Power wake skips the boot splash, suppresses the held wake press until release,
and restores the retained screen (reopening a reader at its saved bookmark).
The serial device disconnects during deep sleep and re-enumerates after wake.

Not ported yet: IMU tilt input.

Hardware-verified on real X3 units: boot, panel init + all refresh modes
(clean screen, no ghosting), I2C probe 3/3, battery readout, all seven
buttons, battery-idle light sleep with side-button wake, and Power deep sleep
(power-off frame painted, panel + MCU asleep, GPIO3 wake restores the same
reader frame without replaying the wake press), and 4-level grayscale (the
`gray` test card's base + gray-refresh sequence runs clean — gray refresh
~230ms — and the first refresh after it is the residue-clearing Half
scrub, leaving the next screen artifact-free).
