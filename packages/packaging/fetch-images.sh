#!/usr/bin/env bash
# Fetches images before a test needs them: fetch-images.sh <image>...
#
# A registry that gives no answer says nothing about isotape. So this asks again, a few times, and only for the image: no test is
# in here, and none is run a second time.
#
# PAUSES are the seconds between the tries.
set -euo pipefail
read -ra pauses <<< "${PAUSES-5 15 45}"

fetch() {
  local pause
  for pause in ${pauses[@]+"${pauses[@]}"}; do
    docker pull --quiet "$1" && return
    echo "No $1 yet. Next try in $pause s." >&2
    sleep "$pause"
  done
  docker pull --quiet "$1" && return
  echo "The registry did not deliver $1. No test has run with it." >&2
  return 1
}

running=()
for image in "$@"; do
  fetch "$image" &
  running+=($!)
done
failed=0
for one in "${running[@]}"; do
  wait "$one" || failed=1
done
exit $failed
