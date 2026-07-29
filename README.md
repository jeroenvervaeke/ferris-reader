<div align="center">

# ferris-reader

<img src="docs/assets/ferris-reader-logo.svg" alt="Ferris reading a book" width="320">

**Fast, open-source Rust firmware for the Xteink X3 and X4 e-readers.**

Read TXT and EPUB books, keep your library on an SD card, and test the real
reader UI in a desktop emulator—no hardware required.

[![CI](https://github.com/jeroenvervaeke/ferris-reader/actions/workflows/ci.yml/badge.svg)](https://github.com/jeroenvervaeke/ferris-reader/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[Features](#-features) · [Try it](#-try-it) · [Devices](#-devices) ·
[Architecture](#-architecture) · [Documentation](#-documentation)

</div>

Built on [Embassy](https://embassy.dev/), inspired by
[CrossPoint Reader](https://github.com/crosspoint-reader/crosspoint-reader),
and informed by the stock
[freeink-sdk](https://github.com/Free-Ink/freeink-sdk) firmware.

## ✨ Features

**Legend:** ✅ Implemented · 🟡 Partially implemented · 🧭 Planned
(linked issue) · 🚫 Not planned

> **Hardware status:** All implemented and partially implemented features below
> are tested in the emulator and on a physical X3. The X4 profile is
> emulator-tested, but physical X4 validation is still pending—the device is on
> its way. Coming soon.

### Reading and library

| Status | Feature |
|---|---|
| ✅ | **TXT and reflowable EPUB reading** with word wrapping, four font sizes, page history, and per-book progress |
| ✅ | **Fast EPUB open and resume** using a bounded, resumable SD-card cache; deeply-read books restore from the saved section instead of decoding the whole prefix |
| ✅ | **Table of contents** for EPUB 3 navigation documents and EPUB 2 NCX, including nested chapters, breadcrumbs, page jumps, and exact fragment targets |
| ✅ | **Illustrated books** with four-level grayscale covers, figures, inline images, and optional anti-aliased reading text |
| ✅ | **Readable tables** with captions, bold headers, `colspan`, wrapped cells, bordered grids, and a stacked fallback for wide tables |
| ✅ | **Library browser** with directory prefetch, directories-first sorting, wrap-around selection, and held-button page jumps |
| ✅ | **Recent books** with missing-file cleanup and long-press removal |
| ✅ | **Reader settings** for font size, image tones, text anti-aliasing, refresh frequency, and front-button remapping |
| 🟡 | **Markdown** files appear in the library, but opening one still shows “coming soon” |
| 🧭 | **IMU-driven auto-rotate** is tracked in [#17](https://github.com/jeroenvervaeke/ferris-reader/issues/17) |
| 🚫 | PDF, MOBI/AZW, CBZ/CBR, and other document formats |

### Device and display

| Status | Feature |
|---|---|
| ✅ | Responsive async input, rendering, storage, battery, and RTC tasks |
| ✅ | E-ink refresh policy that uses fast updates while reading and periodic scrubs to control ghosting |
| ✅ | X3 battery gauge, RTC clock, sleep/wake, and boot-time orientation detection |
| ✅ | Browser-based emulator with the real application core, keyboard/clickable controls, PNG snapshots, and deterministic UI-flow tests |
| 🧭 | X4 grayscale driver and emulator timing calibration are tracked in [#45](https://github.com/jeroenvervaeke/ferris-reader/issues/45) |

### EPUB support

The reader turns each EPUB into a compact structured cache and pages that
cache. This keeps memory bounded on the ESP32-C3 while preserving the parts of
an ebook that matter most on a small monochrome screen.

| Status | Capability | Details |
|---|---|---|
| ✅ | Container and reading order | ZIP `DEFLATE`/`STORE`, UTF-8 entry names, `container.xml` → OPF, manifest, and spine order across content documents |
| ✅ | Reflowable structure | Paragraphs, line breaks, headings, horizontal rules, nested bulleted and numbered lists, indented nested blockquotes, and fresh-page chapter starts |
| ✅ | Tables | Centered bordered grids, captions, header emphasis, `colspan`, cell wrapping, multi-page rows, and stacked wide-table fallback; nested tables keep their text |
| ✅ | Text and emphasis | UTF-8, Latin accents, General Punctuation, Greek, character entities, and true bold/italic/bold-italic from semantic tags or CSS emphasis rules |
| ✅ | Navigation | EPUB 3 `nav.xhtml` and EPUB 2 NCX contents with nested drill-down, exact targets, current-chapter feedback, and cooperative loading during decode |
| ✅ | Book metadata | First OPF title and creator shown in the reader and Recent Books |
| ✅ | Images | Baseline/extended-sequential JPEG and non-interlaced PNG covers and figures, including base64 `data:` images, scaled and dithered to four gray levels |
| ✅ | Reader behavior | Reflowable pagination, adjustable font size, resume, page-history Back, fallible oversized-book handling, instant cache reopen, and page-map resume |
| 🟡 | Heading and code styling | Heading levels are preserved but share one visual size; preformatted and code blocks keep their text but collapse whitespace and use the regular reading face. Completion is tracked in [#149](https://github.com/jeroenvervaeke/ferris-reader/issues/149) |
| 🟡 | Package edge cases | The first rendition is opened; `mimetype`, non-linear spine items, and manifest fallbacks are not fully honored. Completion is tracked in [#152](https://github.com/jeroenvervaeke/ferris-reader/issues/152) |
| 🟡 | CSS | `font-weight` and `font-style` emphasis work; colors, margins, sizing, alignment, and layout rules are ignored |
| 🧭 | In-book links, cross-references, and footnotes | [#148](https://github.com/jeroenvervaeke/ferris-reader/issues/148) |
| 🧭 | Progressive JPEG, interlaced PNG, first-frame GIF, and image `alt` fallback | [#151](https://github.com/jeroenvervaeke/ferris-reader/issues/151) |
| 🧭 | EPUB page-list, landmarks, and EPUB 2 guide navigation | [#153](https://github.com/jeroenvervaeke/ferris-reader/issues/153) |
| 🚫 | Advanced typography | Embedded fonts, complex-script shaping, kerning, bidirectional/vertical text, ruby annotations, and drop caps |
| 🚫 | Other graphics and layouts | WebP, vector SVG, animated images, MathML, and fixed-layout EPUB |
| 🚫 | Interactive or protected content | Audio/video, media overlays, scripting, remote resources, ZIP encryption/DRM, and font obfuscation |
| 🚫 | Unneeded container extremes | Multiple renditions and ZIP64 archives |

[Browse all open EPUB issues →](https://github.com/jeroenvervaeke/ferris-reader/issues?q=is%3Aissue%20state%3Aopen%20label%3Aepub)

## 🚀 Try it

Run the complete UI-flow suite:

```bash
cargo test --workspace
```

Launch the reader in your browser:

```bash
cargo run -p ferris-emulator -- --device x3
# Open http://127.0.0.1:3456/
```

Mount a host folder as the emulated SD card:

```bash
cargo run -p ferris-emulator -- --device x3 --sd ./my-library
```

Build the X3 firmware:

```bash
cd firmware
cargo build --release
```

Build the app-only image for
[CrossPoint Flash Tools](https://crosspointreader.com/#flash-tools):

```bash
just bin
# target/ferris-reader-x3.bin
```

See [firmware/README.md](firmware/README.md) for flashing, serial control, screen
captures, and on-device file management.

## 📟 Devices

Both devices use an ESP32-C3 with no PSRAM and share the same board pinout.
Their differences live in `DeviceProfile`, rather than being scattered through
the application.

| | X4 | X3 |
|---|---|---|
| Panel | SSD1677, 800×480 | UC8253, 792×528 |
| Framebuffer | 48,000 bytes | 52,272 bytes |
| Tilt sensor | — | QMI8658 |
| Fuel gauge | ADC estimate | BQ27220 |
| External RTC | — | DS3231 |

The emulator models both profiles. Current real-hardware validation and
benchmarking target the X3.

## 🧠 Architecture

The one hard rule is simple:

> **`ferris-core` never touches hardware or time.**

Input events go into a deterministic state machine; framebuffer refreshes come
out. The device firmware and desktop emulator drive that same core:

| Component | Role |
|---|---|
| `crates/ferris-hal` | `no_std` device capabilities, input, display, and storage contracts |
| `crates/ferris-core` | `no_std` application state machine, activities, book engine, pagination, and rendering |
| `crates/ferris-emulator` | Host storage, emulated panel, browser UI, snapshots, and flow-test harness |
| `crates/ferris-debug` | Host CLI for the device serial debug channel |
| `firmware/` | ESP32-C3 Embassy shell and hardware drivers; a separate Cargo workspace |

This makes a screen flow ordinary deterministic test code:

```rust
let mut emu = Emulator::new(DeviceProfile::x3());
emu.finish_boot();
emu.press(Button::Confirm);
assert_eq!(emu.activity(), "library");
```

## 🧪 Development

Host workspace:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

Firmware workspace:

```bash
cd firmware
cargo clippy -- -D warnings
cargo build --release
```

Changes to `ferris-core` behavior must also be exercised on real hardware. See
[`CLAUDE.md`](CLAUDE.md) for the required X3, serial-device, memory, and
time-to-first-restored-page workflows.

## 📚 Documentation

- [Architecture and roadmap](docs/ARCHITECTURE.md)
- [Firmware, flashing, and serial debug channel](firmware/README.md)
- [Time-to-first-restored-page benchmarking](docs/ttfr.md)
- [Benchmark schemas and recorded runs](benchmarks/ttfr/README.md)
- [Open EPUB roadmap issues](https://github.com/jeroenvervaeke/ferris-reader/issues?q=is%3Aissue%20state%3Aopen%20label%3Aepub)

## License

MIT
