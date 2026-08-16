# Decode fuzzing

The six targets exercise the host-testable decode pipeline with libFuzzer:

```text
epub_open       arbitrary ZIP/EPUB bytes
section_decode  valid EPUB container with fuzzed XHTML
utf8_feed       chunk-boundary reassembly, differential on valid UTF-8
css_parse       comment blanking and emphasis parsing
png_decode      streaming PNG decoder
jpeg_decode     streaming JPEG decoder
```

Run locally first; these commands do not involve GitHub Actions:

```bash
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz epub_open testdata/books -- -max_total_time=600 -max_len=2097152 -detect_leaks=0
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz section_decode fuzz/corpus/section_decode -- -max_total_time=600 -detect_leaks=0
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz utf8_feed fuzz/corpus/utf8_feed -- -max_total_time=600 -detect_leaks=0
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz css_parse fuzz/corpus/css_parse -- -max_total_time=600 -detect_leaks=0
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz png_decode testdata/images -- -max_total_time=600 -max_len=2097152 -detect_leaks=0
LSAN_OPTIONS=detect_leaks=0 cargo +nightly-2026-08-01 fuzz run --fuzz-dir fuzz jpeg_decode testdata/images -- -max_total_time=600 -max_len=2097152 -detect_leaks=0
```

Each target caps input size, decoded output, and measured heap growth. The
shared allocator fails one pseudo-random allocation per input, then disables
faults; storage allocations are paused so only decoder allocations are tested.
Crashes are written under `fuzz/artifacts/` by cargo-fuzz.

The GitHub workflow is manual only. It runs all six targets in parallel for
the requested duration and uploads any artifacts; it is never part of PR CI.
