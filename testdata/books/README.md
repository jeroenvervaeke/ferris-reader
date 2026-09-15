# Test-book corpus

EPUB fixtures for the emulator snapshot tests
(`crates/ferris-emulator/tests/book_snapshots.rs`) and the one copy the
website's live emulator serves under `/library` (see `website/README.md`;
`website/public/emulator.js` picks which of these it seeds, under friendlier
card names). Published books are unmodified Project Gutenberg downloads;
synthetic regression books are kept small and purpose-built. Never add
personal-library books here — this directory is served to every visitor.

## Provenance

| File | Title | Author | Source | Retrieved |
| --- | --- | --- | --- | --- |
| `pg30155-images.epub` | Relativity: The Special and General Theory | Albert Einstein | [gutenberg.org/ebooks/30155](https://www.gutenberg.org/ebooks/30155) (`.epub.images`) | 2026-07-16 |
| `pg54221.epub` | Induction Coils, How to Make, Use, and Repair Them | H. S. Norrie (ed.), S. R. Bottone | [gutenberg.org/ebooks/54221](https://www.gutenberg.org/ebooks/54221) (`.epub.images`) | 2026-09-15 |
| `pg6934.epub` | The Radio Amateur's Hand Book | A. Frederick Collins | [gutenberg.org/ebooks/6934](https://www.gutenberg.org/ebooks/6934) (`.epub.images`) | 2026-09-15 |
| `pg20848.epub` | An Elementary Study of Chemistry | William McPherson, William Edwards | [gutenberg.org/ebooks/20848](https://www.gutenberg.org/ebooks/20848) (`.epub.images`) | 2026-09-15 |
| `pg2009.epub` | The Origin of Species by Means of Natural Selection (6th ed.) | Charles Darwin | [gutenberg.org/ebooks/2009](https://www.gutenberg.org/ebooks/2009) (`.epub.noimages`) | 2026-07-16 |
| `test_tables_torture.epub` | Table torture fixture | Jeroen Vervaeke | [crosspoint-reader#2533](https://github.com/crosspoint-reader/crosspoint-reader/pull/2533) | 2026-07-24 |

## Why these fixtures

- **pg30155-images** — technical English prose with Greek letters as *text*
  (Δ, α, β, λ, μ, π, ρ, σ, φ, ω — exercises the Greek supplement reading
  faces inside ordinary English body text), a table, heavy General
  Punctuation use, and 63 `<img>` figures/equations (~0.9 MB of the file). It
  is also the standard mid-book, image-bearing TTFR corpus; see
  [`docs/ttfr.md`](../../docs/ttfr.md).
- **pg2009** — the typography-rich English classic: the heaviest General
  Punctuation use of the candidates surveyed (em dashes, curly quotes,
  ellipses) plus three tables (table decoding path).

- **pg54221**, **pg6934**, **pg20848** — the website demo set: electrical,
  radio, and chemistry textbooks with many figures (JPEG and PNG) and
  tables (element and wire-gauge grids, lists of figures).

The Gutenberg books are DEFLATE-compressed ZIPs, so the flow tests cover
the inflate path (the synthetic in-memory fixture is STORE-only).

`test_tables_torture.epub` covers narrow six-column wrapping, page-spanning
tables, captions, wide-table fallback, a giant cell, nested tables, a normal
content-fit grid, and colspan. SHA-256:
`8c8f59167e1bb81ab464fe403bdbca74097061c3f530f55673dae48c01adb70a`.

## License

All Gutenberg titles are in the public domain in the United States and carry
the Project Gutenberg License in each EPUB. The table fixture was authored for
the linked pull request and contains only synthetic test text.
