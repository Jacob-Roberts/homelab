# Builds on the (amd64) build host and cross-compiles for arm64, which is much
# faster than emulating the whole Rust build under QEMU.
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1.100-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS build
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /rust-target ;; \
      arm64) echo aarch64-unknown-linux-gnu > /rust-target \
             && apt-get update \
             && apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
             && rm -rf /var/lib/apt/lists/* ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && rustup target add "$(cat /rust-target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
WORKDIR /src
# rust-toolchain.toml is deliberately not copied: the image already pins the
# same toolchain, and copying it would make rustup download components.
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --target "$(cat /rust-target)" \
    && cp "target/$(cat /rust-target)/release/cf-token-rotator" /cf-token-rotator

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
# Static OCI labels for local builds. CI sets these plus created, revision,
# version and base.* (see .github/workflows/cf-token-rotator.yaml).
LABEL org.opencontainers.image.title="cf-token-rotator" \
      org.opencontainers.image.description="Rotates Cloudflare API tokens, distributes them via Infisical, reloads consumers and revokes the old tokens." \
      org.opencontainers.image.source="https://github.com/Jacob-Roberts/homelab" \
      org.opencontainers.image.url="https://github.com/Jacob-Roberts/homelab/tree/main/tools/cf-token-rotator" \
      org.opencontainers.image.documentation="https://github.com/Jacob-Roberts/homelab/blob/main/tools/cf-token-rotator/README.md" \
      org.opencontainers.image.licenses="MIT"
COPY --from=build /cf-token-rotator /cf-token-rotator
USER 65532:65532
ENTRYPOINT ["/cf-token-rotator"]
