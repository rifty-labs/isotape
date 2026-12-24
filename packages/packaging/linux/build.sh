#!/usr/bin/env bash
# Builds the worker for linux-x64 as it is shipped, against the C library of 2018 (glibc 2.28), and takes its symbols off:
#
#   target/package/linux-x64/isotape-worker        for the package
#   target/package/linux-x64/isotape-worker.debug  the symbols, to read a crash report with
#
# Needs Docker and rustup. LIMITS holds more options for `docker run`, such as "--memory 6g --cpus 6".
set -euo pipefail
cd "$(dirname "$0")/../../.."

# quay.io/pypa/manylinux_2_28_x86_64:2026.12.19-1. AlmaLinux 8 with a newer gcc: what is linked here cannot ask for a
# newer glibc. By digest, so that this changes only with a commit.
IMAGE=quay.io/pypa/manylinux_2_28_x86_64@sha256:70ef1f19865cfe172f19bc340a8937d119f29a00822803ae3f1880a6e5ae4de7

rustup toolchain install # The one of rust-toolchain.toml.
mkdir -p target/package "$HOME/.cargo/registry"
# The paths in the container are the same on every machine: they end up in the program.
# shellcheck disable=SC2086
docker run --rm --init ${LIMITS:-} -u "$(id -u):$(id -g)" \
  -v "${RUSTUP_HOME:-$HOME/.rustup}:/rustup:ro" -v "${CARGO_HOME:-$HOME/.cargo}:/cargo" -v "$PWD:/isotape" -w /isotape \
  -e HOME=/tmp -e RUSTUP_HOME=/rustup -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=target/package \
  -e CARGO_PROFILE_RELEASE_DEBUG=line-tables-only -e RUSTY_V8_ARCHIVE_SHA256 \
  "$IMAGE" bash -euc '
    /cargo/bin/cargo build --locked --release -p isotape-worker
    built=target/package/release/isotape-worker out=target/package/linux-x64
    rm -rf $out && mkdir $out
    objcopy --only-keep-debug $built $out/isotape-worker.debug
    objcopy --strip-all --add-gnu-debuglink=$out/isotape-worker.debug $built $out/isotape-worker
  '
node packages/packaging/src/check-worker.ts linux-x64 target/package/linux-x64/isotape-worker
