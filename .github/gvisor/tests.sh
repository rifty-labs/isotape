#!/usr/bin/env bash
# Runs test programs in this container, without those in left-out.txt: tests.sh <file with "folder program" in each line>
set -uo pipefail
cd "$(dirname "$0")/../.."
[[ $(uname -r) == *-gvisor ]] || { echo "this is not gVisor"; exit 1; }
# Two at a time: a program needs two to three times as long there to stop, and with more beside it some would not be in time.
export RUST_TEST_THREADS=2
skip=()
while read -r name _; do
  [[ -z $name || $name == "#"* ]] || skip+=(--skip "$name")
done < .github/gvisor/left-out.txt
failed=0
while read -r folder program; do
  echo "=== $program"
  (cd "$folder" && "$program" "${skip[@]}" < /dev/null) || failed=1
done < "$1"
exit $failed
