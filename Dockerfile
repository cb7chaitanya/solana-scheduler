# Agave only ships x86_64 Linux builds, so build with --platform linux/amd64.
FROM rust:1.99.1-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends bzip2 ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL https://github.com/anza-xyz/agave/releases/download/v4.5.0/solana-release-x86_64-unknown-linux-gnu.tar.bz2 \
  | tar -xj -C /opt
ENV PATH="/opt/solana-release/bin:${PATH}"

WORKDIR /work
