FROM node:24-trixie-slim AS ui
WORKDIR /ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci
COPY ui/ ./
RUN npm run build

FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev gcc g++ make cmake perl
ADD --checksum=sha256:6de0005fc0d414551da45d679bca258565d521ff8ee51c9da10ceed6b957a033 \
    https://github.com/rust-secure-code/cargo-auditable/releases/download/v0.7.8/cargo-auditable-x86_64-unknown-linux-musl.tar.xz /tmp/cargo-auditable.tar.xz
RUN tar -xJf /tmp/cargo-auditable.tar.xz -C /usr/local/cargo/bin --strip-components=1 \
      cargo-auditable-x86_64-unknown-linux-musl/cargo-auditable
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY migrations/ migrations/
COPY schema/ schema/
RUN cargo auditable build --release --locked

FROM ghcr.io/dorskfr/base-static:debian13@sha256:1306fdf38923aadcb4d7c4d16d4ffc7e88056f864a623707643fc891735db52c
COPY --from=builder /app/target/release/hmm-server /usr/local/bin/hmm-server
COPY --from=ui /ui/dist /usr/share/hmm-server/ui
USER 65532:65532
EXPOSE 8080 8081
CMD ["hmm-server"]
