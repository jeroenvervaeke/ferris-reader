# TTFR benchmark records

Each file in `results/` is one five-or-more-run hardware series encoded as
`ferris-reader.ttfr.v1`. `schema-v1.json` is the normative JSON Schema. Records
contain every raw run as well as derived median/min/max summaries, so future
tools do not have to scrape terminal output.

Create a timestamped record with:

```bash
scripts/benchmark-ttfr.sh --cache disabled
scripts/benchmark-ttfr.sh --cache enabled
```

This defaults to the **direct** engine path: explicit book/position, fixed
large-font/grayscale/portrait settings, a forced cache mode, and Fast-only base
refreshes. It runs from any screen and does not persist benchmark progress or
settings. A cache-enabled series is accepted only when the complete cache was
ready at the start of every measured run.

Record the real Library path separately:

```bash
scripts/benchmark-ttfr.sh --path production --cache disabled
scripts/benchmark-ttfr.sh --path production --cache enabled
```

Production mode uses the selected Library book, saved position, live display
settings, live Disable cache setting, and normal UI refresh policy. A cold open
uses Full for its first readable page; a ready warm open uses counting Fast and
remains subject to periodic Full escalation. Before
running, leave the standard fixture selected in Library with position
`9223372127049092105.0` stamped by the running `CACHE_FORMAT`. A legacy
unstamped bookmark is not sufficient: enter the book and leave it with Back to
restamp it (currently `@14`). For enabled mode, also finish the warm-up before
returning to Library.

Here `--book`, `--position`, and `--cache` are expectations, not production UI
overrides. The host checks the opened path/position and current-format target
mode, cache mode, stable reported settings, and required base refresh
(including Full on cold runs), then
uses logical Back and waits for reader cleanup between samples. Non-default
font size or rotation makes the record's layout-dependent `page` and
`page_count` fields `null`; its encoded position remains authoritative.

Both paths verify the standard book's device size against the repository copy.
Source metadata is stamped into the flashed firmware, not inferred from the
host checkout.
Override the output path with `--record FILE` or
`FERRIS_TTFR_RECORD`; existing files are never overwritten.

Compare any two records with:

```bash
scripts/compare-ttfr.py benchmarks/ttfr/results/base.json \
  benchmarks/ttfr/results/candidate.json
```

The comparison's delta is always candidate minus base. Keep measurement paths
and cache modes equal when checking a regression. Historical v1 records remain
schema-valid and retain their Fast-only direct-path meaning.

Function-level profiles live separately in `profiles/` and use
`ferris-reader.ttfr-profile.v1`, defined by `profile-schema-v1.json`. Build and
flash profiling firmware, then record a series:

```bash
cd firmware
cargo espflash flash --release --features bench-profile \
  --flash-size 16mb --partition-table partitions.csv \
  --target-app-partition app0 \
  --erase-parts otadata
cd ..
scripts/profile-ttfr.sh --cache disabled
scripts/profile-ttfr.sh --cache enabled
```

The collector retains aggregate calls/inclusive/self/min/max only: its bounded
RAM footprint is written into each record and its event-buffer size is zero.
Instrumented TTFR is intentionally rejected by `--record`; profile records may
be compared only to other profile records:

```bash
scripts/compare-ttfr-profiles.py benchmarks/ttfr/profiles/base.json \
  benchmarks/ttfr/profiles/candidate.json
```

The current X3 records are:

- `results/2026-07-22T235000Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-22T235100Z-xteink-x3-pg30155-images-cache-enabled.json`

Issues #205/#206's clean direct regression and production Library-path
records are:

- [direct, cache disabled](results/2026-07-31-c3c7554-x3-direct-cache-disabled.json)
- [direct, cache enabled](results/2026-07-31-c3c7554-x3-direct-cache-enabled.json)
- [production, cache disabled](results/2026-07-31-c3c7554-x3-production-cache-disabled.json)
- [production, cache enabled](results/2026-07-31-c3c7554-x3-production-cache-enabled.json)

Issue #79's 3,259-image corpus validation is:

- `results/2026-07-22T234700Z-xteink-x3-pml-intro-chapter004-cache-disabled.json`

Issue #80's partial-cache image-manifest A/B and paired cold control are:

- `results/2026-07-23T084800Z-xteink-x3-pml-intro-chapter004-cache-enabled-partial-base.json`
- `results/2026-07-23T085900Z-xteink-x3-pml-intro-chapter004-cache-enabled-partial-candidate.json`
- `results/2026-07-23T085200Z-xteink-x3-pg30155-images-cache-disabled-base-control.json`
- `results/2026-07-23T085800Z-xteink-x3-pg30155-images-cache-disabled-candidate.json`

Issue #73's path-allocation candidate and same-device warm control are:

- `results/2026-07-23T190044Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-23T190548Z-xteink-x3-pg30155-images-cache-enabled.json`
- `results/2026-07-23T185501Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #69's exact-master cold control and final fallible-box candidate are:

- `results/2026-07-23T195245Z-xteink-x3-pg30155-images-cache-disabled-base.json`
- `results/2026-07-23T200454Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-23T200437Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #74's reused progress-state candidate is:

- `results/2026-07-23T203036Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-23T202814Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #75's nested-parser allocation candidate and exact-master controls are:

- `results/2026-07-23T212300Z-xteink-x3-pg30155-images-cache-disabled-issue75-base-rerun.json`
- `results/2026-07-23T211700Z-xteink-x3-pg30155-images-cache-disabled-issue75-candidate.json`
- `results/2026-07-23T212200Z-xteink-x3-pg30155-images-cache-enabled-issue75-base-rerun.json`
- `results/2026-07-23T212042Z-xteink-x3-pg30155-images-cache-enabled-issue75-candidate.json`

Issue #76's shared-emphasis candidate is:

- `results/2026-07-23T220018Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-23T220003Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #77's page-image scratch candidate and exact-master controls are:

- `results/2026-07-24T081300Z-xteink-x3-pg30155-images-cache-disabled-issue77-base.json`
- `results/2026-07-24T080812Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-24T081700Z-xteink-x3-pg30155-images-cache-enabled-issue77-base.json`
- `results/2026-07-24T081144Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #68's bounded text-truncation candidate and exact-master controls are:

- `results/2026-07-24T085908Z-xteink-x3-pg30155-images-cache-disabled-issue68-base.json`
- `results/2026-07-24T090421Z-xteink-x3-pg30155-images-cache-disabled.json`
- `results/2026-07-24T090302Z-xteink-x3-pg30155-images-cache-enabled-issue68-base.json`
- `results/2026-07-24T090727Z-xteink-x3-pg30155-images-cache-enabled.json`

Issue #78's reused library-listing candidate and exact-master control are:

- `results/2026-07-24T111614Z-xteink-x3-pg30155-images-cache-disabled-issue78-base.json`
- `results/2026-07-24T111822Z-xteink-x3-pg30155-images-cache-disabled-issue78-candidate.json`
- `results/2026-07-24T112718Z-xteink-x3-pg30155-images-cache-enabled-issue78-base.json`
- `results/2026-07-24T112624Z-xteink-x3-pg30155-images-cache-enabled-issue78-candidate.json`

Issue #72's bounded UI-repaint candidate and cold exact-master control are:

- `results/2026-07-24-issue72-base-cache-disabled.json`
- `results/2026-07-24T122446Z-xteink-x3-pg30155-images-cache-disabled-issue72-candidate.json`
- `results/2026-07-24T122821Z-xteink-x3-pg30155-images-cache-enabled-issue72-candidate.json`

The warm control is issue #78's candidate record above: its firmware tree
fingerprint is the same as the merged master used for issue #72.

Issue #44's opt-in text-antialiasing PR-head and exact-master controls are:

- `results/2026-07-24-issue44-base-cache-disabled.json`
- `results/2026-07-24-issue44-head-cache-disabled.json`

EPUB list rendering's exact-master controls and candidate are:

- `results/2026-07-25-epub-lists-base-cache-disabled.json`
- `results/2026-07-25-epub-lists-candidate-cache-disabled.json`
- `results/2026-07-25-epub-lists-base-cache-enabled.json`
- `results/2026-07-25-epub-lists-candidate-cache-enabled.json`

Issues #133/#134's ponytail cleanup controls and candidate are:

- `results/2026-07-26-ponytail-base-cache-disabled.json`
- `results/2026-07-26-ponytail-candidate-cache-disabled.json`
- `results/2026-07-26-ponytail-base-cache-enabled.json`
- `results/2026-07-26-ponytail-candidate-cache-enabled.json`

Issue #211's bulk-XHTML-text candidate and exact-master controls are:

- `results/2026-07-31-issue211-base-cache-disabled.json`
- `results/2026-07-31-issue211-candidate-cache-disabled.json`
- `results/2026-07-31-issue211-base-cache-enabled.json`
- `results/2026-07-31-issue211-candidate-cache-enabled.json`

Issues #209/#210's pagination hot-path candidate and exact-master controls are:

- `results/2026-07-31-issue209-210-base-cache-disabled.json`
- `results/2026-07-31-issue209-210-candidate-cache-disabled.json`
- `results/2026-07-31-issue209-210-base-cache-enabled.json`
- `results/2026-07-31-issue209-210-candidate-cache-enabled.json`

Issues #207/#208's image hot-path candidate, exact-master controls, and
fixed-memory profiles are:

- `results/2026-07-31-issue207-208-base-cache-disabled.json`
- `results/2026-07-31-issue207-208-candidate-cache-disabled.json`
- `results/2026-07-31-issue207-208-base-cache-enabled.json`
- `results/2026-07-31-issue207-208-candidate-cache-enabled.json`
- `profiles/2026-07-31-issue207-208-base-cache-disabled.json`
- `profiles/2026-07-31-issue207-208-candidate-cache-disabled.json`
- `profiles/2026-07-31-issue207-208-base-cache-enabled.json`
- `profiles/2026-07-31-issue207-208-candidate-cache-enabled.json`

The accompanying fixed-memory diagnostic series are:

- `profiles/2026-07-22T105710Z-xteink-x3-pg30155-images-cache-disabled.json`
- `profiles/2026-07-22T110349Z-xteink-x3-pg30155-images-cache-enabled.json`
