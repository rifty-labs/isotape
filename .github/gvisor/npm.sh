#!/usr/bin/env bash
# Runs tests of the npm package in this container, without those in left-out-npm.txt: npm.sh <names of files in packages/isotape/test>
set -euo pipefail
cd "$(dirname "$0")/../.."
[[ $(uname -r) == *-gvisor ]] || { echo "this is not gVisor"; exit 1; }
skip=()
while IFS='|' read -r name _; do
  # Each is a regular expression for Node, and none of the names has a sign that means something there.
  [[ $name == "#"* ]] || skip+=(--test-skip-pattern "^${name% }\$")
done < .github/gvisor/left-out-npm.txt
exec node --test "${skip[@]}" $(printf 'packages/isotape/test/%s.test.ts ' "$@")
