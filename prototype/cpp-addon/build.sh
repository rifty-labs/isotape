#!/usr/bin/env bash
set -euo pipefail
NODE_DIR="/home/user/.local/node/node-v24.16.0-linux-x64"
DIR="$(cd "$(dirname "$0")" && pwd)"
g++ -O3 -std=c++20 -shared -fPIC \
  -DBUILDING_NODE_EXTENSION \
  -I"$NODE_DIR/include/node" \
  "$DIR/v8_direct.cc" \
  -o "$DIR/v8_direct.node" \
  -lpthread
ls -lh "$DIR/v8_direct.node"
