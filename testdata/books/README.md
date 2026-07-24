# Test-book corpus

EPUB fixtures for the emulator snapshot tests
(`crates/ferris-emulator/tests/book_snapshots.rs`). Published books are
unmodified Project Gutenberg downloads; synthetic regression books are kept
small and purpose-built. Never add personal-library books here.

## Provenance

| File | Title | Author | Source | Retrieved |
| --- | --- | --- | --- | --- |
| `pg30155-images.epub` | Relativity: The Special and General Theory | Albert Einstein | [gutenberg.org/ebooks/30155](https://www.gutenberg.org/ebooks/30155) (`.epub.images`) | 2026-07-16 |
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

The two Gutenberg books are DEFLATE-compressed ZIPs, so the flow tests cover
the inflate path (the synthetic in-memory fixture is STORE-only).

`test_tables_torture.epub` covers narrow six-column wrapping, page-spanning
tables, captions, wide-table fallback, a giant cell, nested tables, a normal
content-fit grid, and colspan. SHA-256:
`8c8f59167e1bb81ab464fe403bdbca74097061c3f530f55673dae48c01adb70a`.

## License

The Gutenberg titles are in the public domain in the United States and carry
the Project Gutenberg License in each EPUB. The table fixture was authored for
the linked pull request and contains only synthetic test text.
