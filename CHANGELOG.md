# Changelog

All notable changes to Ferris Reader are documented here.

## 0.1.4 - 2026-08-30
### Bug fixes
- **flasher:** Complete the browser install instead of timing out (#264)
### Features
- **website:** Re-enable the preview build banner (#263)
### Testing
- **core:** Count allocations per thread in the progress OOM test (#265)
## 0.1.3 - 2026-08-25
### Features
- **release:** Serve firmware from the release object store (#261)
## 0.1.2 - 2026-08-24
### Bug fixes
- **firmware:** Enable eFuse ADC calibration — makes all 7 buttons work
- **emulator:** Render panel at native pixel size
- **reader:** Rebuild back-stack on open so Prev works after a resume
- **firmware:** Drop the storage arg from render_if_needed calls
- **core:** Give screen titles a top margin above the panel edge
- **sd:** Invalidate the sticky read handle before writes
- **firmware:** Serve len() from the sticky read handle
- **render:** Paint decode progress — unstarve repaints, skip unknown glyphs
- **reader:** Keep an untranslatable legacy bookmark pending across the rebuild
- **reader:** Bound the page-history replay that froze the first Prev
- **book:** Three edge cases from the cached-reopen review
- **firmware:** Sample buttons on an interrupt executor so long turns can't drop presses
- **reader:** Darken small B&W images instead of thresholding them
- **reader:** Keep the decode retry path within the device heap
- **book:** A force open invalidates a stale complete marker immediately
- **reader:** Sync visible images in the idle prefetch pass
- **book:** Splice figure records in place instead of copying the buffer
- **book:** Retain one pooled window, not two
- **book:** Cap the slices one image decode may consume
- **epub:** Make the per-section emphasis-map copy fallible
- **doc:** The pager never allocates after open
- **reader:** The decode retry works with the cache disabled
- **epub:** Blank stylesheet comments in place instead of copying the sheet
- **core:** Load and save reading places fallibly
- **epub:** Make the emitter's content-sized allocations fallible
- **book:** Pool the decode buffers alongside the DEFLATE window
- **book:** Warm the pool at session start and pool the record buffer
- **book:** Widen the record buffer headroom so it never regrows mid-build
- **book:** Keep the pixel flush batch at 8 KB - the image phase has no room
- **reader:** Halve the mid-decode page-image budget to 16 KB
- **epub:** Reassemble UTF-8 borrowed - the carry copy was the decode killer
- **app:** Skip the repaint when the scene cannot allocate
- **epub:** Complete seam-spanning tokens in small steps, not one chunk copy
- **render:** Make scene assembly allocation-fallible end to end
- **progress:** Stop the autosave's infallible list growth at the trough
- **epub:** Drop data-URI hrefs and bound the image bookkeeping's allocations
- **book:** Box the image builds and coroutine machines fallibly
- **book:** Warm the JPEG box at open (lazy fill lost image-heavy books)
- Park post-cap emitter markup in seam-sized segments (#64)
- **ttfr:** Make hardware runs reproducible (#88)
- **progress:** Make updates OOM-safe (#94)
- **recents:** Make updates OOM-safe (#95)
- **epub:** Make image paths allocation-safe (#98)
- **book:** Make decoder boxes fallible (#99)
- **progress:** Reuse autosave state (#100)
- **epub:** Make nested parser strings OOM-safe (#101)
- **epub:** Share book-wide emphasis (#102)
- **reader:** Reuse page image ID scratch (#103)
- **ui:** Bound text truncation allocations (#104)
- **library:** Reuse directory listing storage (#105)
- **reader:** Speed opens and stop X3 ghosting (#108)
- **reader:** Speed opens and stop X3 ghosting (#108)
- **epub:** Harden XHTML image memory flow (#138)
- **persistence:** Retry failed state writes (#136)
- **display:** Validate panel geometry (#155)
- **emulator:** Advance idle background work (#177)
- **reader:** Fit another line above buttons (#192)
- **ci:** Publish raw firmware binary (#194)
- **epub:** Honor package semantics (#217)
- **x3:** Drain UART before light sleep (#234)
- **ui:** Show live decode progress (#236)
- **x3:** Keep idle panel powered (#238)
- **power:** Separate lock from shutdown (#239)
- **website:** Improve search metadata (#248)
- **website:** Load self-hosted fonts (#250)
- **website:** Add mobile navigation (#252)
- **release:** Authenticate as GitHub App (#256)
- **release:** Read client ID secret (#257)
- **release:** Skip private attestations (#259)
### Documentation
- Reframe project as inspired by CrossPoint, not a port
- Mark the TXT reader landed
- **claude:** Require emulator + hardware testing, point to serial debug
- Soften CrossPoint framing to "inspired by"
- Record the EPUB reader landing
- Add EPUB feature support matrix
- Describe the layered reader architecture
- Note when to bump CACHE_FORMAT for the book cache
- Cross-reference the Disable cache toggle from the cache note
- Describe the incremental per-section book cache
- **readme:** Expand feature list with EPUB support and async model
- Describe modules on their own terms and cite hardware provenance
- **architecture:** Refresh stale layering + phase status
- **epub:** Mark inline emphasis supported, refresh feature matrix
- **claude:** Verify pixels not state — debug-channel verification guide
- **epub:** Mark General Punctuation and Greek glyphs supported
- **testdata:** Drop decoder-status notes from corpus readme
- **epub:** Mark OPF title/author metadata supported
- **epub:** Describe extracted metadata, drop unbounded not-supported list
- **gray:** Document the grayscale pipeline, gray command, and roadmap state
- **gray:** Record image support in README, roadmap and EPUB matrix
- Record the out-of-order restore in README and CLAUDE.md
- **firmware:** Document the heap's true ceiling and why it stays 256 KB
- **reader:** Correct the view module's fallibility claims
- **epub:** Link the data-URI image drop to follow-up issue #55
- **claude:** Memory discipline — avoid allocations, reuse/pool
- **td:** Record phase-2 app-boundary design decisions
- Define issue-fix workflow (#176)
- Require explicit PR merge approval (#188)
### Features
- Emulator-first Rust port scaffold with Embassy firmware shell
- X3 hardware bring-up — serial logging, I2C probe, e-ink SPI transport
- Real UC8253 e-ink driver and ADC-ladder button input for the X3
- **ui:** Half-scrub navigation and readable About typography
- Input & settings phase — long-press, button remap, persisted settings
- **ui:** CrossPoint-style remap wizard, button-sheet chrome, ui theme module
- **storage:** Add Storage trait, library browser, and recent books
- **hal:** Add Storage::read_at streaming read
- **core:** TXT reader engine with per-book progress
- **core:** Show a coming-soon notice for markdown like epub
- **render:** Add a structured draw-command list
- **core:** Add serial debug protocol and screen/frame accessors
- **firmware:** Serve a serial debug channel over USB-Serial-JTAG
- **debug:** Add ferris-debug host CLI for the serial channel
- **hal:** Add Storage::len and append_file
- **core:** Read EPUB by decoding it to a text cache
- **firmware:** Sticky SD read handle + 256 KB heap for EPUB decode
- **debug:** Add a `tree` command to dump the widget tree pre-layout
- **epub:** Decode EPUBs to a structured block cache
- **settings:** Add a "Disable cache" toggle to force EPUB re-decode
- **epub:** Incremental, resumable background decode (core)
- **epub:** Drive background decode from the shells
- **epub:** Page the in-flight section as it decodes (frontier paging)
- **epub:** Decode silently in the background, page whole pages only
- **device:** Battery indicator with charging bolt
- **device:** Sleep/wake with panel deep-sleep and sleeping badge
- **imu:** Add QMI8658 accelerometer with orientation, drop tilt gestures
- **emulator:** Add screen-rotation controls
- **debug:** Add serial `rotate` command
- **rtc:** Read, display, and set the DS3231 wall clock
- **firmware:** Debounce repaints so rapid input coalesces
- **refresh:** Count only navigations toward the ghost-clearing flash
- **epub:** Decode and render inline styled runs
- **reader:** Land on the saved reading place instantly
- **app:** Present route changes immediately, debounce only in-screen input
- **reader:** Loud progress banner instead of the small flow marker
- **reader:** Style the progress banner as a centered menu entry
- **debug:** Fingerprint frames so dumps are provably what the glass shows
- **core:** Extract the firmware presentation policy into a host-tested machine
- **emulator:** Drive the shared presentation policy with virtual time
- **fontgen:** Generate reading-face supplement fonts from Liberation Serif
- **core:** Render General Punctuation and Greek via supplement faces
- **epub:** Extract OPF title/author and label the reader and recents
- **gray:** 4-level grayscale pipeline from Ink model to UC8253 gc bank
- **gray:** Decode EPUB images to 4-level grayscale (#32)
- **epub:** Inline image flow for mid-paragraph images (#35)
- **book:** Decode a saved place's section first, out of order
- **book:** Decode a restore window around the saved place before the tail
- **book:** Slice the reader open path so cold opens never block a turn
- **reader:** Image-tones setting - collapse image grays to B&W
- **reader:** Autosave the reading place instead of saving only on exit
- **reader:** Retry a decode killed by a storage error with backoff
- **debug:** Status command, SD error log, heap in perf lines
- **debug:** Size-stamp big allocations and name open-failure sites
- **reader:** Byte-granular percentage for the restore banner
- **firmware:** Print a failed allocation's size and call chain pre-panic
- **reader:** Backfill images the fragmented decode dropped, once idle
- **render:** Band-render large images straight from the .fim (#57)
- **firmware:** Async DMA-backed SD stack (sdspi + embedded-fatfs)
- **hal:** AsyncStorage trait with always-ready blanket impl over Storage
- **core:** Async storage boundary through the decode pipeline
- **emulator:** Env-backed harness and machine-poll stepping split
- **firmware:** Decode task drives the machines; UI waits one op, not one slice
- Multi-block (CMD25/CMD18) batching in the SD stream layer (#63)
- **core:** Decode read-ahead — overlap the next chunk's read with inflate (#62) (#65)
- **core:** Stream-decode data: URI images into the block cache (#55) (#67)
- **debug:** File management over the serial channel (get/ls/rm/mkdir/stat) (#86)
- **reader:** Add anti-aliased reading text (#107)
- **reader:** Add EPUB table support (#109)
- **epub:** Start chapters on fresh pages (#111)
- **epub:** Render lists (#112)
- **epub:** Render nested blockquotes (#113)
- **epub:** Render heading and code semantics (#161)
- **ui:** Add Ferris logo (#195)
- **ui:** Refine library and recents (#197)
- **reader:** Support more EPUB image formats (#198)
- **fuzz:** Add manual decode fuzzing (#216)
- **emulator:** Model X3 hardware controls (#218)
- **website:** Add firmware landing page (#219)
- **website:** Polish firmware landing page (#220)
- **sd:** Add Sans-I/O SPI driver (#227)
- **firmware:** Add X4 SSD1677 support (#229)
- **ui:** Model X4 hardware controls (#230)
- **x4:** Report battery level from ADC rail (#232)
- **x3:** Add low-power sleep (#233)
- **reader:** Add background decode service (#235)
- **website:** Add social preview metadata (#247)
- **website:** Add Rust web flasher (#249)
### Maintenance
- Add GitHub Actions for host and firmware
- **tests:** Replace real book titles and quotes in fixtures with invented ones
- Automate firmware releases (#254)
### Other
- Create README.md
- Merge pull request #1 from jeroenvervaeke/fix/x3-adc-efuse-calibration

X3 hardware bring-up fixes: ADC calibration, half-scrub navigation, readable typography
- Merge pull request #2 from jeroenvervaeke/claude/next-feature-architecture-87vax0

Phase 2 — Input & settings: long-press, remap wizard, button-sheet, persisted settings
- Merge pull request #3 from jeroenvervaeke/feat/storage-and-library

feat: storage & library phase (SD card, browser, recent books)
- **firmware:** Emit the ESP-IDF app descriptor
- Merge pull request #4 from jeroenvervaeke/feat/reader-engine-txt

feat: TXT reader engine (Phase 5, TXT stage)
- Merge pull request #5 from jeroenvervaeke/feat/render-command-list

Structured render: every screen is a testable draw-command list
- Merge pull request #6 from jeroenvervaeke/feat/serial-debug-channel

feat: serial debug channel (drive the device over USB-Serial-JTAG)
- Merge pull request #7 from jeroenvervaeke/feat/epub-reader

feat: EPUB reading (text-only) via decode-to-text-cache
- Merge pull request #8 from jeroenvervaeke/refactor/widget-layout-system

refactor(core): a measurable-widget layout system for the whole UI
- Merge pull request #9 from jeroenvervaeke/refactor/srp-cleanup

refactor: single-responsibility cleanup across all four levels
- Merge pull request #10 from jeroenvervaeke/feat/structured-epub-cache

feat(epub): structured, incremental EPUB reading
- Merge pull request #11 from jeroenvervaeke/feat/battery-ui

feat(device): battery indicator with charging bolt
- Merge pull request #12 from jeroenvervaeke/ci/github-actions

ci: add GitHub Actions for host and firmware
- Merge pull request #13 from jeroenvervaeke/feat/sleep-wake

feat(device): sleep/wake with panel deep-sleep and sleeping badge
- Merge pull request #14 from jeroenvervaeke/refactor/split-widgets-module

refactor(ui): split widgets.rs into a directory module
- Merge pull request #15 from jeroenvervaeke/refactor/split-large-files

refactor: split four large files into directory modules
- Merge pull request #16 from jeroenvervaeke/feat/imu-accelerometer-orientation

feat(imu): accelerometer + orientation + emulator screen rotation (drop tilt gestures)
- Merge pull request #18 from jeroenvervaeke/feat/rtc-clock-indicator

feat(rtc): read, display, and set the DS3231 wall clock
- **firmware:** Reflow the IMU accelerometer I2C read
- Merge pull request #20 from jeroenvervaeke/feat/coalesce-buffered-input

Debounce repaints and count only navigations toward the ghost-clearing flash
- Merge pull request #21 from jeroenvervaeke/docs/expand-readme-and-tidy-comments

docs: expand README and tidy module comments
- Merge pull request #22 from jeroenvervaeke/docs/refresh-architecture-doc

docs(architecture): refresh stale layering + phase status
- Merge pull request #23 from jeroenvervaeke/feat/epub-inline-styled-runs

feat(epub): inline styled runs (bold/italic emphasis)
- Merge pull request #24 from jeroenvervaeke/chore/scrub-book-references

chore(tests): scrub real book titles and quotes from fixtures
- Merge pull request #25 from jeroenvervaeke/feat/epub-page-map-cache

feat(reader): instant resume, reading typography, CSS emphasis, live progress
- Merge pull request #27 from jeroenvervaeke/feat/extract-presentation-policy

Extract the presentation policy from the firmware loop so render-timing bugs reproduce on host
- Merge pull request #29 from jeroenvervaeke/feat/reading-font-gp-greek

feat: render General Punctuation and Greek in the reading faces
- Merge pull request #30 from jeroenvervaeke/feat/test-book-corpus

test(emulator): add public-domain epub corpus with insta page snapshots
- Merge pull request #31 from jeroenvervaeke/feat/epub-opf-metadata

feat(epub): OPF title/author metadata in the reader and Recent Books
- Merge pull request #33 from jeroenvervaeke/feat/grayscale-support

feat(gray): 4-level grayscale pipeline from Ink model to UC8253 gc bank
- Merge pull request #34 from jeroenvervaeke/feat/epub-image-grayscale

feat(gray): EPUB images in 4-level grayscale
- Merge pull request #38 from jeroenvervaeke/feat/epub-inline-image-flow

feat(epub): inline image flow for mid-paragraph images (#35)
- Merge pull request #42 from jeroenvervaeke/feat/out-of-order-decode

feat(epub): out-of-order decode — restore a deep saved place in one section's time
- Merge pull request #46 from jeroenvervaeke/test/event-turn-io-budget

test(emulator): budget storage I/O per input event turn
- Merge pull request #49 from jeroenvervaeke/fix/input-interrupt-executor

fix(firmware): sample buttons on an interrupt executor so long turns can't drop presses
- Merge pull request #47 from jeroenvervaeke/feat/async-decode-pipeline

refactor(book): decode pipeline as async, compiler-generated state machines
- Merge pull request #50 from jeroenvervaeke/feat/sliced-reader-open

feat(book): slice the reader open path so cold opens never block a turn
- Merge pull request #51 from jeroenvervaeke/perf/bucketed-fim-cache

perf(book): bucketed image cache, faster cold decodes, and an OOM-proof pipeline
- Merge pull request #54 from jeroenvervaeke/refactor/reader-split

refactor(reader): split the activity into a directory module
- Merge pull request #58 from jeroenvervaeke/fix/53-decode-turn-oom-freeze

fix(#53): survive the page-turn/decode-trough OOM instead of freezing
- Merge pull request #59 from jeroenvervaeke/feat/57-band-render-images

feat(render): band-render images — draw large pictures without holding the whole bitmap in RAM
- Merge pull request #61 from jeroenvervaeke/feat/41-sd-decode-overlap

feat: async SD stack + async decode pipeline + decode task (#41)
- Reduce per-repaint UI allocation churn (#106)

* perf(ui): bound repaint allocations

Move owned widget data through layout and lower common screen and row primitives directly. Common scene repaints now use two balanced allocations with no retained heap growth.

Refs #72

* docs(ttfr): record issue 72 device results

Refs #72

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Add EPUB table of contents navigation (#110)

* feat(epub): add table of contents navigation

Load EPUB navigation on demand so large books can open Contents without waiting for decode completion or retaining duplicate buffers.

Add cold/warm on-device timing to guard TOC performance and decoder resume behavior.

* fix(epub): prioritize contents memory

Release backend caches and pager workspace while loading large TOCs, but finish and retain visible page images before the handoff.

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Harden pagination and structured-cache paths (#137)

* fix(doc): harden cache navigation

Bound hostile table resumes by available row text, reuse reserved section paths across turns and flushes, and isolate the v11 codec without changing its byte layout.

Refs #116
Refs #120
Refs #130

* test(bench): record cache navigation TTFR

Capture five-run cold and warm X3 controls for the exact base and clean implementation commit.

Refs #116
Refs #120
Refs #130

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Split reader flow tests into focused modules (#144)

* refactor(tests): split reader flow modules

* test(bench): record issue 132 A/B

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Modernize README and move EPUB roadmap to issues (#154)

* docs: move EPUB support into README

* docs: label unsupported features not planned

* docs: clarify X4 hardware status

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Separate physical input from logical actions (#145)

* fix(input): separate physical and logical input

* test(ttfr): refresh issue 118 evidence

* fix(clock): keep side buttons physical

* test(ttfr): refresh clock review evidence

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Set Clock: use 10-minute coarse adjustment (#178)

* fix(clock): use ten-minute coarse steps

Closes #174

* test(ttfr): record issue 174 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Clarify reader, sleep, and remap actions (#179)

* feat(ui): clarify device action labels

Closes #175

* test(ttfr): record issue 175 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Move cache diagnostics into Developer settings (#180)

* feat(settings): add developer menu

* test(ttfr): record issue 170 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Use user-facing names for display settings (#181)

* feat(settings): clarify display controls

* test(ttfr): record issue 171 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Add bidirectional Settings adjustments (#182)

* feat(settings): add bidirectional controls

* test(ttfr): record issue 173 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Add one-press Continue reading (#183)

* feat(home): add continue reading

* test(ttfr): record issue 163 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Expose contextual long-press hints (#184)

* feat(ui): expose long-press hints

* test(ttfr): record issue 169 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Make empty and error screens actionable (#185)

* feat(ui): make error screens actionable

* test(ttfr): record issue 168 results

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Add configurable inactivity auto-sleep (#186)

* feat: add inactivity auto-sleep

* test: record issue 172 TTFR

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Render Markdown books in the reader (#187)

* feat: render Markdown books

* test: record Markdown TTFR

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Remove Home resume preview and fix Settings controls (#189)

* fix(ux): refine home and settings controls

Use a low-ink Home preview and restore intuitive Settings navigation.

Refs #182, #183

* fix(home): remove resume preview

Avoid the grayscale second pass on every Home menu navigation.

Refs #183

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Show reading progress and book details (#190)

* feat(reader): show book details and progress

Closes #166

* fix(reader): align title with cover

* fix(reader): top-align book details

* fix(reader): keep progress in menu

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Add jump-to-page dialog (#191)
- Make firmware images CrossPoint-compatible (#193)

* feat(firmware): add CrossPoint app image

Use the shared 16 MB OTA layout so cable flashes and browser updates can switch firmware without erasing NVS.

Closes #158

* test(firmware): record issue 158 TTFR

* ci: add manual firmware binary build

---------

Co-authored-by: Jeroen Vervaeke <jeroenvervaeke@users.noreply.github.com>
- Expose reading settings without leaving the book (#196)
### Performance
- **epub:** Halve pass-1 text buffer over-reservation
- **sd:** Two-slot MRU read handles, per-path write invalidation
- **book:** Bucket the .fim cache files to bound FAT scan cost
- **reader:** Prefetch neighbour pages' images so turns skip SD walks
- **book:** Release the section reader before the image drain
- **book:** Pool the DEFLATE windows instead of reallocating per stream
- **book:** The reader owns the DEFLATE pool, loaned into every slice
- **book:** Near-double the SD flush batches (14 KB text, 12 KB pixels)
- **book:** Recalibrate flush batches to the device's real ceiling
- **epub:** Lex chunks borrowed in the emitter when no token spans the seam
- **book:** Pool and reuse the JPEG build box across image jobs
- **firmware:** Attribute SD time per action and memo probe lengths
- Benchmark X3 time to first restored page (#87)
- **reader:** Remove page-map stat walk (#89)
- **doc:** Stream structured cache records (#90)
- **sd:** Resume closed section appends (#91)
- **book:** Flush restored page early (#92)
- **reader:** Fast-path deep cold restores (#93)
- **epub:** Compact binary ZIP index (#96)
- **epub:** Index complete image files (#97)
- **zip:** Avoid per-entry directory memmoves (#141)
- **firmware:** Overlap decode with panel waits (#159)
- **reader:** Coalesce cold-open progress (#212)
- **images:** Optimize scaling and flat JPEGs (#213)
- Reuse validated text metrics during pagination (#214)
- **epub:** Bulk-copy ordinary XHTML text runs (#215)
- **reader:** Cut recent book transition latency (#237)
### Refactoring
- Apply idiomatic-Rust review findings across both workspaces
- Type-safety, cohesion, and reviewability pass from three reviews
- **core:** Carry storage in Ctx instead of a separate param
- **core:** Split FileBrowser model out of LibraryActivity
- **ui:** Move row-label truncation into widgets::row
- **render:** Make every screen a testable command list
- **render:** Rename Cmd to Element and clear implicitly
- **render:** Pass a RenderCtx to scene, not a (model, size) tuple
- **core:** Page books through a content IR and Pager
- **core:** Build the whole UI on a measurable-widget layout system
- **core:** Extract RefreshPolicy from App
- **core:** Split Pager::layout into place_* helpers
- **core:** Split build_cache into its two passes
- **core:** Extract commit() from ButtonRemapActivity::capture
- **core:** Split typography vocabulary out of the render painter
- **core:** Give the /ferris state layout a single owner
- **emulator:** Split storage.rs into memory and dir backends
- Dedup the framebuffer-to-PNG path into GrayFrame
- **hal:** Split lib.rs into device/input/display/storage modules
- **input:** Extract the debounce driver into a ferris-input crate
- **firmware:** Extract EpdBus transport from Uc8253X3Panel
- **epub:** Reference spine entries by index, not duplicated paths
- **epub:** Version the block cache via its marker, not the key
- **ui:** Split widgets.rs into a directory module
- **panel:** Split panel.rs into panel/ with bus submodule
- **epub:** Split zip.rs into zip/ with reader submodule
- **epub:** Split xhtml.rs into xhtml/ with tokenize submodule
- **doc:** Split paginate.rs into paginate/ with place submodule
- **ui:** Make the side buttons app-owned chrome
- **book:** Rewrite decode pipeline as async compiler-generated state machines
- **reader:** Split the activity into a directory module
- **firmware:** Gate the OOM allocator trace behind the trace toggle
- Remove duplicate and dead code (#135)
- **book:** Extract the incremental builder (#146)
- **debug:** Extract benchmark reporting (#147)
- **book:** Add named EPUB open options (#156)
- **firmware:** Extract serial debug wire protocol (#157)
- **reader:** Encode body and Contents states (#160)
- **doc:** Derive position ordering (#199)
- **input:** Implement Button FromStr (#203)
- **image:** Use error conversions (#202)
- **clock:** Implement Display (#201)
- **doc:** Centralize position text (#200)
- Add zero-cost domain types (#204)
### Testing
- **emulator:** Share the epub fixture across flow tests
- **emulator:** Add public-domain epub corpus with insta page snapshots
- **gray:** Image flow tests, image-bearing fixtures, golden refresh
- **budget:** Peak-heap guard for the device's 256 KB heap
- **bench:** Decode & deep-restore benchmarks through the app core
- **emulator:** Budget storage I/O per input event turn
- **emulator:** Calibrate the decode heap budget to the device's proof
- **emulator:** Pin the turn+decode trough freeze with a fragmentation harness
- **emulator:** Depleting-window phase, JPEG fixtures, gray-plane reuse
- Repair merged CI guards (#143)
