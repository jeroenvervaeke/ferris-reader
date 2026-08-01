# Ferris Reader website

The site is self-contained under `website/` and served by a minimal Axum binary.

Run locally:

```bash
cargo run
```

Open <http://127.0.0.1:8080/>. Override the listener or static directory with
`BIND` and `PUBLIC_DIR`.

Run with Docker from this directory:

```bash
docker build -t ferris-reader-website .
docker run --rm -p 8080:8080 ferris-reader-website
```

The hero uses the annotated instrument drawing of the X3.

The flasher and emulator calls to action are intentionally non-functional in
this design prototype. Benchmark bars are visibly marked as placeholders.
