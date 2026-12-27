#!/bin/sh
# THROWAWAY. build.sh <folder> name=commit …  A checkout and a worker for each, all in that folder.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
folder=$1; shift
mkdir -p "$folder/sides" "$folder/workers"
folder=$(cd "$folder" && pwd)
for side in "$@"; do
  name=${side%%=*}
  [ -e "$folder/workers/$name" ] && continue
  git -C "$here" worktree add -q --detach "$folder/sides/$name" "${side#*=}"
  (cd "$folder/sides/$name" && CARGO_TARGET_DIR="$folder/target" cargo build --locked --release -q -p isotape-worker)
  cp "$folder/target/release/isotape-worker" "$folder/workers/$name"
done
# With HARNESS=<side>: the bench program of that side too, for the engine of bare V8.
if [ -n "${HARNESS:-}" ]; then
  (cd "$folder/sides/$HARNESS" && CARGO_TARGET_DIR="$folder/target" cargo build --locked --release -q -p isotape-bench)
  cp "$folder/target/release/isotape-bench" "$folder/isotape-bench"
fi
(cd "$here" && rustc --edition 2024 -O -o "$folder/memory" series/memory.rs)
