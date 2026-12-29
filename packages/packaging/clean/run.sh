#!/usr/bin/env bash
# Installs the packed packages on machines like those of users: in containers, without a network.
#
#   node packages/packaging/src/pack.ts --worker linux-x64=<file> --worker darwin-arm64=<file>
#   packages/packaging/clean/run.sh fetch # Not needed, but asks the registry again if an image does not come.
#   packages/packaging/clean/run.sh [row]...
#
# Yarn wants to see the packages of all systems. Without a Mac, any file will do for the second one.
# LIMITS holds more options for `docker run`.
set -euo pipefail
cd "$(dirname "$0")"

# The oldest Node that packages/isotape/package.json allows, on Debian 12.
DEBIAN=node:24.14.1-bookworm-slim@sha256:b506e7321f176aae77317f99d67a24b272c1f09f1d10f1761f2773447d8da26c
ALPINE=node:24.14.1-alpine@sha256:8510330d3eb72c804231a834b1a8ebb55cb3796c3e4431297a24d246b8add4d5
# Nodes that are too old. The first has the fewest functions: the package must not need more only to load.
OLD_NODES=(
  node:16.20.2-bookworm-slim@sha256:89061680359f5d9103d24f0066e2c96a8018c24d5c4fe8eb8d59d16dd4ab64ba
  node:20.20.2-bookworm-slim@sha256:2cf067cfed83d5ea958367df9f966191a942351a2df77d6f0193e162b5febfc0
  node:22.22.2-bookworm-slim@sha256:9f6d5975c7dca860947d3915877f85607946403fc55349f39b4bc3688448bb6e
)
# The oldest glibc, 2.28, and a new one.
OLD=almalinux:8@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342
NEW=fedora:44@sha256:15da97ed9aa94dd3d92c3925eb89520f6c80e07ea7ee24cba848d1f8b6912b3e

if [ "${1:-}" = fetch ]; then
  exec ../fetch-images.sh "$DEBIAN" "$ALPINE" "${OLD_NODES[@]}" "$OLD" "$NEW" "$(sed -n 's/^FROM //p' old-kernel/Dockerfile)"
fi

packages=$(mktemp -d)
trap 'rm -rf "$packages"' EXIT
cp ../dist/*.tgz "$packages"
chmod -R a+rX "$packages"

# try <image> <node image> <test> [option of docker run]...
# Only the tarballs and the tests go in: nothing of the workspace.
try() {
  local image test=$3
  image=$(docker build --quiet --build-arg BASE="$1" --build-arg NODE="$2" .)
  shift 3
  # shellcheck disable=SC2086
  # On two processors: with many, the C library is through with its questions before the sandbox closes.
  docker run --rm --init --network none --cpuset-cpus 0,1 ${LIMITS:-} -v "$packages:/packages:ro" -v "$PWD:/clean:ro" "$@" "$image" \
    node --test --test-reporter=spec "/clean/$test.test.ts"
}

# The program of each older Node, by its version, in a folder for the container.
old_node() {
  local image version container
  nodes=$(mktemp -d)
  trap 'rm -rf "$nodes"' EXIT # A row runs in a shell of its own.
  chmod a+rx "$nodes"
  for image in "${OLD_NODES[@]}"; do
    version=${image#node:}
    container=$(docker create "$image")
    docker cp --quiet "$container:/usr/local/bin/node" "$nodes/${version%%-*}"
    docker rm "$container" > /dev/null
  done
  try "$DEBIAN" "$DEBIAN" old-node -v "$nodes:/old-nodes:ro"
}

# The same on Linux 4.18, in a virtual machine. Needs /dev/kvm.
old_kernel() {
  local machine user root
  user=$(docker build --quiet --build-arg BASE="$OLD" --build-arg NODE="$DEBIAN" .)
  machine=$(docker build --quiet old-kernel)
  root=$(docker create "$user")
  docker cp --quiet "$packages/." "$root:/packages"
  docker cp --quiet . "$root:/clean"
  docker export "$root" > "$packages/root.tar"
  docker rm "$root" > /dev/null
  # shellcheck disable=SC2086
  docker run --rm --init --network none ${LIMITS:-} --device /dev/kvm \
    -v "$packages/root.tar:/root.tar:ro" -v "$PWD/old-kernel/init:/guest-init:ro" "$machine" | tee "$packages/kernel.out"
  # A machine has no exit code.
  grep -q "^4\.18\." "$packages/kernel.out" && grep -q "^exit code: 0" "$packages/kernel.out"
}

row() {
  case $1 in
    installs) try "$DEBIAN" "$DEBIAN" installs ;;
    refuses) try "$DEBIAN" "$DEBIAN" refuses ;;
    musl) try "$ALPINE" "$ALPINE" musl ;;
    old-glibc) try "$OLD" "$DEBIAN" installs -e ONLY=npm ;;
    new-glibc) try "$NEW" "$DEBIAN" installs -e ONLY=npm ;;
    old-kernel) old_kernel ;;
    old-node) old_node ;;
    hardened) try "$DEBIAN" "$DEBIAN" sandbox --cap-drop ALL --security-opt no-new-privileges --read-only --tmpfs /tmp:exec ;;
    no-seccomp) try "$DEBIAN" "$DEBIAN" sandbox -e SECCOMP=refused --security-opt "seccomp=$PWD/no-seccomp.json" ;;
    *) echo "There is no row $1." >&2; return 64 ;;
  esac
}

[ $# -gt 0 ] || set -- installs refuses musl old-glibc new-glibc old-kernel old-node hardened no-seccomp
# All at once: they wait for the disk more than for a processor.
declare -A running
for name in "$@"; do
  row "$name" > "$packages/$name.log" 2>&1 &
  running[$name]=$!
done
failed=()
for name in "$@"; do
  wait "${running[$name]}" || failed+=("$name")
  echo "== $name"
  cat "$packages/$name.log"
done
[ ${#failed[@]} -eq 0 ] || { echo "failed: ${failed[*]}" >&2; exit 1; }
