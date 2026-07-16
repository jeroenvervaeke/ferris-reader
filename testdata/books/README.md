# Test-book corpus

Public-domain EPUB fixtures for the emulator snapshot tests
(`crates/ferris-emulator/tests/book_snapshots.rs`). Every file is an
unmodified download from Project Gutenberg; never add personal-library books
here.

## Provenance

| File | Title | Author | Source | Retrieved |
| --- | --- | --- | --- | --- |
| `pg30155-images.epub` | Relativity: The Special and General Theory | Albert Einstein | [gutenberg.org/ebooks/30155](https://www.gutenberg.org/ebooks/30155) (`.epub.images`) | 2026-07-16 |
| `pg2009.epub` | The Origin of Species by Means of Natural Selection (6th ed.) | Charles Darwin | [gutenberg.org/ebooks/2009](https://www.gutenberg.org/ebooks/2009) (`.epub.noimages`) | 2026-07-16 |

## Why these two

- **pg30155-images** — technical English prose with Greek letters as *text*
  (Δ, α, β, λ, μ, π, ρ, σ, φ, ω — exercises the Greek supplement reading
  faces inside ordinary English body text), a table, heavy General
  Punctuation use, and 63 `<img>` figures/equations (~0.9 MB of the file).
  The decoder currently drops `<img>` blocks, so the images exercise
  graceful degradation today and become a ready-made fixture when image
  rendering lands.
- **pg2009** — the typography-rich English classic: the heaviest General
  Punctuation use of the candidates surveyed (em dashes, curly quotes,
  ellipses) plus three tables (table flattening path).

Both are DEFLATE-compressed ZIPs, so the flow tests cover the inflate
path (the synthetic in-memory fixture is STORE-only).

## License

The text of each title is in the public domain in the United States. The
files are distributed by Project Gutenberg under the Project Gutenberg
License, whose full terms are embedded in each EPUB; the files are committed
unmodified, license text included. See
<https://www.gutenberg.org/policy/license.html>.
