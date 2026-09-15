FROM rust:1.97.1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder

# Built from the repository root (`docker build -f website/Dockerfile .`): the
# live emulator's wasm crate path-depends on crates/, whose manifests inherit
# from the root workspace, so the root Cargo.toml and every member come along.
WORKDIR /app
RUN rustup target add wasm32-unknown-unknown \
    && cargo install wasm-bindgen-cli --version 0.2.127 --locked
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY website/Cargo.toml website/Cargo.lock ./website/
COPY website/emulator/Cargo.toml ./website/emulator/Cargo.toml
COPY website/flasher/Cargo.toml ./website/flasher/Cargo.toml
COPY website/src ./website/src
COPY website/emulator/src ./website/emulator/src
COPY website/flasher/src ./website/flasher/src
WORKDIR /app/website
RUN cargo build --locked --release \
    && cargo build --locked --release -p ferris-reader-web-flasher -p ferris-reader-web-emulator --target wasm32-unknown-unknown \
    && wasm-bindgen --target web --out-dir /wasm target/wasm32-unknown-unknown/release/ferris_reader_web_flasher.wasm \
    && wasm-bindgen --target web --out-dir /wasm target/wasm32-unknown-unknown/release/ferris_reader_web_emulator.wasm

FROM debian:bookworm-slim@sha256:abd67ffcfa541b485a3dff59865ab629aa048a6c613e639d36e7456b0b229241

WORKDIR /app
COPY --from=builder /app/website/target/release/ferris-reader-website /usr/local/bin/ferris-reader-website
# The firmware is not baked in: the server reads the promoted release from the
# object store named by S3_ENDPOINT (see README.md).
COPY website/public ./public
COPY --from=builder /wasm ./public/wasm
# The live emulator's books: the same corpus the tests use.
COPY testdata/books ./library

ENV BIND=0.0.0.0:8080
ENV LIBRARY_DIR=/app/library
EXPOSE 8080
USER 65532:65532

ENTRYPOINT ["ferris-reader-website"]
