# Linux with Agave v4.5.0, for running the checks and the comparison anywhere Docker runs.
# Use it through scripts/docker.sh, which adds the settings the validator needs.

ARG AGAVE_VERSION=4.5.0
ARG AGAVE_COMMIT=889c59a6add6f8f9ee10aa604d8efd93cd788353
ARG TARGETARCH

FROM rust:1.99.1-slim AS base
RUN apt-get update \
 && apt-get install -y --no-install-recommends bzip2 ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

# Agave only releases x86_64 builds.
FROM base AS agave-amd64
ARG AGAVE_VERSION
RUN curl -fsSL "https://github.com/anza-xyz/agave/releases/download/v${AGAVE_VERSION}/solana-release-x86_64-unknown-linux-gnu.tar.bz2" \
  | tar -xj -C /opt

# Elsewhere, build the same version from source. This takes a long time.
FROM base AS agave-arm64
ARG AGAVE_VERSION
ARG AGAVE_COMMIT
RUN apt-get update \
 && apt-get install -y --no-install-recommends build-essential clang cmake libclang-dev \
      libprotobuf-dev libssl-dev libudev-dev llvm make pkg-config protobuf-compiler zlib1g-dev \
 && rm -rf /var/lib/apt/lists/*
# Link-time optimisation is off and jobs are limited, to fit in the memory Docker gets on a laptop.
# CI_COMMIT makes `--version` name the same source as the release.
RUN --mount=type=cache,target=/target \
    --mount=type=cache,target=/usr/local/cargo/registry \
    mkdir /tmp/agave \
 && curl -fsSL "https://github.com/anza-xyz/agave/archive/refs/tags/v${AGAVE_VERSION}.tar.gz" \
  | tar -xz -C /tmp/agave --strip-components=1 \
 && cd /tmp/agave \
 && CARGO_TARGET_DIR=/target CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_DEBUG=0 \
    CARGO_PROFILE_RELEASE_STRIP=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=5 CI_COMMIT=${AGAVE_COMMIT} \
    cargo build --release --locked -p agave-validator --bin solana-test-validator \
      -p solana-cli --bin solana -p solana-keygen --bin solana-keygen \
 && mkdir -p /opt/solana-release/bin \
 && cp /target/release/solana-test-validator /target/release/solana \
      /target/release/solana-keygen /opt/solana-release/bin/ \
 && rm -rf /tmp/agave

FROM agave-${TARGETARCH}
ENV PATH="/opt/solana-release/bin:${PATH}"
WORKDIR /work
