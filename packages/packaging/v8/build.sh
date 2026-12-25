#!/usr/bin/env bash
# Builds V8 with the settings of rusty_v8's release, from the sources of source.env, for the system it runs on. One thing is
# newer than there: the libclang that makes the bindings. It is the one that this V8 names, and gives a few names another way.
#
#   build.sh <ptrcomp|plain> <new folder for the result> <new folder to work in>
#
# Takes one to two hours on a runner of GitHub. The path of the third folder can get into the result, so two builds give
# the same bytes only if it is the same.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
source "$here/source.env"
kind=$1 out=$2 work=$3
mkdir "$out" "$work"
out=$(cd "$out" && pwd) work=$(cd "$work" && pwd)

case $kind in
  ptrcomp) features=(--features v8_enable_pointer_compression) name=_ptrcomp ;;
  plain) features=() name= ;;
  *) echo "ptrcomp or plain, not $kind" >&2; exit 64 ;;
esac
# The build has no network: whatever it takes is here before. docs/v8-bump.md says what of it nobody has compared.
case $(uname -sm) in
  "Linux x86_64") target=x86_64-unknown-linux-gnu offline=(unshare --map-current-user --net) ;;
  "Darwin arm64") target=aarch64-apple-darwin offline=(sandbox-exec -p '(version 1)(allow default)(deny network*)') ;;
  *) echo "no V8 of ours for $(uname -sm)" >&2; exit 64 ;;
esac
name=${name}_release_$target

rusty=$work/rusty_v8
git init -q "$rusty"
cd "$rusty"
# By its tag: for a hash GitHub also gives commits that are only in somebody's fork.
git fetch -q --depth 1 https://github.com/denoland/rusty_v8.git "refs/tags/v$CRATE"
git checkout -q --detach FETCH_HEAD
found=$(git rev-parse HEAD)
[ "$found" = "$RUSTY_V8" ] || { echo "the commit of rusty_v8's tag v$CRATE is $found, and source.env has $RUSTY_V8" >&2; exit 1; }
# The commit of each library is in the one of rusty_v8. Only V8 is another one.
git config submodule.v8.update none
./tools/clone_submodules.sh
rm -rf v8
"$here/take-source.sh" v8
python3 -I "$here/fetch-tools.py" "$rusty" "$work/tools"

built=$rusty/target/$target/release
mkdir -p "$built"
mv "$work/tools/clang" "$built/clang"
# By this file rusty_v8 knows that it need not download the compiler.
python3 -c 'import sys; sys.path.insert(0, "tools/clang/scripts"); import update; print(update.PACKAGE_VERSION, end="")' \
  > "$built/clang/cr_build_revision"
resources=$("$built/clang/bin/clang" -print-resource-dir)
libclang=$(find "$rusty/third_party/llvm-libclang" -name 'libclang.so*' -o -name libclang.dylib)
libclang=${libclang%%$'\n'*}
[ -n "$libclang" ] || { echo "there is no libclang in third_party/llvm-libclang" >&2; exit 1; }
if [ "$(uname)" = Darwin ]; then
  # Beside its compiler, libclang finds the headers of the compiler by itself. The other way fails here.
  cp "$libclang" "$built/clang/lib/"
  export LIBCLANG_PATH=$built/clang/lib
else
  LIBCLANG_PATH=$(dirname "$libclang")
  export LIBCLANG_PATH
  export RUSTY_V8_BINDGEN_RESOURCE_DIR=$resources BINDGEN_EXTRA_CLANG_ARGS="-isystem $resources/include"
  # Chromium's build files look for the headers of glib otherwise. V8 uses none of them.
  export GN_ARGS=use_glib=false
fi

cargo fetch --locked --target "$target"
export V8_FROM_SOURCE=1 PYTHON=python3 GN=$work/tools/gn NINJA=$work/tools/ninja
"${offline[@]}" python3 -c '
import socket
try: socket.create_connection(("1.1.1.1", 443), 5)
except OSError: pass
else: raise SystemExit("the build would have a network")'
"${offline[@]}" cargo build -vv --release --locked --offline --lib --target "$target" ${features[@]+"${features[@]}"} \
  > "$work/build.log" 2>&1 || { tail -150 "$work/build.log" >&2; exit 1; }

gzip -9nc "$built/gn_out/obj/librusty_v8.a" > "$out/librusty_v8$name.a.gz"
cp "$built/gn_out/src_binding.rs" "$out/src_binding$name.rs"
cp "$built/gn_out/args.gn" "$out/args$name.gn"
{
  echo "V8 $V8: https://chromium.googlesource.com/v8/v8 $V8_COMMIT, and patches/ of isotape. Its tree is $V8_TREE"
  echo "rusty_v8: https://github.com/denoland/rusty_v8 $RUSTY_V8, and in it:"
  git submodule foreach -q 'echo "$sm_path $(git config --get remote.origin.url) $(git rev-parse HEAD)"' | grep -v '^v8 '
  rustc --version
} > "$out/sources$name.txt"
