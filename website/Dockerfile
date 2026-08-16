FROM python:3.13-slim-bookworm@sha256:00faa2debb87529f9f0764e9491d8ba400a3678976616c3bd7cb193745ac20d1 AS release-files

WORKDIR /site
COPY scripts/web_release.py ./scripts/web_release.py
COPY public ./public
RUN python3 scripts/web_release.py check public/firmware

FROM rust:1.97.1-slim-bookworm@sha256:2775a09d208ff0d7c1f50490c45b62db929e87ba1dcbc3f2132ac71a704bcdd3 AS builder

WORKDIR /app
RUN rustup target add wasm32-unknown-unknown \
    && cargo install wasm-bindgen-cli --version 0.2.127 --locked
COPY Cargo.toml Cargo.lock ./
COPY flasher/Cargo.toml ./flasher/Cargo.toml
COPY src ./src
COPY flasher/src ./flasher/src
RUN cargo build --locked --release \
    && cargo build --locked --release -p ferris-reader-web-flasher --target wasm32-unknown-unknown \
    && wasm-bindgen --target web --out-dir /wasm target/wasm32-unknown-unknown/release/ferris_reader_web_flasher.wasm

FROM debian:bookworm-slim@sha256:abd67ffcfa541b485a3dff59865ab629aa048a6c613e639d36e7456b0b229241

WORKDIR /app
COPY --from=builder /app/target/release/ferris-reader-website /usr/local/bin/ferris-reader-website
COPY --from=release-files /site/public ./public
COPY --from=builder /wasm ./public/wasm

ENV BIND=0.0.0.0:8080
EXPOSE 8080
USER 65532:65532

ENTRYPOINT ["ferris-reader-website"]
