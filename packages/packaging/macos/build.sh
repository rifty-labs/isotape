#!/usr/bin/env bash
# Builds the worker for macOS on Apple silicon as it is shipped, and takes its symbols off:
#
#   target/package/darwin-arm64/isotape-worker       for the package
#   target/package/darwin-arm64/isotape-worker.dSYM  the symbols, to read a crash report with
set -euo pipefail
cd "$(dirname "$0")/../../.."

# The sandbox needs 15.8, but the worker starts on every 15: then it can say itself what is wrong.
export MACOSX_DEPLOYMENT_TARGET=15.0
export CARGO_TARGET_DIR=target/package CARGO_PROFILE_RELEASE_DEBUG=line-tables-only
# Paths of this machine would end up in the program.
export RUSTFLAGS="--remap-path-prefix=$PWD=/isotape --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"

rustup toolchain install # The one of rust-toolchain.toml.
cargo build --locked --release -p isotape-worker
built=target/package/release/isotape-worker out=target/package/darwin-arm64
rm -rf $out && mkdir -p $out
dsymutil -o $out/isotape-worker.dSYM $built
cp $built $out/isotape-worker
strip $out/isotape-worker
# Apple silicon starts no program without a signature. This one names nobody; `strip` broke the one of the linker.
codesign --force --sign - --identifier isotape-worker $out/isotape-worker
node packages/packaging/src/check-worker.ts darwin-arm64 $out/isotape-worker
