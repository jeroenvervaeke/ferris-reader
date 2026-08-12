FROM rust:1.95-slim-bookworm AS builder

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

FROM debian:bookworm-slim

WORKDIR /app
COPY --from=builder /app/target/release/ferris-reader-website /usr/local/bin/ferris-reader-website
COPY public ./public
COPY --from=builder /wasm ./public/wasm

ENV BIND=0.0.0.0:8080
EXPOSE 8080
USER 65532:65532

ENTRYPOINT ["ferris-reader-website"]
