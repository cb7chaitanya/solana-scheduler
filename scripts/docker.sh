#!/bin/bash
# Runs a command in Linux with Agave v4.5.0, for machines that do not have it.
# usage: scripts/docker.sh [command...]       (default: scripts/compare.sh)
# The first run downloads Agave, or on arm64 builds it from source, which takes about an hour.
set -euo pipefail
cd "$(dirname "$0")/.."

arch=$(docker version --format '{{.Server.Arch}}')
docker build -q -t solana-scheduler . >/dev/null

# Agave needs io_uring, which Docker's default security profile blocks, and many open files.
exec docker run --rm --init \
  --security-opt seccomp=unconfined --ulimit nofile=1000000:1000000 --ulimit memlock=-1 \
  -v "$PWD":/work -v "solana-scheduler-target-$arch":/target -e CARGO_TARGET_DIR=/target \
  -v "solana-scheduler-cargo-$arch":/usr/local/cargo/registry \
  solana-scheduler "${@:-scripts/compare.sh}"
