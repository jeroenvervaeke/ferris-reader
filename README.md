# ferris-reader

Open-source Rust firmware for the ESP32-C3-based Xteink **X4** and **X3**
e-readers, built on [Embassy](https://embassy.dev/), with a first-class
emulator so the entire UI can be exercised in tests without hardware.
Inspired by [CrossPoint Reader](https://github.com/crosspoint-reader/crosspoint-reader),
and built on the hardware knowledge of the stock
[freeink-sdk](https://github.com/Free-Ink/freeink-sdk) firmware.

## The one architectural rule

**`ferris-core` never touches hardware or time.** The application (activities,
rendering, book engine) is a deterministic state machine behind the
`ferris-hal` traits: input events go in, framebuffer refreshes come out.

Two shells drive that same core:

| Shell | Where | Time & IO |
|---|---|---|
| `firmware/` | ESP32-C3 device | Embassy tasks, esp-hal drivers |
| `crates/ferris-emulator` | your desktop / CI | emulated panel + injected events |

Because the emulator runs the *real* application, a UI-flow test is just:

```rust
let mut emu = Emulator::new(DeviceProfile::x3());
emu.finish_boot();
for _ in 0..3 {
    emu.tilt(TiltDirection::Forward)?; // X3-only input — rejected on an X4 profile
}
emu.press(Button::Confirm);            // Library -> ... -> About, then enter it
assert_eq!(emu.activity(), "about");
assert_eq!(emu.last_refresh(), Some(RefreshMode::Full));
```

No display, no clock, no flakiness — and every step can dump a PNG of the
screen exactly as a reader would see it.

## Crate map

```
crates/
  ferris-hal        no_std   the core<->platform contract: device models +
                             derived capabilities/geometry, buttons, tilt,
                             refresh modes, PackedFrame, the EinkPanel and
                             Storage traits
  ferris-core       no_std   framebuffer (1bpp, orientation-aware), activities
                             (home, library browser, recent books, settings),
                             App state machine (no executors, channels, or time)
  ferris-emulator   std      X3/X4 device profiles, recording panel, host-FS +
                             in-memory Storage, UI-flow test harness, PNG
                             snapshots, interactive web front-end
firmware/           no_std   ESP32-C3 shell: esp-hal + esp-rtos (Embassy executor),
                             UC8253 driver, input task, event loop; separate cargo
                             workspace (riscv32imc target) — see firmware/README.md
```

## Quickstart

```bash
# run all UI-flow tests headless (writes screen PNGs to target/tmp/ui-snapshots/)
cargo test --workspace

# drive the emulated device interactively in your browser
cargo run -p ferris-emulator -- --device x3   # or x4
# then open http://127.0.0.1:3456/  (arrows/Enter/Backspace; T/G = tilt on X3)
# mount a host directory as the SD card (books + persisted state live in it):
cargo run -p ferris-emulator -- --device x3 --sd ./my-library

# build the ESP32-C3 firmware (needs: rustup target add riscv32imc-unknown-none-elf)
cd firmware && cargo build --release
# flash with espflash: cargo run --release
```

## Devices

Both targets are ESP32-C3 (single-core RISC-V, ~380KB usable RAM, no PSRAM)
with the same board pinout and a single 1bpp framebuffer. Differences are
modeled in `DeviceProfile` (facts from the freeink-sdk `BoardConfig.h`):

| | X4 | X3 |
|---|---|---|
| Panel | SSD1677, 800x480 (48,000B frame) | UC8253, 792x528 (52,272B frame) |
| IMU (tilt page turn) | – | ✓ QMI8658 |
| Fuel gauge | – (ADC estimate) | ✓ BQ27220 |
| External RTC | – | ✓ DS3231 |
| Panel quirks | baseline | dual-plane DTM bookkeeping, ~770ms full syncs |

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design, the
feature roadmap, and the emulator fidelity roadmap. The reproducible
time-to-first-restored-page benchmark and X3 workflow are in
[docs/ttfr.md](docs/ttfr.md); versioned hardware records and their schema live
under [benchmarks/ttfr](benchmarks/ttfr/README.md).

## Features

Working today on **both the X3 and X4** — every UI flow is covered by emulator
tests and exercised on real hardware:

- **Reading** — TXT and EPUB, streamed page-by-page so a book never sits in
  RAM whole, word-wrapped one page per screen with a visited-offset back
  stack. Reading position is saved per book and restored on open. EPUB opens
  fast: the first page shows at once while the rest of the book keeps decoding
  in the background as you read, into a bounded, resumable on-card cache — so
  reopening is instant. Restoring a deeply-read book on a cold cache decodes
  the saved place's *section* first, out of order (its pictures
  saved-page-first), then a few pages around the place — the very next Next
  or Prev always hits decoded content — then the rest; even a full rebuild
  restores in one section's decode time, not the whole prefix's.
- **Concurrent & responsive** — an [Embassy](https://embassy.dev/) async
  runtime runs input, the battery/RTC sensor poll, and the render loop as
  independent tasks. Input keeps registering during the multi-second e-ink
  refreshes, and EPUB decoding runs as bounded background slices between
  events, so the UI never blocks on I/O or a slow panel.
- **Library** — file browser with one-level-ahead directory prefetch (so
  descending is instant), wrap-around selection, held-button page jumps, and a
  directories-first, case-insensitive sort. Markdown is browsable with a
  "coming soon" notice.
- **Recent books** — bounded most-recent-first list, pruned of files that
  vanished; long-press to drop an entry.
- **Settings** — compact list UI with an in-place front-button remap wizard,
  reading size, opt-in anti-aliased text, image tones, and a configurable
  refresh-frequency policy.
- **E-ink** — a real UC8253 driver (OEM init, LUT banks, DTM plane discipline)
  with a refresh policy that flashes on navigation and stays fast within a
  screen ([firmware/README.md](firmware/README.md) has the driver file map and
  expected serial output).
- **Device services (X3)** — battery indicator (BQ27220), a top-left `HH:MM`
  clock backed by the DS3231 RTC and settable from Settings, and sleep/wake on
  a Power short-press that holds the last frame at zero power. The QMI8658 IMU
  is read at boot and decoded into a device orientation.
- **Emulator** — runs the *real* application on your desktop: browser
  front-end (live screen, clickable buttons, keyboard + tilt), PNG screen
  snapshots, and headless UI-flow tests that assert refresh economics, not just
  final screens.

### EPUB support

The reader decodes an EPUB once into a structured block cache — paragraphs,
headings, rules, and styled inline runs — and pages it, so the structural core
every ebook shares works well while the rest of presentation stays out of scope
for now. Full matrix: [docs/epub-support.md](docs/epub-support.md).

- **Supported** — OCF ZIP container (`DEFLATE`/`STORE`), `container.xml` → OPF,
  spine reading order across all content documents, XHTML → structured blocks
  (paragraphs, line breaks, indented nested blockquotes, bulleted/numbered
  nested lists, reflowed tables),
  **inline emphasis** (`<b>`/`<i>`/`<em>`/`<strong>`,
  or CSS `font-weight`/`font-style` rules) rendered in the reading face's true
  bold/italic/bold-italic, **General Punctuation and Greek** (em/en dashes,
  curly quotes, ellipsis, α–Ω) from a bundled supplement face, character
  entities, **title and author** from the OPF metadata (shown in the reader's
  title strip and the Recent Books rows, cached next to the book's block
  cache), and correct dropping of `<head>`/`<style>`/`<script>`. Plus reader
  behaviours: reflowable word-wrap, per-book resume, page-history back
  navigation, an EPUB 3 nav / EPUB 2 NCX **table of contents** in the reader's
  bottom-sheet menu with nested drill-down, explicit level-up rows, breadcrumbs,
  and one-press Back dismissal, exact shared-document chapter targets, page
  jumps, position feedback, and a current-chapter marker. Contents can
  temporarily pause and resume an in-progress decode instead of waiting for the
  whole book. The decode cache reopens instantly, and an over-large book is
  declined instead of crashing.
- **Degraded** — headings render in a distinct bold face but at one size for all
  levels; `<code>` renders in the regular reading face (no monospace);
  `<pre>` keeps its text but loses whitespace and monospacing.
- **Images** — covers and inline figures (baseline JPEG and non-interlaced
  PNG) decode on-device to 4-level grayscale: luminance → ordered dither →
  packed pixel files next to the block cache, rendered through the panel's
  grayscale pipeline. Reading text can opt into 2-bit anti-aliased glyphs
  through Settings; the default keeps text-only pages on the plain BW cadence.
- **Not supported** — CSS beyond the emphasis properties, GIF/WebP/SVG images,
  progressive JPEG, embedded fonts, MathML, followable in-book body links,
  fixed-layout EPUB, audio/video, scripting, and DRM.

Followable in-book hyperlinks and IMU-driven auto-rotate are next milestones —
see the [roadmap](docs/ARCHITECTURE.md).

## License

MIT.
