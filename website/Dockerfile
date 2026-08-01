FROM rust:1.95-slim-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --locked --release

FROM debian:bookworm-slim

WORKDIR /app
COPY --from=builder /app/target/release/ferris-reader-website /usr/local/bin/ferris-reader-website
COPY public ./public

ENV BIND=0.0.0.0:8080
EXPOSE 8080
USER 65532:65532

ENTRYPOINT ["ferris-reader-website"]
