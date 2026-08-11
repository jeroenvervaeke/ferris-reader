# ferris-reader architecture

Rust firmware for the Xteink X4/X3 e-readers, designed emulator-first so
full UI flows are testable in CI. Inspired by
[CrossPoint Reader](https://github.com/crosspoint-reader/crosspoint-reader);
hardware facts, driver sequences, and refresh-policy lessons come from the
stock [freeink-sdk](https://github.com/Free-Ink/freeink-sdk) firmware and the
panel datasheets (cited at point of use).

## Layering

Arrows read "depends on"; the two shells implement `ferris-hal` and drive the
same deterministic `ferris-core`.

```mermaid
graph TD
    FW["firmware · ESP32-C3<br/>Embassy via esp-rtos<br/>esp-hal SPI/GPIO/I2C · real time"]
    EMU["ferris-emulator · host<br/>EmulatedPanel records frames + refresh modes<br/>DeviceProfile models X3/X4 · web front-end · UI-flow tests"]
    DEBUG["ferris-debug · host CLI<br/>serial debug channel"]
    INPUT["ferris-input<br/>button debounce + press/long-press<br/>host-tested, firmware-only"]
    CORE["ferris-core · no_std + alloc<br/>activities · App state machine · 1bpp framebuffer<br/>doc IR · paginator · typography · EPUB decode · settings<br/>deterministic — events in → frames out, no hardware, no time"]
    HAL["ferris-hal<br/>trait + plain-type boundary<br/>EinkPanel · Storage · DeviceModel"]

    FW --> CORE
    FW --> INPUT
    FW --> HAL
    EMU --> CORE
    EMU --> HAL
    DEBUG --> EMU
    DEBUG -. drives over serial .-> FW
    CORE --> HAL
    INPUT --> HAL
```

The two edge crates in detail: `ferris-input` is host-testable button debounce
and press/long-press classification, fed raw GPIO samples plus a millisecond
timestamp by the firmware — the emulator injects semantic events directly and
skips it. `ferris-debug` is the host CLI for the on-device serial debug channel
— inject presses, dump the scene as data, capture framebuffer PNGs (see
`firmware/README.md`).

Three rules keep this honest:

1. **`ferris-core` owns no clocks and spawns no tasks.** Time-dependent
   behaviour (boot splash timeout, auto page turn, debounced progress saves)
   is expressed as events (`Event::Tick`) delivered by the shell. Tests
   collapse time to zero; firmware uses Embassy timers.
2. **The framebuffer is the interface to the display.** The core draws into
   the single per-device 1bpp buffer (48,000 B on X4, 52,272 B on X3;
   single-buffer mode, as the stock firmware uses) and hands a
   geometry-carrying `PackedFrame` plus a `RefreshMode` to an `EinkPanel`
   implementation. Refresh policy (full flash on navigation, fast within a
   screen) lives in `App` and is asserted by tests; the panel driver may
   additionally *escalate* the mode for hardware reasons (wake transition,
   un-synced DTM planes) — see `firmware/src/panel.rs::display`.
3. **Device differences are data, not #ifdefs.** Capabilities derive from
   `DeviceModel` in ferris-hal (`caps()`, next to `geometry()`), so a
   contradictory model/capability pairing is unrepresentable and exactly one
   crate changes when a device is added; the emulator refuses impossible
   input (tilt on an IMU-less X4) so tests can't drift from reality.

## Async model

[Embassy](https://embassy.dev/) is the firmware's execution environment, via
[`esp-rtos`](https://crates.io/crates/esp-rtos) (which replaced
`esp-hal-embassy` for esp-hal ≥ 1.0 and provides the executor + time driver).

The split is deliberate: **async at the edges, pure state machine at the
core.** Input tasks push `InputEvent`s into an `embassy-sync` channel and the
firmware's shell loop (`firmware/src/runner.rs::run_app`) receives, updates
`App`, and presents frames — awaiting the panel's multi-second busy waits so
input keeps polling during refreshes. The channel and loop live in the
firmware crate, not ferris-core: queue depth and loop policy are firmware
wiring, and the core stays executor- and channel-free. Long-running work that
comes later (EPUB section layout, Wi-Fi transfers, OPDS) becomes Embassy
tasks that communicate with the core through the same event mechanism, never
by reaching into it.

Headless tests bypass the executor entirely and drive `App` synchronously —
determinism is the point. The emulator's interactive front-end and the
firmware are the two places where real time exists.

## Hardware facts (from the stock firmware)

| Fact | Source |
|---|---|
| ESP32-C3, ~380KB usable RAM, no PSRAM, 16MB flash | ESP32-C3 datasheet / device specs |
| X4 panel: SSD1677, 800x480 (48,000-byte frame); X3 panel: UC8253, 792x528 (52,272-byte frame); single-buffer mode | freeink-sdk `BoardConfig.h` (XTEINK_X3/X4 profiles), `-DEINK_DISPLAY_SINGLE_BUFFER_MODE=1` |
| Buttons: ADC resistor ladder — GPIO1 (Back/Confirm/Left/Right), GPIO2 (Up/Down), power GPIO3 active-low; shared by X3/X4 | freeink-sdk `InputManager.h/.cpp`, `BoardConfig.h` |
| UC8253 driver: OEM init, LUT banks, DTM1/DTM2 plane discipline, two-phase BUSY | freeink-sdk `Uc8253X3Driver.cpp`, `Uc8253X3Luts.h`, `EpdBus.cpp` |
| Portrait 480x800 logical default, 4 orientations | freeink-sdk `GfxRenderer` |
| 7 physical buttons (Back/Confirm/Left/Right/Up/Down/Power) | freeink-sdk `InputManager.h`, `BoardConfig.h` |
| X3 detection = probe for BQ27220 + RTC + IMU, cached in NVS | on-device I2C signature probe, cached in NVS |
| X3 panel: dedicated mode, ~770ms initial full syncs, HALF-refresh preconditioning | freeink-sdk `Uc8253X3Driver.cpp`; ~770ms measured on hardware |
| Refresh modes incl. HALF fallback semantics | freeink-sdk `Uc8253X3Driver.cpp` |

Timing values in `DeviceProfile` other than the X3 770ms figure are
placeholders to calibrate against hardware.

## The emulator

`crates/ferris-emulator` is a **harness around the real application**, not a
simulation of it.

- `EmulatedPanel` implements `EinkPanel`, records every pushed frame with its
  refresh mode, and accounts emulated display-busy time from per-profile
  timings — so tests can assert refresh *economics* ("menu moves must not
  full-flash"), not just final screens.
- `Emulator` exposes ergonomic test verbs: `press`, `long_press`, `tilt`
  (capability-checked), `finish_boot`, `activity()`, `pixel()`,
  `ink_coverage()`, `save_png()`.
- Every test can snapshot the screen to `target/tmp/ui-snapshots/*.png` for
  human review.
- The `ferris-emulator` binary serves the device to a browser (std-only HTTP,
  no dependencies): live screen, clickable buttons, keyboard shortcuts, tilt
  controls on X3, and a status line (current activity, refresh count,
  display-busy ms).

### Emulator fidelity roadmap

1. **Now**: geometry, refresh modes, busy-time accounting, X3/X4 capabilities.
2. **Ghosting model**: accumulate residue on partial refreshes, clear on full —
   lets tests assert the refresh policy keeps screens clean.
3. ✅ **Grayscale**: `EmulatedPanel` models the CrossPoint plane protocol
   *strictly* (LSB before MSB, both before the gray refresh, LSB ⊆ MSB,
   rebase or pay a scrub revert — misuse panics where hardware would no-op),
   composes the nudged pixels into 4-level `GrayFrame`s/PNGs, and accounts
   gray refresh busy time. Like the firmware, the planes re-render through
   the single framebuffer — no second frame buffer exists to model.
4. ✅ **SD card**: `DirStorage` mounts a host directory as the `Storage`
   trait (`--sd DIR`), and `MemoryStorage` backs deterministic tests —
   library flows already run end-to-end; EPUB follows with the reader.
5. **Timing/watchdog**: optional simulated clock to test debounced saves,
   auto page turn, sleep timers.
6. **Memory budget**: track peak emulated heap of core allocations against the
   ~380KB ceiling as a regression signal (indicative, not exact).

## Feature roadmap

Each phase lands with emulator tests first; hardware bring-up can lag behind
without blocking UI work. A mature e-reader feature set is the reference for
scope, not a checklist to replicate one-to-one.

1. ✅ **Foundation** — HAL traits, framebuffer/orientations, activity stack,
   X3/X4 profiles, flow-test harness, firmware shell.
2. ✅ **Input & settings** — long-press semantics (host-tested
   `InputTracker` in the `ferris-input` crate; the driver classifies the gesture once,
   activities consume semantic `Press`/`LongPress`),
   centralized logical remapping (physical→logical front
   button map applied centrally in `App`), settings store (self-validating
   blob via the `Storage` trait: `/ferris/settings.bin` on the SD card,
   file/memory in the emulator), Settings
   screen, and a refresh-frequency policy (every Nth consecutive Fast
   update escalates to a Half scrub), plus reading size/image tone and
   opt-in text anti-alias controls.
3. ✅ **Storage & library** — `Storage` trait (SD/SPI on device via
   embedded-sdmmc on the shared bus, host FS + in-memory in the emulator),
   file browser (with one-level-ahead directory prefetch so descending is
   instant), recent books; state under `/ferris/` (settings + recents).
   `Board` bring-up struct split out of firmware `main.rs` (the SD card
   shares the display's SPI bus — SCLK/MOSI/MISO, distinct CS). Book caches
   (`epub_<hash>/` etc.) land with the reader engine.
4. ✅ **Text rendering** — font engine + UTF-8 shaping and a shared styling
   layer (`ferris-core::typography`: `Font`/`Weight`/`Align`/`text_width`),
   plus the shared list-row widget (`ui::widgets::list_row`) that the second
   list screen (Library/Settings) triggered.
5. ✅(TXT+EPUB) **Reader engine** — the TXT reader landed first: streams a
   plain-text book through `Storage::read_at` (never whole in RAM), word-wraps
   a page per screen, pages by byte offset with a visited-offset back stack,
   and persists the reading position per book (`/ferris/progress.txt`, restored
   on open, saved on exit). **EPUB now renders through the same `Document` /
   `Pager` stack**: on first open it is decoded into a structured *block* cache
   on storage — one file per spine section (`/ferris/cache/<hash>/N.fbk`), built
   in spine order — which the reader pages through a
   `doc::structured::SectionedDocument`. The decode is **incremental and
   resumable**: `open_epub` decodes only the first section (a page's worth) and
   hands back a `Builder` the reader steps in the background while reading, so
   the first page appears without waiting for the whole book. A completion
   marker (`/ferris/cache/<hash>.don`, holding `"<CACHE_FORMAT> <done> <total>"`)
   records how many sections are cached, so closing mid-decode simply stops and
   the next open resumes; a marker whose `CACHE_FORMAT` stamp differs from the
   running firmware rebuilds the book from scratch. Subsequent opens are instant.
   The decode itself is a bounded streaming pipeline in `ferris-core::book`: a
   `no_std` ZIP reader (`miniz_oxide` streaming inflate, central-directory
   driven, entries filtered to content docs), a streaming XHTML→blocks pass, and
   an OPF-spine parser — all fed one bounded chunk at a time so a 140 KB chapter
   never sits in RAM whole. Opened from both the Library and Recent Books; `.md`
   is browsable but still shows a "coming soon" notice. The decode allocates
   fallibly (see the memory note below), so an oversized book declines with a
   notice rather than OOM-panics.

   The reader is **layered** so it can grow past plain text (`ferris-core::doc`):
   a **content IR** — a borrowed stream of styled `Block`s (`Paragraph` today,
   with `Heading`/`ListItem`/`Quote`/`Image`/`Rule` reserved) of `Run`s whose
   text is a `&str` into the read buffer, never an owned `String`; a `Document`
   trait each format implements (`TextDocument` now, an EPUB adapter later); and
   a format-agnostic `Pager` that streams blocks into one reused page buffer and
   wraps them into fixed-capacity line spans — so a page turn allocates nothing
   and the drawn line text borrows the buffer. The reader activity is just the
   controller (input → page moves, resume, draw); adding images or inline
   styling enriches the IR + paginator, not the activity. A book position is a
   resumable `(block, within)` cursor persisted in `progress.txt`.

   **Inline styled runs** now render: the XHTML pass decodes emphasis
   (`<b>`/`<strong>` → bold, `<i>`/`<em>` → italic, `<code>` → code) into the
   IR's per-run `InlineStyle`, the block cache stores it (one run per span), and
   the paginator carries the style boundaries over its page buffer so a wrapped
   line splits into styled segments with no extra copy. On the current u8g2 face
   set (regular + bold only) every emphasis draws **bold** — the one "stands out"
   weight the panel has — while the true style survives in the cache for a later
   italic face. The tag→structure and tag→style extractors live in separate
   modules (`book::epub::xhtml::{structure, inline}`) so parsing text shape and
   text styling stay apart. Emphasis via CSS classes (no semantic tag) is not
   picked up — there is no stylesheet parser.

   **OPF metadata** now labels books: the streaming OPF parser also captures
   the first `dc:title`/`dc:creator` (entities decoded, whitespace collapsed,
   bounded capture), persists them as a `.met` sidecar next to the cache
   marker — backfilled with a metadata-only parse when a pre-sidecar cache is
   reopened — and shows them in the reader's (truncating) title strip and the
   Recent Books rows, with the file name as the fallback.

   **Images** now render: the cache build decodes each `<img>`/SVG `<image>`
   reference — sequential/progressive JPEG (luma-only), PNG including Adam7,
   and the first GIF frame via `book::image`. Progressive coefficients and
   interlaced rows use capped scratch files rather than full-frame RAM. The
   shared back half box-downscales to the content width, ordered-dithers to the
   four `Ink` levels, and stores packed 2-bit pixel files (`.fim`, FNV-keyed and
   deduped) next to the block cache, splicing an `Image` record into the block
   stream. Unsupported, corrupt, or over-cap images retain a bounded `.alt`
   sidecar and render that text without interrupting surrounding prose. The
   reader keeps small visible images resident and draws larger ones in bands
   from storage; the renderer uses the same three-pass gray lowering as every
   other element, so only grayscale image pages pay the ~230ms gray refresh by
   default.

   **Anti-aliased reading text** is opt-in in Settings. `ferris-fontgen`
   rasterizes Liberation Serif into indexed, packed 2-bit assets for all 16
   reading size/weight/slant faces. Their advances remain the Luxi/supplement
   advances, so enabling AA does not repaginate. The renderer lowers glyph
   cores and two edge levels through the same BW/LSB/MSB passes as images,
   without render-time allocation; enabled text pages pay one gray refresh
   and the next base refresh uses the existing Half residue scrub.

   Lists, blockquotes, tables, navigation/TOC, and per-chapter page breaks are
   implemented. Remaining EPUB work is summarized in the
   [README](../README.md#epub-support) and tracked in GitHub issues with the
   [`epub` label](https://github.com/jeroenvervaeke/ferris-reader/issues?q=is%3Aissue%20state%3Aopen%20label%3Aepub).
6. ✅ **E-ink drivers** — UC8253 and SSD1677 drivers landed (OEM init, LUT
   banks, DTM plane discipline, busy-timeout errors), including 4-level
   grayscale: screens declare `Ink` tones (white/light/dark/black), the
   render lowers gray ink to *black* in the BW base frame plus two 1bpp
   nudge planes re-rendered through the same framebuffer (LSB flags dark
   gray, MSB flags both — no second buffer), and the panel fires the
   community `gc` bank over the displayed base
   (`EinkPanel::push_gray_plane`/`refresh_gray`/`rebase_gray`, ~230ms
   measured). The refresh that follows a gray present upgrades to the Half
   scrub — the nudge waveform leaves charge a Fast diff can't clear. The
   `gray` serial command opens a four-band test card as the built-in
   calibration consumer; EPUB images and opt-in AA reading text now ride the
   same pipeline. The OEM windowed preconditioning path is deliberately
   unported (CrossPoint production doesn't fire it). The shared `EpdBus`
   applies each controller's SPI rate, row order, and BUSY polarity; the X4
   path keeps the SSD1677's BW/RED RAM planes synchronized for fast
   differential updates.
7. ✅ **Device services** — battery (✅ BQ27220 readout polled by a firmware task
   into `App` via `Event::Battery`/`App::set_battery` and drawn as a top-right
   indicator — chrome like the button sheet, `ferris-hal::BatteryReading`; the
   indicator repaints lazily with the next screen update, never flashing the
   panel on a poll), standby/power (✅ a Power short-press toggles an app-owned
   physical-button lock, exempt on the boot splash. Locking persists the reader
   place and replaces the button sheet with a square-edged black key banner
   labeled "locked" over the retained page through a clean full
   refresh (white scrub, then target drive); a second short press restores the
   sheet through the same clean refresh while application work and transparent
   light sleep continue.
   A long Power press or Auto sleep timeout enters real power-off: input/ticks
   are swallowed, background decode pauses, and a separate black screen—with
   the normal Ferris mark in a white outline, "Ferris reader", and a rotation-
   aware "turn on" arrow aimed at the physical Power key—stays on glass at zero
   power. The wake press queues a Full flash. Shells mirror
   power-off onto a consuming panel typestate — `EinkPanel::deep_sleep(self) ->
   Sleeping`, `SleepingPanel::wake(self)` — ordered around the render (wake
   before, sleep after), so pushing a frame to a deep-slept controller is
   unrepresentable. On X3, foreground idle also enters RTC-timed MCU light
   sleep between ADC-ladder polls; a long Power press persists the reader place,
   retains route/rotation in RTC memory, and deep-sleeps the MCU until GPIO3
   wakes it. Resume skips the boot splash and reconstructs the retained route,
   reopening a reader from its persisted bookmark). Tilt page-turn
   gestures were prototyped (a `firmware/src/imu.rs` QMI8658 driver feeding a
   host-tested tilt classifier) and **removed** as gimmicky — orientation
   alone can't tell a deliberate tilt from setting the device down flat, so a
   resting position misfired. The **IMU driver survives**: `imu.rs` reads the
   X3 accelerometer (verified on hardware — a clean 1g at rest), read once at
   boot with no runtime consumer yet. Its axes were calibrated on hardware
   into the canonical device frame (+X top, +Y left, +Z out of screen), and
   `ferris_hal::Orientation::from_gravity` decodes a sample into a pose
   (portrait / inverted / landscape-left/right / face-up/down) — the
   foundation a future auto-rotate builds on. RTC (✅ DS3231 read by the same
   firmware sensor task as the battery, fed into `App` via `Event::Clock`, and
   drawn as a top-left `HH:MM` clock indicator — the left-hand mirror of the
   battery indicator). Unlike battery, a minute rollover repaints, but as an
   *incidental* Fast exempt from the ghost-clearing escalation, so a
   once-a-minute tick redraws only the clock corner and never flashes the
   panel; the BCD/12-24h decode lives host-tested in `ferris_hal::Clock`
   (`from_ds3231_registers`), like `Orientation::from_gravity`. ✅ **Settable**
   too: Settings → "Set clock" (RTC models only) opens a boxed `HH:MM` + AM/PM
   picker (side Up/Down adjust the field, Confirm steps hour→minute→commit,
   Left/Right pick AM/PM); the committed 24h time flows core→shell via
   `App::take_clock_write`, and the sensor task (sole I2C owner, woken by an
   embassy `Signal`) writes the DS3231 — zeroing seconds, clearing EOSC/OSF so a
   chip frozen after power loss restarts. An unset chip reads `00:00` until set.
8. **Network (optional, later)** — Wi-Fi via `esp-radio`, file transfer,
   OPDS. Scope-gate deliberately: reading experience first.

## Memory discipline

The 380KB ceiling still rules. Rust helps (ownership, no hidden exceptions)
but the same habits apply:

- One framebuffer allocation for the app's lifetime; buffers allocated on
  activity enter, freed on exit (RAII does the freeing).
- `heapless` / fixed buffers in hot paths; `alloc` reserved for
  activity-lifetime objects. No `format!` in render loops.
- Watch generic bloat: prefer concrete types and small trait objects over
  wide monomorphization (the `std::function` bloat lesson translates
  to "don't spray `impl Fn` closures through library code").
- Fallible allocation is implemented for the EPUB decode (Rust's `try_reserve`
  in place of a no-throw allocation helper). The decode peaks at ~44 KB
  (the `miniz_oxide` streaming-inflate window) plus small chunk buffers; the
  firmware heap was grown from 128 KB to 256 KB to fit that alongside the
  framebuffer (128 KB OOM-panicked mid-decode). On top of the headroom, every
  decode buffer is allocated with `try_reserve`, and the inflate window is
  *probe*-reserved before the (infallible) `new_boxed` — so a book too large for
  the free heap surfaces `EpubError::OutOfMemory` and the reader shows a "Book
  too large to open" notice instead of aborting. `format!`-scale strings are
  left infallible (bytes, not KB).
