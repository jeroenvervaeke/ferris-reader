# EPUB feature support

What ferris-reader's EPUB reader does and does not do today, measured against the
EPUB specification. The reader's model is deliberately narrow: **decode an EPUB
once into a structured block cache — paragraphs, headings, rules, and styled
inline runs — and page it** (see [`ARCHITECTURE.md`](ARCHITECTURE.md) → Reader
engine, and the `ferris-core::book` module). That makes the structural plumbing
(container → package → spine → XHTML) work well and keeps the little structure
the reader renders — block kinds plus bold *and* italic emphasis (whether from a
semantic tag or a CSS `font-weight`/`font-style` rule) — while leaving the rest of
presentation (the remaining CSS, fonts, layout) out of scope for now. Body
text renders in a serif reading face at a user-selectable size, with optional
four-level anti-aliasing.

EPUB layers, for reference: an EPUB is a ZIP **OCF container** holding a **package
document (OPF)** — metadata, a manifest of resources, and a spine (reading order)
— plus a **navigation document** (or legacy NCX) and the **content documents**
(XHTML/SVG) with their CSS, fonts, images and media. Sources at the bottom.

Legend: ✅ supported · ◐ partial / degraded · ❌ not supported.

## Container & packaging (OCF)

| Feature | Status | Notes |
|---|---|---|
| ZIP container, `DEFLATE` + `STORE` entries | ✅ | Streaming central-directory reader (`book/epub/zip.rs`). |
| UTF-8 entry names | ✅ | |
| `META-INF/container.xml` → OPF path | ✅ | First `<rootfile full-path>` only. |
| Multiple renditions / rootfiles | ❌ | Only the first rendition is opened. |
| `mimetype` entry | ◐ | Not validated — the reader goes straight to the central directory and `container.xml`. Harmless, but a non-EPUB ZIP isn't rejected on that basis. |
| ZIP encryption / DRM (Adobe ADEPT, etc.) | ❌ | Encrypted entries error out → "Can't open this EPUB". No DRM removal. |
| ZIP64 (> 4 GB) | ❌ | Errors out (no real EPUB needs it). |
| Font obfuscation (IDPF/Adept) | ❌ | Fonts aren't used at all (see below). |

## Package document (OPF)

| Feature | Status | Notes |
|---|---|---|
| Manifest `<item>` (id → href) | ✅ | Content documents, stylesheets and decodable images (JPEG/PNG) are kept; fonts and other binaries are filtered out. |
| Spine `<itemref>` reading order | ✅ | Drives the order text is concatenated in. |
| `spine` `linear="no"` | ◐ | Ignored — non-linear items are still included in the flow. |
| `<metadata>` (title, author) | ◐ | The first `dc:title` and `dc:creator` are extracted (entities decoded, whitespace collapsed) and shown in the reader's title strip and the Recent Books rows, persisted next to the book cache as a `.met` sidecar. |
| `<guide>` (EPUB 2 structural refs) | ❌ | Ignored. |
| Manifest `fallback` chains | ❌ | Ignored. |
| Collections / multiple-rendition metadata | ❌ | Ignored. |

## Navigation

| Feature | Status | Notes |
|---|---|---|
| EPUB 3 navigation document (`nav.xhtml` TOC) | ✅ | Reader Menu → Contents streams the nav document. If normal decoding is still running, it is cooperatively paused so Contents does not wait for the rest of the book, then resumed when the sheet closes. Multiple fragment targets in one content document are resolved through the real XHTML block emitter to the exact cached paragraph/heading; a content document with one TOC entry lands at its start without a redundant reparse. Nested outlines open at the root and use branch drill-down with a breadcrumb, an explicit level-up row, and an action for opening a branch's own target; hardware Back dismisses the sheet from every depth. |
| EPUB 2 `toc.ncx` | ✅ | Used as the Contents fallback when an EPUB 3 nav document is absent, with the same target resolution. |
| Page list / landmarks | ❌ | Ignored. |
| Internal hyperlinks, cross-references, footnotes | ❌ | `<a>` is stripped; links are not followable. |

## Content documents & text

| Feature | Status | Notes |
|---|---|---|
| XHTML → structured blocks | ✅ | Streaming pass into paragraph / heading / rule blocks with styled inline runs (`book/epub/xhtml/`: a lexer plus separate block-structure and inline-style extractors). |
| Reading order across all spine documents | ✅ | |
| Paragraphs, line breaks (`<p>`, `<br>`, `<div>`) | ✅ | Rendered as paragraph / line breaks. |
| Headings (`<h1>`–`<h6>`) | ◐ | Rendered on their own line in a larger **bold heading face**, distinct from body text. All levels `h1`–`h6` share one size — the heading *level* is not yet distinguished. |
| Lists (`<ul>`/`<ol>`/`<li>`) | ✅ | Bullets and ordered-list numbers render with hanging indentation; nested lists indent further. `<ol start>` and `<li value>` are honoured. |
| Blockquotes | ✅ | Indented with a lightweight vertical bar; nested quotes indent further. Text and inline emphasis stay borrowed through the normal reflow path. |
| `<pre>` | ◐ | Kept as text; whitespace is collapsed and no monospace face is applied. |
| Tables (`<table>`/`<tr>`/`<td>`) | ✅ | Reflowed as content-width grids with borders, bold headers, centered captions and `colspan`; overly wide/large tables fall back to readable full-width stacked cells, and nested-table text is preserved. |
| Character entities (`&amp;`, `&#8212;`, `&#x2019;`, `&nbsp;`, …) | ✅ | Numeric (dec/hex) + a common named set; unknown named entities pass through literally. |
| `<head>`, `<style>`, `<script>` contents | ✅ | Correctly dropped (not rendered as text). |
| UTF-8 / Latin / accented text | ✅ | |
| SVG content documents (in the spine) | ❌ | Not kept; an SVG-only spine item contributes nothing. |
| Complex-script shaping, ligatures, kerning | ❌ | Bitmap/monospace font, no shaping. |

## Styling & presentation

| Feature | Status | Notes |
|---|---|---|
| CSS `font-weight` / `font-style` → emphasis | ◐ | Parsed for **emphasis only**: a class, element, or inline `style=` rule that sets `font-weight:bold` (or ≥600) or `font-style:italic`/`oblique` makes its text bold / italic, so a book that emphasises via `<span class="i">` renders correctly. Additive only (a rule never *removes* emphasis) and no cascade/specificity — enough for emphasis, not general styling. |
| CSS (everything else: colors, margins, sizes, layout) | ❌ | Dropped. Only the emphasis properties above are read. |
| Inline emphasis (`<b>`/`<i>`/`<em>`/`<strong>`/`<code>`) | ✅ | Decoded into styled runs and rendered in the reading face's true bold / italic / bold-italic (a Luxi serif family with all four). `code` stays regular. Also picked up from CSS classes / inline styles (row above). |
| Embedded fonts (`@font-face`, WOFF/OTF) | ❌ | Not used — the reading face is a built-in bitmap serif. |
| General Punctuation & Greek glyphs | ✅ | Em/en dashes, curly quotes, ellipsis, daggers, bullet, primes, guillemets, €, ™, − and the Greek alphabet (including tonos accents) render from a **supplement face** paired with each reading size/weight/slant — rasterized from Liberation Serif by `ferris-fontgen` and baseline-matched to the Luxi body face (no bundled u8g2 face carries these ranges, and the Luxi license forbids extending the Luxi fonts). Typographic spaces (thin/hair/zero-width…) keep their true advances. Latin-1 accents (é, ñ, ü…) render from the Luxi face itself. |
| Text alignment / indentation / drop caps | ❌ | Left-aligned body text only. |
| Right-to-left, bidirectional, vertical writing, page-progression-direction | ❌ | Rendered left-to-right. |
| Ruby annotations | ❌ | |
| Fixed-layout EPUB (comics, children's books, magazines) | ❌ | Rendered as reflowed text, which for a fixed-layout title means little/nothing useful. |

## Media & rich content

| Feature | Status | Notes |
|---|---|---|
| Images — cover | ✅ | The cover page renders as a full-width 4-level grayscale image (see inline figures below for formats). |
| Images — inline figures (`JPEG`, `PNG`) | ✅ | `<img src>` and SVG-wrapper `<image xlink:href>` decode at cache-build time — baseline/extended-sequential JPEG (luma only, sampling 1–2) and non-interlaced PNG (all color types, depths 1–16) — scaled to the content width, ordered-dithered to the panel's 4 gray levels, and stored as packed 2-bit pixel files (`.fim`) next to the block cache. Laid out scaled-to-width between paragraphs. Progressive JPEG, `GIF`, `WebP` and real `SVG` vector art are skipped (the prose flows on without the figure); `alt` text is not rendered. |
| Images — `data:` URI (base64-embedded) | ✅ | `data:image/png;base64,` and `data:image/jpeg;base64,` payloads (the shape books embed equations and icons as) stream out of the markup at cache-build time — never held in memory as a whole — into a source file next to the block cache, then decode through the same pipeline and budgets as archive-entry images. Repeated identical payloads decode once. Other mediatypes/encodings (`gif`, `svg+xml`, non-base64) are consumed and skipped; payloads past 256 KB decoded are dropped. |
| MathML | ❌ | Stripped to (mangled) text; equations are lost. |
| Audio / video | ❌ | |
| Media Overlays (SMIL read-along narration) | ❌ | |
| Scripting / JavaScript | ❌ | Dropped — intentional (safe, and no scripting engine). |
| Remote resources (external URLs) | ❌ | Never fetched. |

## Reader behaviours (ferris-reader, not EPUB spec)

| Feature | Status | Notes |
|---|---|---|
| Reflowable word-wrap pagination | ✅ | One screen per page, wrapped to the device width. |
| Adjustable reading font size | ✅ | Four preset sizes (Settings → "Font size"), serif reading face. A size change re-flows on the next open; the block-anchored reading position is size-independent, so it survives (no cache rebuild). |
| Reading position persistence + resume | ✅ | Per book, in `/ferris/progress.txt`. |
| Back-navigation (page history) | ✅ | |
| Bottom-sheet reader menu | ✅ | The former one-press Refresh action is now Menu → Refresh; EPUBs also expose Menu → Contents. A rounded hairline and 1-bit dithered shade separate the reusable sheet from book text without invoking a grayscale refresh. Contents uses fixed nine-row branch pages so an in-page move only changes the highlight, shows page/total pages and the current chapter, and provides breadcrumbs, a scrollbar, long-press page jumps, nested drill-down with an explicit level-up row, one-press Back dismissal, and a `+` when the bounded 192-entry list was truncated. |
| Decoded block cache (instant re-open) | ✅ | One `.fbk` file per spine section under `/ferris/cache/<hash>/` (plus a `.don` marker); the expensive decode runs once, incrementally and resumably. Stamped with a format version, so a format change rebuilds the cache. |
| Page-map cache (instant resume of a deeply-read book) | ✅ | After a book finishes decoding, a `pages.idx` next to the block cache records every page start (keyed by font size + geometry + the decoded cache's byte length, so a map built from an older decode of the cache is rejected rather than mis-resumed), built in the background. Resuming then seeds the page history from it instead of re-paginating from the start — `O(1)` SD reads instead of `O(pages)`. A saved position that predates the current pagination (e.g. an older text-metric build) falls back to a full re-paginate. |
| Fallible decode (declines a too-large book instead of crashing) | ✅ | Shows "Book too large to open". |
| Chapters start on a new page | ✅ | Each non-empty spine section starts on a fresh screen; empty sections are skipped without adding blank pages. |

## Summary

Structurally the reader handles the **common EPUB 2 / EPUB 3 core** that virtually
every ebook shares — OCF ZIP → `container.xml` → OPF spine → XHTML reading order —
and extracts clean, reflowable, resumable **text** with true bold *and* italic
emphasis, from semantic tags or CSS `font-weight`/`font-style` rules (see the
styling table), typographically correct punctuation (em dashes, curly quotes,
ellipsis) and Greek, at a user-selectable reading size. An opt-in Settings
toggle renders those reading faces from packed 2-bit glyphs through the panel's
grayscale passes. It does **not** do the
rest of presentation or rich media: no CSS beyond those emphasis properties, no
custom fonts, no MathML, no vector SVG, no internal links, no fixed layout, no
audio/scripting, and no DRM. Covers and
raster figures (JPEG/PNG) render in 4-level grayscale, so a prose novel is
close to complete and an illustrated or tabular title keeps its important
content; mathematical and fixed-layout titles still lose content.

Likely next steps, roughly in value order: preformatted styling; heading
hierarchy; followable internal links; and progressive-JPEG/GIF decode
for the rarer image formats.

### Sources

- [EPUB 3 Overview (W3C, EPUB 3.3)](https://www.w3.org/TR/epub-overview-33/)
- [EPUB 3.3 specification (W3C)](https://www.w3.org/TR/epub-33/)
- [Anatomy of an EPUB 3 file — EDRLab](https://www.edrlab.org/open-standards/anatomy-of-an-epub-3-file/)
- [EPUB — Wikipedia](https://en.wikipedia.org/wiki/EPUB)
- [Open Packaging Format (OPF) 2.0.1](https://idpf.org/epub/20/spec/OPF_2.0.1_draft.htm)
