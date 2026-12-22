# syntax=docker/dockerfile:1
# The builder runs on the build machine's platform and cross-compiles, so multi-arch
# images build without emulation.
FROM --platform=$BUILDPLATFORM rust:1.100-slim-bookworm AS build
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && echo "$arch-unknown-linux-gnu" > /target \
 && rustup target add "$(cat /target)" \
 && apt-get update \
 && apt-get install -y --no-install-recommends "crossbuild-essential-$TARGETARCH" \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY data ./data
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
RUN --mount=type=cache,id=registry-$TARGETARCH,target=/usr/local/cargo/registry \
    --mount=type=cache,id=target-$TARGETARCH,target=/src/target \
    target="$(cat /target)" \
 && cargo build --release --locked --bin cloudflare-mcp --target "$target" \
 && cp "target/$target/release/cloudflare-mcp" /cloudflare-mcp

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /cloudflare-mcp /cloudflare-mcp
EXPOSE 8080
USER nonroot:nonroot
ENTRYPOINT ["/cloudflare-mcp"]
