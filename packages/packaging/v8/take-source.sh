#!/usr/bin/env bash
# Puts the sources of our V8 into a new or empty folder, and fails if they are not exactly the ones source.env names.
#
#   take-source.sh <folder>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
source "$here/source.env"

git init -q "$1"
cd "$1"
git fetch -q --depth 1 https://chromium.googlesource.com/v8/v8 "refs/tags/$V8"
git checkout -q --detach FETCH_HEAD
is() { # what, found, expected
  [ "$2" = "$3" ] || { echo "$1 is $2, and source.env has $3" >&2; exit 1; }
}
is "the commit of V8's tag $V8" "$(git rev-parse HEAD)" "$V8_COMMIT"
git apply --index "$here"/patches/*.patch
is "the tree of V8 with the patches" "$(git write-tree)" "$V8_TREE"
number=$(awk '/#define V8_(MAJOR_VERSION|MINOR_VERSION|BUILD_NUMBER|PATCH_LEVEL) /{printf "%s%s", dot, $3; dot = "."}' include/v8-version.h)
is "the number in v8-version.h" "$number" "$V8"
