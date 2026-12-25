#!/usr/bin/env bash
# From the artifacts of v8.yml, each build in the folders `v8-…-a` and `v8-…-b`, makes the files of a release. Fails if a build
# and its twin differ, or if there are other files than a release has.
#
#   release-files.sh <folder with the builds> <new folder for the release>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
source "$here/source.env"
[[ $TAG =~ ^v8-"$V8"(-[0-9]+)?$ ]] || { echo "TAG in source.env is $TAG, for V8 $V8" >&2; exit 1; }
mkdir "$2"
release=$(cd "$2" && pwd)
for one in "$1"/*-a; do
  diff -r "$one" "${one%-a}-b"
  for file in "$one"/*; do
    name=${file##*/}
    [ ! -e "$release/$name" ] || { echo "two builds have a file $name" >&2; exit 1; }
    cp "$file" "$release/"
  done
done
wanted=$(for target in aarch64-apple-darwin x86_64-unknown-linux-gnu; do
  for kind in ptrcomp_release release; do
    printf '%s\n' "args_${kind}_$target.gn" "librusty_v8_${kind}_$target.a.gz" "sources_${kind}_$target.txt" "src_binding_${kind}_$target.rs"
  done
done | LC_ALL=C sort)
diff <(cd "$release" && printf '%s\n' * | LC_ALL=C sort) - <<< "$wanted" ||
  { echo "the builds have other files than a release: < is there, > is wanted" >&2; exit 1; }

# The sources too: V8's tag stays, but Deno's branch does not. The same date for each file, so that the same bytes come out
# every time.
work=$(mktemp -d)
"$here/take-source.sh" "$work/v8"
sources=$release/v8-$V8-sources.tar.gz
git -C "$work/v8" archive --format=tar --mtime=2000-01-01T00:00:00Z "$V8_TREE" | gzip -9n > "$sources"
# Whoever unpacks it gets this tree, whatever .gitattributes says.
mkdir "$work/unpacked"
tar -xzf "$sources" -C "$work/unpacked"
git -C "$work/unpacked" init -q
git -C "$work/unpacked" add --all --force
[ "$(git -C "$work/unpacked" write-tree)" = "$V8_TREE" ] || { echo "the packed sources are not the tree of source.env" >&2; exit 1; }
rm -rf "${work:?}"

(cd "$release" && sha256sum -- * > SHA256SUMS)
cat "$release/SHA256SUMS"
if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "tag=$TAG" >> "$GITHUB_OUTPUT"; fi
