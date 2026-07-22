# Time to first restored page (TTFR)

TTFR is measured from the instant Confirm is accepted for the selected Library
book to panel completion, not to an app-state or scene change:

- **TTFR-readable** ends after the restored page's reading-face text has been
  pushed and the panel BUSY wait has returned.
- **TTFR-complete** ends after the same page has no missing visible image
  pixels and that presentation's BUSY wait has returned.

The firmware also reports cumulative SD read, write, and metadata time/bytes.
Its phase line groups the run into `open` (archive/central directory,
container, OPF and CSS open plus the first present), `target` (target-section
read/inflate, cache writes, layout and readable present), `images` (visible
image probe/decode/cache and completion present), and `present` (all
framebuffer/render/panel calls, included in the preceding wall-clock phases).

## Standard fixture and bookmark

Use `testdata/books/pg30155-images.epub` at the device path
`/pg30155-images.epub`. The standard X3/default-font bookmark is:

```text
9223372127049092105.0 /pg30155-images.epub
```

That is page 180 of 397 in this fixture: spine section 21, local cache offset
3,081. It is near the middle of the book (45%) and contains both prose and one
image. The host regression proves TTFR-readable reaches it while that image is
still a placeholder, then TTFR-complete reaches it with the image present.

On a dedicated test card (or after backing up `/ferris/progress.txt`), install
the fixture and bookmark:

```bash
cargo run -p ferris-debug -- --port /dev/ttyACM1 put \
  testdata/books/pg30155-images.epub /pg30155-images.epub

bookmark=$(mktemp)
printf '%s\n' '9223372127049092105.0 /pg30155-images.epub' > "$bookmark"
cargo run -p ferris-debug -- --port /dev/ttyACM1 put \
  "$bookmark" /ferris/progress.txt
rm "$bookmark"
```

No UI setup is required. The wrapper sends `benchmark <cache-mode> <path>` over
serial, which opens the book directly from any screen, applies a session-only
cache override, and restores the user's in-memory setting after the series:

```bash
scripts/benchmark-ttfr.sh --cache disabled
```

The optional arguments are serial port and run count, for example
`scripts/benchmark-ttfr.sh /dev/ttyACM0 10`. The script prints a Markdown
report and writes the raw runs plus derived summaries to a timestamped file in
`benchmarks/ttfr/results/`. Records use the versioned
`ferris-reader.ttfr.v1` format defined by
`benchmarks/ttfr/schema-v1.json`; existing records are never overwritten.
Use `--record FILE` or `FERRIS_TTFR_RECORD` for a specific output path.

Compare two stored series without scraping their formatted output:

```bash
scripts/compare-ttfr.py benchmarks/ttfr/results/base.json \
  benchmarks/ttfr/results/candidate.json
```

Set `FERRIS_PORT` or `FERRIS_TTFR_RUNS` to change either default without
positional arguments; `FERRIS_TTFR_BOOK` overrides the default
`/pg30155-images.epub` path.

Each measured open requests a non-counting Fast differential, so the periodic
ghost-clearing policy cannot promote it to Full. The device reports every base
refresh, and the host rejects the series if any measured Half or Full occurs.
Necessary Fast and grayscale presentation time remains included: TTFR ends at
settled panel pixels, so removing all panel time would no longer measure TTFR.

For the enabled-cache comparison, first open once with cache enabled and wait
until `status` reports `build=no`; that warm-up is outside the timed series.
Then run `scripts/benchmark-ttfr.sh --cache enabled`. Pass `--raw` directly to
`ferris-debug` when the underlying wire records are useful:

```bash
cargo run -p ferris-debug -- --raw --port /dev/ttyACM1 \
  --expect-cache disabled --book /pg30155-images.epub ttfr 5
```

Example wire records:

```text
[TTFR] readable ms=... images=1 missing=1 sd_r=...ms/...B sd_w=...ms/...B sd_m=...ms
[TTFR] phases open=...ms target=...ms images=...ms present=...ms refresh_fast=... refresh_half=0 refresh_full=0 cache_ready=...
[TTFR] complete ms=... images=1 missing=0 sd_r=...ms/...B sd_w=...ms/...B sd_m=...ms
```

## Fixed-memory bottleneck profiling

For function-level bottlenecks, flash a special build and use the profile
wrapper:

```bash
cd firmware
cargo espflash flash --release --features bench-profile
cd ..
scripts/profile-ttfr.sh --cache disabled
scripts/profile-ttfr.sh --cache enabled
```

This build adds selected RAII spans around open, resume, pagination, decode,
image, scene, and render work, plus explicit wall-clock timing around SD
operations. The collector does not buffer events or dynamic labels. It updates
a fixed table as each span closes, storing calls, inclusive time, self time,
minimum, and maximum. Its exact aggregate-table RAM size, stage capacity, and
nesting depth are emitted by the device and persisted in the record; the event
buffer is always 0 bytes. Stage counters saturate instead of wrapping, and the
host rejects callsite/depth overflow or mismatched span exits.

The host prints a Markdown hotspot table sorted by median self time and writes
all raw runs to `benchmarks/ttfr/profiles/` using
`ferris-reader.ttfr-profile.v1` (`profile-schema-v1.json`). Instrumentation
changes timing, so a profile-enabled device cannot write the normal
`ferris-reader.ttfr.v1` format. Compare profiles with:

```bash
scripts/compare-ttfr-profiles.py benchmarks/ttfr/profiles/base.json \
  benchmarks/ttfr/profiles/candidate.json
```

Production firmware leaves `bench-profile` disabled, so the scope macro
expands to nothing and the fixed collector is not linked. Inclusive stage
totals overlap by design and must not be added; self time removes nested
synchronous stages. Awaited SD entries are wall time, while CPU entries measure
only synchronous execution.

The first five-run X3 profiles are the tracked
[disabled-cache](../benchmarks/ttfr/profiles/2026-07-22T090543Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/profiles/2026-07-22T090708Z-xteink-x3-pg30155-images-cache-enabled.json)
records. The fixed table is 596 bytes on this build. Median self-time totals
identify these bottlenecks:

| Mode | Stage | Median self time | What it says |
| --- | --- | ---: | --- |
| Disabled | `sd.write_file` | 640 ms | Cache/image writes are the largest single wall-time bucket. |
| Disabled | `sd.read_file` + `sd.read_at` | 769 ms | Input I/O is collectively larger still. |
| Disabled | `build.poll` | 388 ms | XHTML/inflate/build CPU outside its nested stages. |
| Disabled | `image.step` | 388 ms | Visible image decode CPU. |
| Disabled | `render.execute` | 222 ms | Framebuffer drawing, excluding panel BUSY time. |
| Enabled | `sd.metadata` | 2,244 ms | The 2,329 ms inclusive `pagemap.load` is overwhelmingly FAT metadata walking. |

These aggregates also exposed that the older action-boundary SD counter reset
discarded decode-task I/O completed while the panel was busy. The counter now
folds that interval into the run; the current normal records therefore contain
the entire-run SD totals rather than the earlier partial totals.

## X3 hardware baseline

Five direct serial runs per mode on an Xteink X3 (2026-07-22) produced. The
complete raw series are the tracked
[disabled-cache](../benchmarks/ttfr/results/2026-07-22T090909Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/results/2026-07-22T091028Z-xteink-x3-pg30155-images-cache-enabled.json)
records:

| Milestone | TTFR median (range) | SD read median (range) | Read bytes | SD write median (range) | Write bytes | SD metadata median (range) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Disabled, readable | 1,937 ms (1,931–1,988) | 397 ms (397–414) | 25,043 | 285 ms (280–291) | 4,484 | 116 ms (115–145) |
| Disabled, complete | 3,871 ms (3,762–3,878) | 838 ms (838–844) | 50,279 (48,152–50,279) | 696 ms (567–702) | 20,518 (17,244–20,518) | 157 ms (156–186) |
| Enabled, readable/complete | 3,580 ms (3,577–3,583) | 488 ms (488–490) | 20,621 | 0 ms | 0 | 2,480 ms (2,478–2,482) |

Disabled-cache phase medians were `open` 1,035 ms, `target` 901 ms, `images`
1,939 ms, and cumulative `present` 1,595 ms. Every run used three Fast base
refreshes and zero Half/Full. The fully warmed enabled cache (`build=no` after
39/39 sections) needed one Fast base refresh and 571 ms cumulative present;
its 3,580 ms median is dominated by 2,480 ms of FAT metadata walking. Every
disabled readable sample had one missing image and every complete sample had
none. Forced builds invalidate an existing pixel file when its image reference
is resolved, so later runs cannot display the previous run's image while its
replacement decode is pending.

## Deterministic host benchmark

Run:

```bash
cargo bench -p ferris-emulator --bench decode
cargo test -p ferris-emulator --test ttfr_flow
```

Criterion reports both host CPU time and `x3_sd_model`, a no-sleep latency
model derived from exact operation/byte counts plus the emulated X3 panel-busy
times. `ttfr_flow` pins the actual call and byte shape so an archive scan,
metadata walk, cache-write, or image-probe regression fails deterministically.
The same Criterion target also carries a generated, DEFLATEd single XHTML
section over 500 KiB, with visible images and a restore target 400 KiB into its
cache, covering the late-in-section stress case separately from the real-book
corpus. Additional scenarios pin stale tagged-bookmark fallback and a visible
image lookup at the end of an archive containing 2,050 images.

Initial model baseline (2026-07-21, commit parent `7367eae`; the model values
are deterministic rather than machine-dependent):

| Scenario | X3 SD + panel model |
| --- | ---: |
| Fresh cold → first visible content | 1,811.00 ms |
| Cold mid-book restore → readable | 841.50 ms |
| Cold mid-book restore → complete | 1,377.75 ms |
| Complete-cache mid-book restore → complete | 599.75 ms |

The cold mid-book storage baseline is:

| Milestone | Reads | Read bytes | Writes | Write bytes | Metadata calls | Modelled storage |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Readable | 37 | 25,043 | 5 | 4,505 | 8 | 91.50 ms |
| Complete | 52 | 44,676 | 6 | 9,911 | 17 | 147.75 ms |

Here `Reads` combines `read_file` and `read_at`; metadata calls combine `len`
and `create_dir` for this scenario. The full per-operation snapshot lives in
`crates/ferris-emulator/tests/ttfr_flow.rs`.
