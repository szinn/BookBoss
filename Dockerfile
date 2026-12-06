FROM rust:1@sha256:81a87d0b3d296888fc77f27fa8cd09a17b211a77f029254cbd6e67d148ec4539 AS chef

ARG TARGETARCH

# Map the BuildKit target architecture to the musl Rust target and the
# matching tailwindcss release asset (+ its sha256). Later stages read these
# files, so every stage stays architecture-agnostic.
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-musl > /rust-target; \
             echo tailwindcss-linux-x64 > /tailwind-asset; \
             echo 39e8d4e24b3c83b0a6e69e100a972fbc75d5fef8dce47b3ddac3cf92dea81fe3 > /tailwind-sha256 ;; \
      arm64) echo aarch64-unknown-linux-musl > /rust-target; \
             echo tailwindcss-linux-arm64 > /tailwind-asset; \
             echo d87e6486bb3f70b04ef1dcaacc4ee6548a5a15fbf521b31bc24d2c774f68a951 > /tailwind-sha256 ;; \
      *) echo "Unsupported TARGETARCH: '$TARGETARCH' (expected amd64 or arm64)" >&2; exit 1 ;; \
    esac

# cc-built crates targeting aarch64 musl look for aarch64-linux-musl-gcc first.
ENV CC_aarch64_unknown_linux_musl=musl-gcc

RUN apt-get update && apt-get install -y --no-install-recommends musl-tools pkg-config && rm -rf /var/lib/apt/lists/*

RUN cargo install cargo-chef --locked
RUN rustup target add "$(cat /rust-target)"

# Install protobuf-compiler
RUN apt-get update && \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    binutils \
    build-essential \
    curl \
    mold \
    musl-tools \
    pkg-config \
    protobuf-compiler && \
    rm -rf /var/lib/apt/lists/*

RUN cargo install dioxus-cli --locked --version 0.7.3

RUN curl -fsSL -o /usr/local/bin/tailwindcss \
    "https://github.com/tailwindlabs/tailwindcss/releases/download/v4.2.1/$(cat /tailwind-asset)" && \
    echo "$(cat /tailwind-sha256)  /usr/local/bin/tailwindcss" | sha256sum -c - && \
    chmod +x /usr/local/bin/tailwindcss

WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder-web
COPY --from=planner /app/recipe.json recipe.json

# Build deps layer (cached)
RUN cargo chef cook --release --target "$(cat /rust-target)" --recipe-path recipe.json

COPY . .

RUN tailwindcss -i ./crates/frontend/assets/input.css -o ./crates/frontend/assets/tailwind.css

# Build web client
RUN /usr/local/cargo/bin/dx bundle --web --package bookboss --release

FROM chef AS builder-server
COPY --from=planner /app/recipe.json recipe.json

# Build deps layer (cached)
RUN cargo chef cook --release --target "$(cat /rust-target)" --recipe-path recipe.json

COPY . .

RUN tailwindcss -i ./crates/frontend/assets/input.css -o ./crates/frontend/assets/tailwind.css

# Build actual binary
RUN /usr/local/cargo/bin/dx bundle --server --package bookboss --release --target "$(cat /rust-target)"

# Sanity check: should say "not a dynamic executable"
RUN ldd target/dx/bookboss/release/web/bookboss || true

FROM ubuntu:latest@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd AS certs
RUN groupadd --gid 1234 bookboss && useradd -g 1234 -M -u 1234 -s /usr/sbin/nologin bookboss
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates
RUN update-ca-certificates

FROM scratch
ARG TARGETPLATFORM
ARG TARGETARCH
ARG TARGETOS
COPY --from=certs /etc/passwd /etc/passwd
COPY --from=certs /etc/group /etc/group
COPY --from=certs /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder-web /app/target/dx/bookboss/release/web/public /app/public
COPY --from=builder-web /app/target/dx/bookboss/release/web/.manifest.json /app
COPY --from=builder-server /app/target/dx/bookboss/release/web/bookboss /app

LABEL tech.zinn.image.target_platform=$TARGETPLATFORM
LABEL tech.zinn.image.target_architecture=$TARGETARCH
LABEL tech.zinn.image.target_os=$TARGETOS

LABEL org.opencontainers.image.source="https://github.com/szinn/BookBoss"
LABEL org.opencontainers.image.description="Take Control Of Your Digital Library"

WORKDIR /app
VOLUME [ /library ]
USER bookboss
ENTRYPOINT [ "/app/bookboss", "server" ]
