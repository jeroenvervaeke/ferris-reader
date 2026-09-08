# Time to first restored page (TTFR)

Production TTFR is measured from the instant Confirm is accepted for the
selected Library book to panel completion, not to an app-state or scene change.
The direct engine benchmark starts at the equivalent direct-open boundary and
deliberately excludes Library state and user display policy:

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
`/pg30155-images.epub`. The standard X3/default-font encoded restore position
is:

```text
9223372127049092105.0
```

That is page 180 of 397 in this fixture: spine section 21, local cache offset
3,081. It is near the middle of the book (45%) and contains both prose and one
image. The host regression proves TTFR-readable reaches it while that image is
still a placeholder, then TTFR-complete reaches it with the image present.

On a dedicated test card (or after backing up `/ferris/progress.txt`), install
the fixture and a bookmark stamped for the current block-cache format. The
current format is 14, so this concrete seed is:

```bash
cargo run -p ferris-debug -- --port /dev/ttyACM1 put \
  testdata/books/pg30155-images.epub /pg30155-images.epub

bookmark=$(mktemp)
printf '%s\n' '9223372127049092105.0@14 /pg30155-images.epub' > "$bookmark"
cargo run -p ferris-debug -- --port /dev/ttyACM1 put \
  "$bookmark" /ferris/progress.txt
rm "$bookmark"
```

An unstamped or older-format bookmark still restores safely, but uses the
canonical-section fallback and is not valid for the standard production TTFR
target. To restamp an existing bookmark without hand-editing it, select the
fixture in Library, enter it once, then leave with Back. Firmware rewrites the
saved line with the running format (currently `@14`). Repeat this after a future
`CACHE_FORMAT` bump; do not copy the literal 14 forward.

## Direct engine path

The wrapper defaults to `--path direct`. It sends `benchmark <cache-mode>
<position> <path>` over serial, opens directly from any screen, applies fixed
large-font/grayscale/no-text-antialias/portrait settings and a session-only
cache override, then restores the user's in-memory state. No Library setup or
saved bookmark is used:

```bash
scripts/benchmark-ttfr.sh --cache disabled
scripts/benchmark-ttfr.sh --cache enabled
```

Every direct open requests a non-counting Fast differential, so the periodic
ghost-clearing policy cannot promote it to Full. The host rejects the series if
any measured Half or Full base refresh occurs. Necessary Fast and grayscale
presentation time remains included: TTFR ends at settled panel pixels.

`--cache disabled` forces a rebuild on every measured direct open. Before an
enabled series, warm the book outside timing and wait until serial `status`
reports `build=no`; every enabled sample must report
`cache_ready_at_start=true`.

## Production Library path

Production mode sends the existing device-side `ttfr` command, which injects
the same logical Confirm action used by Library and leaves normal UI refresh
policy intact:

```bash
scripts/benchmark-ttfr.sh --path production --cache disabled
scripts/benchmark-ttfr.sh --path production --cache enabled
```

Before each series:

1. Leave `/pg30155-images.epub` selected in Library with the exact encoded
   position above saved and stamped by the running `CACHE_FORMAT`.
2. Set the live font size, image tones, text-antialias, rotation, and Settings
   -> Disable cache state. In production mode `--cache` is an assertion; it
   does not override the device setting.
3. For enabled mode, finish the warm-up with `status` showing `build=no`, then
   return to Library before starting the series.

The `--book` and `--position` values remain fixture metadata and expectations;
they do not select or reposition the production UI. For every run the host
checks the opened path and resolved position against them, requires the
current-format `fast-fragment` target mode, checks the reported cache mode,
requires display settings to be present and stable across the series, and
requires a normal base refresh. Cold runs must include a Full refresh; a
cache-ready warm run may use the normal counting Fast refresh (including its
periodic Full escalation). It then dispatches logical
Back (independent of physical-button remapping), waits for cleanup, and starts
the next run from Library.

Production records store the live display settings. The standard fixture's
encoded position, spine section, and local offset remain meaningful at any
setting, but page number and page count depend on layout. Consequently
`fixture.resume.page` and `page_count` are `null` when production uses a font
size or rotation other than the direct benchmark defaults.

## Records and comparison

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

Keep measurement paths and cache modes equal when checking a regression.
Existing v1 records without the new path/settings fields remain schema-valid
and retain their historical Fast-only direct-path meaning. Accordingly,
"production record" in the dated sections below means an uninstrumented
firmware record, not the newly named production Library path, unless stated
otherwise.

Set `FERRIS_PORT` or `FERRIS_TTFR_RUNS` to change either default without
positional arguments; `FERRIS_TTFR_BOOK` and `FERRIS_TTFR_POSITION` override
the fixture metadata. Pass `--raw` directly to `ferris-debug` when the wire
records are useful. This example is direct because it supplies a book and
omits `--production-path`:

```bash
cargo run -p ferris-debug -- --raw --port /dev/ttyACM1 \
  --expect-cache disabled --book /pg30155-images.epub \
  --position 9223372127049092105.0 ttfr 5
```

Example wire records:

```text
[TTFR] readable ms=... images=1 missing=1 sd_r=...ms/...B sd_w=...ms/...B sd_m=...ms
[TTFR] phases open=...ms target=...ms images=...ms present=...ms refresh_fast=... refresh_half=... refresh_full=... cache_ready=...
[TTFR] complete ms=... images=1 missing=0 sd_r=...ms/...B sd_w=...ms/...B sd_m=...ms
```

## Fixed-memory bottleneck profiling

For function-level bottlenecks, flash a special build and use the profile
wrapper:

```bash
(cd firmware && cargo build --release --features bench-profile)
./scripts/provision-reader.sh /dev/ttyACM1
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
[disabled-cache](../benchmarks/ttfr/profiles/2026-07-22T105710Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/profiles/2026-07-22T110349Z-xteink-x3-pg30155-images-cache-enabled.json)
records. The fixed table is 596 bytes on this build. Median self-time totals
identify these bottlenecks:

| Mode | Stage | Median self time | What it says |
| --- | --- | ---: | --- |
| Disabled | `sd.write_file` | 723 ms | Cache/image writes are the largest single wall-time bucket. |
| Disabled | `sd.read_file` + `sd.read_at` | 847 ms | Input I/O is collectively larger still. |
| Disabled | `build.poll` | 506 ms | XHTML/inflate/build CPU outside its nested stages. |
| Disabled | `image.step` | 377 ms | Visible image decode CPU. |
| Disabled | `render.execute` | 335 ms | Framebuffer drawing, excluding panel BUSY time. |
| Enabled | `sd.metadata` | 2,506 ms | The 2,600 ms inclusive `pagemap.load` is overwhelmingly FAT metadata walking. |

These aggregates also exposed that the older action-boundary SD counter reset
discarded decode-task I/O completed while the panel was busy. The counter now
folds that interval into the run; the current normal records therefore contain
the entire-run SD totals rather than the earlier partial totals.

## X3 hardware baseline

Five direct serial runs per mode on an Xteink X3 (2026-07-22) produced. The
complete raw series are the tracked
[disabled-cache](../benchmarks/ttfr/results/2026-07-22T110500Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/results/2026-07-22T110420Z-xteink-x3-pg30155-images-cache-enabled.json)
records:

| Milestone | TTFR median (range) | SD read median (range) | Read bytes | SD write median (range) | Write bytes | SD metadata median (range) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Disabled, readable | 1,895 ms (1,895–1,944) | 380 ms (378–392) | 25,200 | 272 ms (272–280) | 4,484 | 111 ms (111–140) |
| Disabled, complete | 4,521 ms (4,516–4,564) | 801 ms (800–814) | 50,436 | 681 ms (676–690) | 20,518 | 151 ms (149–179) |
| Enabled, readable/complete | 4,184 ms (4,177–4,193) | 468 ms (465–469) | 20,778 | 0 ms | 0 | 2,395 ms (2,391–2,399) |

Disabled-cache phase medians were `open` 1,011 ms, `target` 885 ms, `images`
2,624 ms, and cumulative `present` 2,309 ms. Every run used three Fast base
refreshes and zero Half/Full. The fully warmed enabled cache (`build=no` after
39/39 sections) needed one Fast base refresh and 1,290 ms cumulative present;
its 4,184 ms median is dominated by 2,395 ms of FAT metadata walking. Every
disabled readable sample had one missing image and every complete sample had
none. Forced builds invalidate an existing pixel file when its image reference
is resolved, so later runs cannot display the previous run's image while its
replacement decode is pending.

### Production-path benchmark and cold-open coalescing (#205/#206)

A clean X3 build at commit `c3c755462e7bc9eb4603954f274841e4fe6e06f1`
(`working_tree_dirty=false`, tree fingerprint `bd94d831540453d3`) produced five
runs in each path/cache mode. The new direct
[cold](../benchmarks/ttfr/results/2026-07-31-c3c7554-x3-direct-cache-disabled.json)
and
[warm](../benchmarks/ttfr/results/2026-07-31-c3c7554-x3-direct-cache-enabled.json)
records compare with the latest like-for-like direct
[cold control](../benchmarks/ttfr/results/2026-07-29T224544Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[warm control](../benchmarks/ttfr/results/2026-07-29T230225Z-xteink-x3-pg30155-images-cache-enabled.json):

| Direct complete TTFR | Control | `c3c7554` | Change |
| --- | ---: | ---: | ---: |
| Cache disabled | 4,519 ms | 4,529 ms | +10 ms (+0.2%) |
| Cache enabled | 1,881 ms | 1,882 ms | +1 ms (+0.1%) |

Those deltas are not a material direct-path regression. The separately recorded
production path measured:

| Production record | Readable median | Complete median | Base refreshes per run | Missing images |
| --- | ---: | ---: | --- | --- |
| [Cache disabled](../benchmarks/ttfr/results/2026-07-31-c3c7554-x3-production-cache-disabled.json) | 1,610 ms | 6,464 ms | 1 Fast + 1 Full | 1 readable → 0 complete |
| [Cache enabled](../benchmarks/ttfr/results/2026-07-31-c3c7554-x3-production-cache-enabled.json) | 4,292 ms | 4,292 ms | 1 Full | 0 readable/complete |

For cold production opens, `target=0` and the first measured presentation was
already readable: the presentation grace coalesced the transient restore-progress frame,
so no progress-only base presentation was counted. The cold path consisted of
a readable Fast frame followed by the normal complete Full frame. Warm
production opens landed readable and complete together in their single normal
Full refresh.

The serial fixture/settings checks, framebuffer observations, refresh counts,
and completed Full BUSY waits verify the measured path, but they do not replace
a human-eye inspection of the physical glass. Visual cleanliness and residual
ghosting therefore remain an explicit release check.

### Page-map metadata optimization

Page-map v5 replaces the warm-open validation that statted every decoded
section with explicit invalidation before cache rebuilds and a self-checksum in
the map file. Replacement removes the old map before writing the new one, so
interrupted, corrupt, missing, and stale maps remain rejected without the
per-section metadata walk.

The final five-run production records are
[disabled-cache](../benchmarks/ttfr/results/2026-07-22T131239Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/results/2026-07-22T131747Z-xteink-x3-pg30155-images-cache-enabled.json),
with the matching final
[enabled profile](../benchmarks/ttfr/profiles/2026-07-22T131840Z-xteink-x3-pg30155-images-cache-enabled.json):

| Metric | Before | After | Change |
| --- | ---: | ---: | ---: |
| Warm TTFR readable/complete | 4,184 ms | 1,918 ms | −2,266 ms (−54.2%) |
| Warm SD metadata | 2,395 ms | 149 ms | −2,246 ms (−93.8%) |
| Profile `pagemap.load` inclusive | 2,599.607 ms | 192.444 ms | −2,407.163 ms (−92.6%) |
| Profile `sd.metadata` | 2,506.099 ms | 144.618 ms | −2,361.481 ms (−94.2%) |
| Cold TTFR readable | 1,895 ms | 2,072 ms | +177 ms (+9.3%) |
| Cold TTFR complete | 4,521 ms | 4,595 ms | +74 ms (+1.6%) |

All final production runs remained Fast-only: one refresh per warm run and
three per cold run, with zero Half/Full refreshes. Cold rebuilds now pay for
one page-map removal before mutating cache files, adding roughly 100 ms of SD
metadata time; the other cold-path deltas include run-to-run SD variance.

### Structured-record window

The paginator now decodes consecutive cache records from its existing 8 KiB
scratch fill instead of issuing one overlapping read per block (#83). The
five-run production records are
[disabled-cache](../benchmarks/ttfr/results/2026-07-22T143100Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/results/2026-07-22T143300Z-xteink-x3-pg30155-images-cache-enabled.json):

| Metric | Before | After | Change |
| --- | ---: | ---: | ---: |
| Warm TTFR readable/complete | 1,918 ms | 1,898 ms | −20 ms (−1.0%) |
| Warm SD read | 462 ms / 20,788 B | 445 ms / 16,578 B | −17 ms / −4,210 B |
| Cold TTFR readable | 2,072 ms | 2,009 ms | −63 ms (−3.0%) |
| Cold target phase | 912 ms | 879 ms | −33 ms (−3.6%) |
| Cold readable SD bytes | 25,221 B | 21,011 B | −4,210 B (−16.7%) |
| Cold TTFR complete | 4,595 ms | 4,670 ms | +75 ms (+1.6%) |

The cold-complete increase came from the later image phase (+143 ms median),
while cumulative panel time was unchanged (+2 ms). Every run remained
Fast-only: one refresh per warm run and three per cold run, with zero Half/Full.
The deterministic host shape removed four `read_at` calls and 4,207 bytes at
both restored-page milestones; the X3 model's complete-cache restore fell from
599.75 ms to 514 ms (−14.3%), and the late-single-section stress case fell
18.1%.

### Compact ZIP image index

The binary-entry index now holds 4,096 12-byte entries in a 48 KiB device
budget, below the former 2,048-entry layout's 64 KiB (#79). Entries are sorted for
binary lookup, local-header names are verified in full, and an overflow image
batch is filled by one central-directory pass. A queued pixel decode retains
the verified entry location from its dimension probe instead of looking the
name up again.

The final five-run production records are
[disabled-cache](../benchmarks/ttfr/results/2026-07-22T235000Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[enabled-cache](../benchmarks/ttfr/results/2026-07-22T235100Z-xteink-x3-pg30155-images-cache-enabled.json):

| Metric | Before | After | Change |
| --- | ---: | ---: | ---: |
| Warm TTFR readable/complete | 1,898 ms | 1,786 ms | −112 ms (−5.9%) |
| Warm SD read | 445 ms / 16,578 B | 394 ms / 15,498 B | −51 ms / −1,080 B |
| Cold TTFR readable | 2,009 ms | 2,007 ms | −2 ms (−0.1%) |
| Cold TTFR complete | 4,670 ms | 4,451 ms | −219 ms (−4.7%) |
| Cold complete SD read | 835 ms | 733 ms | −102 ms (−12.2%) |
| Cold image phase | 2,664 ms | 2,443 ms | −221 ms (−8.3%) |

All samples remained Fast-only: one refresh per warm run and three per cold
run, with zero Half/Full refreshes. The deterministic host fixture removes one
`read_at` call and 30 bytes at readable, and three calls and 127 bytes at
complete. Separate counting fixtures cover 3,259 indexed images and an
overflow batch beyond 4,096 entries; the latter reads the central directory
once, then only the requested entries' local headers.

The matching five-run
[PML Introduction chapter 004 record](../benchmarks/ttfr/results/2026-07-22T234700Z-xteink-x3-pml-intro-chapter004-cache-disabled.json)
opens a 19,451,942-byte EPUB containing 3,259 JPEG/PNG entries. Cold complete
TTFR was 12,802 ms median (12,312–13,417 ms) with 419,479 median SD-read bytes
and zero missing images; all samples used only Fast refreshes. Total archive
traffic therefore stayed below 0.42 MB rather than paying the old estimated
37 MB of repeated central-directory scans for this corpus. The case-variant
device path resolves to the same size-verified FAT file while isolating the
series from its pre-existing cache tree.

### Persisted image manifest

Issue #80 replaces one `.fim` completeness probe per unique image with a
checksummed book manifest. Only completed pixel files are appended; interrupted
or corrupt manifests fall back to rebuilding. Forced-cache runs keep the
manifest memory-only and mark their existing progress record as unsafe for a
later normal open, avoiding new I/O in the cold benchmark path.

The image-heavy X3 comparison uses separate fresh case-variant cache keys and
five cache-enabled direct opens. The first run seeds a partial cache; each
following run reopens exactly that interrupted state. Raw
[base](../benchmarks/ttfr/results/2026-07-23T084800Z-xteink-x3-pml-intro-chapter004-cache-enabled-partial-base.json)
and
[candidate](../benchmarks/ttfr/results/2026-07-23T085900Z-xteink-x3-pml-intro-chapter004-cache-enabled-partial-candidate.json)
records include all five samples:

| Metric | Before | After | Change |
| --- | ---: | ---: | ---: |
| TTFR readable/complete | 12,973 ms | 8,717 ms | −4,256 ms (−32.8%) |
| Target phase | 10,017 ms | 5,499 ms | −4,518 ms (−45.1%) |
| SD read time | 6,557 ms | 2,794 ms | −3,763 ms (−57.4%) |

The paired standard-book forced-cache
[base](../benchmarks/ttfr/results/2026-07-23T085200Z-xteink-x3-pg30155-images-cache-disabled-base-control.json)
and
[candidate](../benchmarks/ttfr/results/2026-07-23T085800Z-xteink-x3-pg30155-images-cache-disabled-candidate.json)
controls stayed within run noise: readable moved from 2,006 to 2,018 ms
(+0.6%), while complete moved from 4,611 to 4,579 ms (−0.7%). The deterministic
2,050-image host target's X3 model improved 9.1%; the ordinary complete-cache
restore was unchanged.

### Fallible EPUB image paths

Issue #73 resolves each image href in one fallibly allocated final buffer,
removing the short-lived base, decoded href, segment vector, and joined path.
The candidate's five-run
[cold](../benchmarks/ttfr/results/2026-07-23T190044Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[warm](../benchmarks/ttfr/results/2026-07-23T190548Z-xteink-x3-pg30155-images-cache-enabled.json)
records retained the expected image boundary and used only Fast refreshes.

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,018 ms | 2,011 ms | −7 ms (−0.3%) |
| Cold TTFR complete | 4,579 ms | 4,574 ms | −5 ms (−0.1%) |
| Warm TTFR readable/complete | 1,846 ms | 1,862 ms | +16 ms (+0.9%) |

The cold control is the immediately preceding current-tree standard record.
The warm
[master control](../benchmarks/ttfr/results/2026-07-23T185501Z-xteink-x3-pg30155-images-cache-enabled.json)
was reflashed and measured against the same complete cache. Warm restore never
executes image-path resolution; its 16 ms difference came with 18 ms more SD
read time while cumulative panel time was 9 ms lower. No measured path showed
a material timing regression.

### Fallible decoder and coroutine boxes

Issue #69 replaces byte-buffer probes followed by infallible box allocations
with final-layout fallible allocations for Inflate, image builds, coroutine
slots, and coroutine futures. The X3 completed a full 39-section build through
the fragmented-heap trough with no retry or decode error.

The exact-master
[cold control](../benchmarks/ttfr/results/2026-07-23T195245Z-xteink-x3-pg30155-images-cache-disabled-base.json)
and final
[cold candidate](../benchmarks/ttfr/results/2026-07-23T200454Z-xteink-x3-pg30155-images-cache-disabled.json)
used five Fast-only samples:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| TTFR readable | 2,015 ms | 2,024 ms | +9 ms (+0.4%) |
| TTFR complete | 4,614 ms | 4,546 ms | −68 ms (−1.5%) |
| Present (cumulative) | 2,304 ms | 2,311 ms | +7 ms (+0.3%) |

The five-run
[warm candidate](../benchmarks/ttfr/results/2026-07-23T200437Z-xteink-x3-pg30155-images-cache-enabled.json)
was 1,880 ms, 18 ms (+1.0%) above the preceding current-device warm record;
cumulative panel time was unchanged at 1,293 ms. No measured path showed a
material timing regression.

### Reused progress autosave state

Issue #74 keeps one compact serialized progress model for the reader session
instead of rebuilding owned paths and a second output string on every save.
The X3 page-turn check persisted the bookmark in one 55 ms background slice
with heap free unchanged at 93,776 bytes; the original progress file was then
restored byte-for-byte.

Five-run production
[cold](../benchmarks/ttfr/results/2026-07-23T203036Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[warm](../benchmarks/ttfr/results/2026-07-23T202814Z-xteink-x3-pg30155-images-cache-enabled.json)
records compare with the immediately preceding current-device controls:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,024 ms | 1,976 ms | −48 ms (−2.4%) |
| Cold TTFR complete | 4,546 ms | 4,611 ms | +65 ms (+1.4%) |
| Cold open | 1,141 ms | 1,103 ms | −38 ms (−3.3%) |
| Warm TTFR readable/complete | 1,880 ms | 1,873 ms | −7 ms (−0.4%) |
| Present (cumulative) | 2,311 ms | 2,300 ms | −11 ms (−0.5%) |

The cold-complete difference came with 60 ms and 3,276 bytes of additional
background SD writes crossing the completion boundary; SD reads, metadata,
panel time, open, target, readable TTFR, and the fully warmed path were
unchanged or faster. Every sample remained Fast-only with zero Half/Full
refreshes. The host peak-heap guard measured 162,960 bytes against its
171,000-byte decode budget.

### Fallible nested parser strings

Issue #75 makes OPF manifest, spine, stylesheet, metadata, and CSS selector
string growth fallible. Allocation refusal now stops parsing as a recoverable
out-of-memory error without invalidating entries already collected. The X3
also completed a normal 39-section background decode with no retry or decode
error.

The clean candidate and exact-master same-device controls each use five
Fast-only samples:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,023 ms | 2,024 ms | +1 ms (+0.0%) |
| Cold TTFR complete | 4,601 ms | 4,690 ms | +89 ms (+1.9%) |
| Warm TTFR readable/complete | 1,873 ms | 1,917 ms | +44 ms (+2.3%) |
| Cold present (cumulative) | 2,304 ms | 2,306 ms | +2 ms (+0.1%) |

The
[cold master](../benchmarks/ttfr/results/2026-07-23T212300Z-xteink-x3-pg30155-images-cache-disabled-issue75-base-rerun.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-23T211700Z-xteink-x3-pg30155-images-cache-disabled-issue75-candidate.json),
[warm master](../benchmarks/ttfr/results/2026-07-23T212200Z-xteink-x3-pg30155-images-cache-enabled-issue75-base-rerun.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-23T212042Z-xteink-x3-pg30155-images-cache-enabled-issue75-candidate.json)
have identical I/O byte counts within each cache mode. Cold readable was
unchanged; the complete-only difference came with 81 ms more aggregate SD
wall time. The warm path does not execute the changed parser, and its 44 ms
difference is exactly 33 ms more SD-read plus 11 ms more FAT-metadata time.
Cumulative panel time moved only 2 ms in both modes, with zero Half/Full
refreshes. The records therefore show no I/O-shape, panel, or material parser
timing regression.

### Shared book-wide emphasis

Issue #76 shares the immutable external-stylesheet emphasis map instead of
deep-cloning every owned rule name at each spine section. Section-local
`<style>` rules remain in a separate overlay. The X3 completed the normal
39-section warm-up with no retry or decode error.

The five-run
[cold](../benchmarks/ttfr/results/2026-07-23T220018Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[warm](../benchmarks/ttfr/results/2026-07-23T220003Z-xteink-x3-pg30155-images-cache-enabled.json)
candidate records compare against issue #75's candidate records, which are the
current-master firmware:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,024 ms | 1,990 ms | −34 ms (−1.7%) |
| Cold TTFR complete | 4,690 ms | 4,617 ms | −73 ms (−1.6%) |
| Warm TTFR readable/complete | 1,917 ms | 1,897 ms | −20 ms (−1.0%) |
| Cold present (cumulative) | 2,306 ms | 2,305 ms | −1 ms (<0.1%) |

Every sample remained Fast-only with zero Half/Full refreshes. The unchanged
I/O byte counts and panel time, plus slightly lower medians in both cache
modes, show no device-performance regression.

### Reused page-image ID scratch

Issue #77 keeps the visible page's bounded image-ID list in the reader box
instead of constructing and dropping a heap vector on every background decode
slice. The allocation regression drove 20 repeated image-bearing syncs against
an otherwise identical text-only control and measured no additional
allocations or deallocations. The host peak-heap guard measured 163,392 bytes
against its 171,000-byte decode budget.

The clean candidate and exact-master same-device controls each use five
Fast-only samples:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,038 ms | 2,036 ms | −2 ms (−0.1%) |
| Cold TTFR complete | 4,543 ms | 4,529 ms | −14 ms (−0.3%) |
| Warm TTFR readable/complete | 1,897 ms | 1,891 ms | −6 ms (−0.3%) |
| Cold present (cumulative) | 2,304 ms | 2,298 ms | −6 ms (−0.3%) |

The
[cold master](../benchmarks/ttfr/results/2026-07-24T081300Z-xteink-x3-pg30155-images-cache-disabled-issue77-base.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-24T080812Z-xteink-x3-pg30155-images-cache-disabled.json),
[warm master](../benchmarks/ttfr/results/2026-07-24T081700Z-xteink-x3-pg30155-images-cache-enabled-issue77-base.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-24T081144Z-xteink-x3-pg30155-images-cache-enabled.json)
have identical I/O byte counts within each cache mode. Every sample completed
with the visible image present and zero Half/Full refreshes, so neither the
page flow nor device performance regressed.

### Bounded UI text truncation allocations

Issue #68 measures the final UTF-8 prefix or suffix before constructing an
ellipsis. Borrowed truncated text makes one fallible exact allocation, owned
labels reuse their existing buffer, and allocation refusal falls back to the
already-fitting borrowed fragment.

The allocation regression measured one allocation for each borrowed
truncation helper and zero new allocations for an owned label. Long ASCII and
multibyte inputs, plus refused allocations, are covered separately.

The clean candidate and exact-master same-device controls each use five
Fast-only samples:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,017 ms | 2,029 ms | +12 ms (+0.6%) |
| Cold TTFR complete | 4,670 ms | 4,614 ms | −56 ms (−1.2%) |
| Warm TTFR readable/complete | 1,883 ms | 1,894 ms | +11 ms (+0.6%) |
| Cold present (cumulative) | 2,301 ms | 2,301 ms | 0 ms |

The
[cold master](../benchmarks/ttfr/results/2026-07-24T085908Z-xteink-x3-pg30155-images-cache-disabled-issue68-base.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-24T090421Z-xteink-x3-pg30155-images-cache-disabled.json),
[warm master](../benchmarks/ttfr/results/2026-07-24T090302Z-xteink-x3-pg30155-images-cache-enabled-issue68-base.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-24T090727Z-xteink-x3-pg30155-images-cache-enabled.json)
have identical I/O byte counts within each cache mode. Every sample completed
with the visible image present and zero Half/Full refreshes; the sub-percent
timing changes are run noise, with no device-performance regression.

### Reused library listing storage

Issue #78 retains one high-water-mark entry pool across library directory
loads, including each filename's capacity. Vector and filename growth are
fallible; allocation refusal leaves a sorted, usable partial listing.

The host allocation regression forced a filename allocation failure, then
drove ten loads between two full 200-entry directories. The warmed loads
totalled 1,170 allocations and deallocations including complete UI rendering,
with a 9,038-byte peak delta against a 16,384-byte ceiling. On the X3, ten
round trips through a real SD directory grew the retained high-water mark once
by 180 bytes; five more warmed round trips left heap free unchanged at 141,260
bytes.

The clean candidate and exact-master same-device controls each use five
Fast-only samples per cache mode:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 1,985 ms | 1,991 ms | +6 ms (+0.3%) |
| Cold TTFR complete | 4,592 ms | 4,623 ms | +31 ms (+0.7%) |
| Warm TTFR readable/complete | 1,891 ms | 1,904 ms | +13 ms (+0.7%) |
| Cold present (cumulative) | 2,299 ms | 2,305 ms | +6 ms (+0.3%) |

The
[cold master](../benchmarks/ttfr/results/2026-07-24T111614Z-xteink-x3-pg30155-images-cache-disabled-issue78-base.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-24T111822Z-xteink-x3-pg30155-images-cache-disabled-issue78-candidate.json),
[warm master](../benchmarks/ttfr/results/2026-07-24T112718Z-xteink-x3-pg30155-images-cache-enabled-issue78-base.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-24T112624Z-xteink-x3-pg30155-images-cache-enabled-issue78-candidate.json)
records have identical I/O byte counts within each cache mode. Every sample
had zero Half/Full refreshes; all TTFR and panel medians stayed within 0.7%,
showing no material device-performance regression.

### Bounded UI repaint allocations

Issue #72 moves owned widget data through layout and lowers standard screens,
list rows, and home-menu rows directly instead of assembling nested vectors
and boxes. Battery, clock, and settings labels are cached when their source
state changes. All scene-vector growth remains fallible.

The isolated host allocation regression measures 32 repaints per scene, plus
32 real home-navigation repaints:

| Path | Master allocations/repaint | Candidate allocations/repaint | Candidate peak delta |
| --- | ---: | ---: | ---: |
| Home | 11 | 2 | 4,224 B |
| Library | 61 | 2 | 4,704 B |
| Recents | 29 | 2 | 4,464 B |
| Settings | 38 | 2 | 4,128 B |
| Reader | 5 | 2 | 4,128 B |
| Home navigation | 11 | 2 | 4,224 B |

Every candidate series had balanced allocations/deallocations and zero live
heap growth. The two remaining allocations are the fallibly reserved activity
widget list and final element list. The release firmware uses 279,644 bytes of
BSS and retains a 31,388-byte stack, respectively +20 and −68 bytes versus
master.

The clean candidate and same-device controls each use five Fast-only samples
per cache mode:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 2,037 ms | 2,049 ms | +12 ms (+0.6%) |
| Cold TTFR complete | 4,624 ms | 4,657 ms | +33 ms (+0.7%) |
| Warm TTFR readable/complete | 1,904 ms | 1,897 ms | −7 ms (−0.4%) |
| Cold present (cumulative) | 2,305 ms | 2,299 ms | −6 ms (−0.3%) |

The
[cold master](../benchmarks/ttfr/results/2026-07-24-issue72-base-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-24T122446Z-xteink-x3-pg30155-images-cache-disabled-issue72-candidate.json),
[same-fingerprint warm master control](../benchmarks/ttfr/results/2026-07-24T112624Z-xteink-x3-pg30155-images-cache-enabled-issue78-candidate.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-24T122821Z-xteink-x3-pg30155-images-cache-enabled-issue72-candidate.json)
all completed with zero Half/Full refreshes. The sub-percent TTFR and panel
changes show no material device-performance regression.

### Bulk XHTML prose copies

Issue #211 copies contiguous ordinary ASCII prose into the emitter's existing
bounded text buffer while retaining the character path for whitespace,
Unicode, and preformatted text. The differential regression exercises the real
chunk, cap, image, and finish protocol and produces byte-identical cache records
and image metadata; `CACHE_FORMAT` therefore remains 13.

The clean host baseline and post-review candidate measured:

| Scenario | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Standard cold readable | 720.05 µs | 690.21 µs | −4.1% |
| Standard cold complete | — | — | Statistically unchanged |
| Generated >500 KiB section, cold readable | 34.620 ms | 26.895 ms | −22.3% |
| Generated >500 KiB section, cold complete | — | — | −20.1% |

The standard full-book heap regression remained at 171,859 bytes against its
172,000-byte ceiling. The release app-partition image grew by 864 bytes.

The 2026-07-31 X3 comparison uses clean release firmware: exact master
`c3e2f89` / fingerprint `527b689834c4cc7a` against candidate `a2ffad4` /
fingerprint `587d3c453718c935`. Each cache mode has five valid production runs:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 1,989 ms | 1,975 ms | −14 ms (−0.7%) |
| Cold TTFR complete | 4,513 ms | 4,484 ms | −29 ms (−0.6%) |
| Cold target phase | 920 ms | 915 ms | −5 ms (−0.5%) |
| Cold image phase | 2,522 ms | 2,512 ms | −10 ms (−0.4%) |
| Cold present (cumulative) | 2,337 ms | 2,338 ms | +1 ms (<0.1%) |
| Cold complete SD read / write / metadata | 801 / 686 / 231 ms | 783 / 684 / 227 ms | −18 / −2 / −4 ms |
| Warm TTFR readable/complete | 1,875 ms | 1,865 ms | −10 ms (−0.5%) |

The records are the
[cold master](../benchmarks/ttfr/results/2026-07-31-issue211-base-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-31-issue211-candidate-cache-disabled.json),
[warm master](../benchmarks/ttfr/results/2026-07-31-issue211-base-cache-enabled.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-31-issue211-candidate-cache-enabled.json).
Every cold sample preserved the readable image boundary and used three Fast
refreshes; every warm sample started cache-ready and used one Fast refresh.
All 20 samples had zero Half/Full refreshes. Phases and SD timings were neutral
or faster except for the 1 ms cumulative-present difference.

During a full decode, status polling observed the same 23,188-byte heap trough
and 42,500-byte settled value on both builds, with no retry, decode error, or
out-of-memory report. Those are sampled minima at the host polling cadence, not
an instantaneous heap high-water measurement. A candidate framebuffer capture
also completed the restored-page smoke check; it does not directly observe the
glass.

The canonical hardware fixture is dominated by SD and panel time and does not
stress long ordinary text runs as strongly as the generated >500 KiB host
fixture. The sub-percent X3 improvements are therefore treated as run variance:
the device evidence establishes no performance regression, while the isolated
host stress case demonstrates the CPU gain.

### Validated text and cached glyph advances

Issues #209 and #210 validate each structured text span or table cell once per
placement and reuse bitmap-font advances from a 64-slot block-local cache.
Malformed UTF-8 remains an unreadable tail, and the cache adds no heap or
global state. Host regressions cover multibyte wrapping, inline and own-row
images, malformed records, table normalization, and exact page/resume
positions.

The 2026-07-31 X3 comparison uses immutable, clean release firmware: exact
master `c3e2f89` / fingerprint `527b689834c4cc7a` against candidate `d61c192`
/ fingerprint `01d71990c1fd92c0`. Each cache mode has five production runs:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold target phase | 1,290 ms | 911 ms | −379 ms (−29.4%) |
| Cold TTFR readable | 2,336 ms | 1,970 ms | −366 ms (−15.7%) |
| Cold TTFR complete | 4,438 ms | 4,480 ms | +42 ms (+0.9%) |
| Warm TTFR readable/complete | 1,835 ms | 1,860 ms | +25 ms (+1.4%) |
| Cold present (cumulative) | 2,329 ms | 2,338 ms | +9 ms (+0.4%) |

The production records are the
[cold master](../benchmarks/ttfr/results/2026-07-31-issue209-210-base-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-31-issue209-210-candidate-cache-disabled.json),
[warm master](../benchmarks/ttfr/results/2026-07-31-issue209-210-base-cache-enabled.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-31-issue209-210-candidate-cache-enabled.json).
Every cold sample preserved the readable image boundary and used three Fast
refreshes; every warm sample started cache-ready and used one Fast refresh.
All 20 samples had zero Half/Full refreshes.

The apparent cold `images` increase from 2,104 to 2,510 ms is a milestone
accounting shift: readable moved 366 ms earlier, so that work is now charged
after the readable boundary. Complete moved only 42 ms, while `open` and
cumulative `present` moved 11 and 9 ms respectively; the phase shift is not
evidence of 19.3% more total image work.

The controlled same-build-path release comparison is `.text`
574,360→575,082 bytes (+722), `.rodata` 620,576→620,576 (0), `.data`
4,824→4,824 (0), `.bss` 279,776→279,776 (0), and reserved `.stack`
31,072→31,072 (0). The glyph cache is 260 bytes of local automatic storage.
On the X3, nested and ordinary grid tables
rendered, and six Prev plus six Next turns traversed a giant streaming cell
with `heap_free` fixed at 94,420 bytes, ending at `build=no`, `map=false`,
`pending=false`, `retry=none`, and `last_err=none`. The firmware exposes no
direct stack high-water mark, so runtime stack headroom remains an unmeasured
residual.

### Image scaler buckets and DC-only JPEG IDCT

Issues #207 and #208 remove CPU work from image decode without adding heap
allocations or buffers:
`GrayWriter` sums the contiguous source spans described by its existing column
counts instead of dividing once per source pixel, and the JPEG decoder fills an
exactly DC-only 8×8 block from its constant sample instead of running the full
two-pass IDCT. Non-DC blocks retain the general transform. Isolated release
probes measured the scaler at 2.08–2.10× its old loop and the DC-only path at
about 40.3× the general transform; both probes compare output with the old path
on every sample.

The clean X3 comparison is exact master `c3e2f89` / firmware fingerprint
`527b689834c4cc7a` against candidate `fee1888` / fingerprint
`b7a5a20dc56ab033`, with five runs per cache mode:

| Metric | Master | Candidate | Change |
| --- | ---: | ---: | ---: |
| Cold TTFR readable | 1,937 ms | 1,938 ms | +1 ms (+0.1%) |
| Cold TTFR complete | 4,588 ms | 4,475 ms | −113 ms (−2.5%) |
| Cold image phase | 2,652 ms | 2,541 ms | −111 ms (−4.2%) |
| Warm TTFR readable/complete | 1,865 ms | 1,870 ms | +5 ms (+0.3%) |

The production records are the
[cold master](../benchmarks/ttfr/results/2026-07-31-issue207-208-base-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/results/2026-07-31-issue207-208-candidate-cache-disabled.json),
[warm master](../benchmarks/ttfr/results/2026-07-31-issue207-208-base-cache-enabled.json),
and
[warm candidate](../benchmarks/ttfr/results/2026-07-31-issue207-208-candidate-cache-enabled.json).
The corresponding fixed-memory records are the
[cold master profile](../benchmarks/ttfr/profiles/2026-07-31-issue207-208-base-cache-disabled.json),
[cold candidate profile](../benchmarks/ttfr/profiles/2026-07-31-issue207-208-candidate-cache-disabled.json),
[warm master profile](../benchmarks/ttfr/profiles/2026-07-31-issue207-208-base-cache-enabled.json),
and
[warm candidate profile](../benchmarks/ttfr/profiles/2026-07-31-issue207-208-candidate-cache-enabled.json).

The cold profile isolates the CPU result: median `image.step` self-time fell
from 381.163 ms to 237.595 ms (−37.7%), with identical median call counts for
`image.step` (9), `image.load` (10), and `image.init` (1). The candidate profile
median crossed one extra background slice (`decode.apply` 15 versus 14) and its
I/O boundary (`sd.read_at` 31 versus 29), so the uninstrumented production TTFR
is the cleaner user-facing comparison. Every profile used the same 596-byte
fixed aggregate table, a zero-byte event buffer, and zero callsite, depth, or
exit overflow.

Exact scaler bytes, DC extremes/clamping, the JPEG fixture corpus, image
allocation guards, and the 172,000-byte decode-heap ceiling all pass; the
measured host decode peak remained 171,859 bytes. Every hardware run preserved
the cold readable boundary (one visible image, one missing), completed with one
visible image and none missing, and used only Fast refreshes (three cold, one
warm; zero Half/Full). The captured candidate framebuffer hash proves that the
complete image page reached the presented framebuffer; the exact-output host
tests establish equality with the old paths. Neither is a direct observation
of pigment on the glass.

### Sans-I/O SD SPI, 40 MHz high-speed, and FAT open overhead

The X3 SD stack now separates the zero-dependency `no_std` SPI protocol state
machine into `ferris-sdspi`; the firmware shell executes its actions over async
DMA SPI. CMD6 checks and selects high-speed mode, then the bus switches from
25 MHz default speed to 40 MHz. On the ESP32-C3, SPI2 MISO input delay mode 1,
step 0 adds one APB-clock sampling delay; without it, full-card CRC validation
was unstable at 40 MHz. A 1,060,153-byte device download matched the repository
fixture byte-for-byte, and a write/read/delete round trip also passed.

The same change removes redundant seek-to-EOF/rewind operations when opening a
FAT file: `DirEntry::len` supplies the size while its file starts at offset
zero. Paired fixed-memory X3 profiles measured the following median changes:

| Profile stage | Cold change | Warm change |
| --- | ---: | ---: |
| `sd.read_file` self | −51.286 ms (−8.2%) | −27.792 ms (−10.1%) |
| `sd.read_at` self | −2.882 ms (−1.2%) | −22.357 ms (−11.6%) |
| `sd.metadata` self | −27.865 ms (−10.4%) | −18.119 ms (−11.2%) |
| `reader.open` inclusive | −36.534 ms (−5.7%) | −69.247 ms (−10.7%) |

The profile records are the
[cold baseline](../benchmarks/ttfr/profiles/2026-08-02T203142Z-xteink-x3-pg30155-images-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/profiles/2026-08-02T204215Z-xteink-x3-pg30155-images-cache-disabled.json),
[warm baseline](../benchmarks/ttfr/profiles/2026-08-02T203603Z-xteink-x3-pg30155-images-cache-enabled.json),
and
[warm candidate](../benchmarks/ttfr/profiles/2026-08-02T203834Z-xteink-x3-pg30155-images-cache-enabled.json).

Five-run production-firmware medians at 40 MHz were 2,021/4,416 ms direct
cold readable/complete, 1,900 ms direct warm, 1,609/6,341 ms production cold,
and 4,305 ms production warm. Compared with the preceding 25 MHz records,
production cold improved by 99 ms readable and 168 ms complete; warm improved
by 10 ms. Direct cold readable varied +33 ms while complete improved 104 ms.
The final records are the
[direct cold](../benchmarks/ttfr/results/2026-08-02T204441Z-xteink-x3-pg30155-images-cache-disabled.json),
[direct warm](../benchmarks/ttfr/results/2026-08-02T204946Z-xteink-x3-pg30155-images-cache-enabled.json),
[production cold](../benchmarks/ttfr/results/2026-08-02T205309Z-xteink-x3-pg30155-images-cache-disabled-production.json),
and
[production warm](../benchmarks/ttfr/results/2026-08-02T205616Z-xteink-x3-pg30155-images-cache-enabled-production.json).
All direct samples used only Fast refreshes; production samples used the
required normal Full refresh and no Half refreshes.

The clock increase therefore does not approach a 2x reader speedup: warm
production spends 3.563 s presenting the panel and about 0.72 s in all SD
operations, while FAT path walking and small fragmented transfers dominate
the storage share. It does make the SD transport faster, and removing needless
FAT operations produces the larger repeatable storage-side gain.

### FAT resume cache

The next storage change retains up to eight read-only FAT entry tokens in
fixed BSS. Reopening a known cache or state file starts at its first cluster
without walking the path again; exact-path writes and deletes invalidate the
token. The buffer adds no heap use and moving it out of the SD-init future
preserves the X3 task stack.

Against the preceding 40 MHz profiles, median `sd.read_file` self-time fell
from 573.799 to 49.862 ms cold (-91.3%) and from 247.590 to 62.381 ms warm
(-74.8%). `reader.open` inclusive time fell 25.6% cold and 35.3% warm. The
records are the
[cold baseline](../benchmarks/ttfr/profiles/2026-08-02T204215Z-xteink-x3-pg30155-images-cache-disabled.json),
[cold candidate](../benchmarks/ttfr/profiles/2026-08-02T215004Z-xteink-x3-pg30155-images-cache-disabled.json),
[warm baseline](../benchmarks/ttfr/profiles/2026-08-02T203834Z-xteink-x3-pg30155-images-cache-enabled.json),
and
[warm candidate](../benchmarks/ttfr/profiles/2026-08-02T214942Z-xteink-x3-pg30155-images-cache-enabled.json).

Five-run direct medians improved from 2,021/4,416 to 1,824/3,904 ms cold
readable/complete and from 1,900 to 1,723 ms warm. The final direct records are
[cold](../benchmarks/ttfr/results/2026-08-02T222211Z-xteink-x3-pg30155-images-cache-disabled.json)
and
[warm](../benchmarks/ttfr/results/2026-08-02T222437Z-xteink-x3-pg30155-images-cache-enabled.json).
With the normal Full panel refresh retained, production medians were 1,420/
5,770 ms cold and 4,126 ms warm:
[cold](../benchmarks/ttfr/results/2026-08-02T220342Z-xteink-x3-pg30155-images-cache-disabled-production.json)
and
[warm](../benchmarks/ttfr/results/2026-08-02T221021Z-xteink-x3-pg30155-images-cache-enabled-production.json).

The display rollback was re-verified on hardware at commit `42e92d4`. Five-run
medians were 1,815/3,878 ms direct cold, 1,713 ms direct warm, 1,421/5,773 ms
production cold, and 4,130 ms production warm. All direct runs remained
Fast-only; production used the original Full refresh and no Half refreshes.
Records: [direct cold](../benchmarks/ttfr/results/2026-08-03T102158Z-xteink-x3-pg30155-images-cache-disabled.json),
[direct warm](../benchmarks/ttfr/results/2026-08-03T103237Z-xteink-x3-pg30155-images-cache-enabled.json),
[production cold](../benchmarks/ttfr/results/2026-08-03T102941Z-xteink-x3-pg30155-images-cache-disabled-production.json),
and [production warm](../benchmarks/ttfr/results/2026-08-03T103257Z-xteink-x3-pg30155-images-cache-enabled-production.json).

### Recent Books transition latency

Opening *The Unlucky Investor's Guide to Options Trading* from Recent Books
previously spent 2,872 ms rescanning every recent book's cache before opening;
Back spent another 2,857 ms doing the same work. Reordering the already-loaded
row and refreshing only the selected book's saved progress reduced those
command times on the X3 to 53 ms and 55 ms respectively. A cold EPUB now also
queues a debounced Preparing frame instead of leaving the prior screen frozen.

A ready cache no longer forces the X3's slow Full waveform for its first page.
It uses a counting Fast refresh, so the normal every-N-pages policy still
performs periodic ghost clearing; an open that began cold remembers that fact
and retains its first-page Full refresh. Five-run controls and candidates were:

| Path | Control | Candidate |
| --- | ---: | ---: |
| Direct cold readable / complete | [1,412 / 3,556 ms](../benchmarks/ttfr/results/2026-08-11T143748Z-xteink-x3-pg30155-images-cache-disabled.json) | [1,460 / 3,655 ms](../benchmarks/ttfr/results/2026-08-11T152249Z-xteink-x3-pg30155-images-cache-disabled.json) |
| Direct warm | [1,738 ms](../benchmarks/ttfr/results/2026-08-11T144455Z-xteink-x3-pg30155-images-cache-enabled.json) | [1,734 ms](../benchmarks/ttfr/results/2026-08-11T152217Z-xteink-x3-pg30155-images-cache-enabled.json) |
| Production cold readable / complete | [1,976 / 5,872 ms](../benchmarks/ttfr/results/2026-08-11T145056Z-xteink-x3-pg30155-images-cache-disabled-production.json) | [1,981 / 5,868 ms](../benchmarks/ttfr/results/2026-08-11T152535Z-xteink-x3-pg30155-images-cache-disabled-production.json) |
| Production warm | [4,181 ms](../benchmarks/ttfr/results/2026-08-11T145611Z-xteink-x3-pg30155-images-cache-enabled-production.json) | [1,206 ms](../benchmarks/ttfr/results/2026-08-11T151631Z-xteink-x3-pg30155-images-cache-enabled-production.json) |

The production warm control used Large/grayscale and the candidate used the
reported Medium/B&W-small user settings. Their storage work remained within
6 ms while cumulative panel time fell from 3,557 ms to 584 ms, matching the
waveform-policy change. Four candidate samples were 1,159–1,219 ms Fast opens;
the fifth was the expected periodic Full cleanup at 3,456 ms.

### Compile-time lowering review

The review branch moved the font header parse, the tone/ink lowering, the
per-pass level tables, and the profiler's stage vocabulary to compile time, and
hoisted loop-invariant work out of the PNG/GIF/dither and panel plane-push
loops. TTFR is storage-bound, so the expected result was neutrality; a same-day
five-run A/B on the X3 (master `c22fc80` control, branch `701d689` candidate,
same card and fixture) confirmed it:

| Path | Control | Candidate |
| --- | ---: | ---: |
| Direct cold readable / complete | [1,379 / 3,126 ms](../benchmarks/ttfr/results/2026-09-02T122740Z-xteink-x3-pg30155-images-cache-disabled.json) | [1,377 / 3,114 ms](../benchmarks/ttfr/results/2026-09-02T120328Z-xteink-x3-pg30155-images-cache-disabled.json) |
| Direct warm | [1,552 ms](../benchmarks/ttfr/results/2026-09-02T122731Z-xteink-x3-pg30155-images-cache-enabled.json) | [1,542 ms](../benchmarks/ttfr/results/2026-09-02T121306Z-xteink-x3-pg30155-images-cache-enabled.json) |

Storage work matched within 4 ms per phase. The production path was recorded
for the candidate only, under the reported Medium/B&W-small/smoothing-on user
settings: cold [1,758 / 4,687 ms](../benchmarks/ttfr/results/2026-09-02T123148Z-xteink-x3-pg30155-images-cache-disabled-production.json)
and warm [985 ms](../benchmarks/ttfr/results/2026-09-02T121049Z-xteink-x3-pg30155-images-cache-enabled-production.json).
Their gap to the 2026-08-11 production candidates above includes the panel
optimizations merged since, so it is not attributable to this branch.

The matching profiles ([cold](../benchmarks/ttfr/profiles/2026-09-02T122116Z-xteink-x3-pg30155-images-cache-disabled.json),
[warm](../benchmarks/ttfr/profiles/2026-09-02T122440Z-xteink-x3-pg30155-images-cache-enabled.json))
are the first taken with the aggregate table in RTC fast RAM; the report still
shows `ram_bytes=596 capacity=24`, and `sd.write_at` is aggregated again (its
name had been missing from the old string table). No profile control exists
for master because its `bench-profile` image no longer fits the stack budget.

Two operational notes from this series. With Pre-decode books on and Disable
cache off, the boot-time pre-decode pass holds the decoder busy for about two
minutes after a flash, and every benchmark command is refused with `reader
cleanup pending` until it drains. And the production `ttfr` command confirms
whatever Library row is selected — leave the fixture highlighted, or the run
waits forever inside a directory.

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
