#!/usr/bin/env bash
# Puts gVisor beside the usual runtime of Docker: `docker run --runtime=runsc`. For a machine that is thrown away: wants root.
set -euo pipefail
RELEASE=20261228.0
HASH=4f1d599f3e72167a983111f6754be2915d649c90efba0dcd647b9096a8ba11132ea4a7f0ff956415e1a3315f41ac2e81fe231a8ac588da30cb5089c3a1c0b4a8
cd "$(mktemp -d)"
curl -sSfO --retry 3 "https://storage.googleapis.com/gvisor/releases/release/$RELEASE/x86_64/gvisor.tar.zstd"
echo "$HASH  gvisor.tar.zstd" | sha512sum -c
sudo mkdir -p /opt/gvisor
sudo tar --zstd -xf gvisor.tar.zstd -C /opt/gvisor
runsc=$(find /opt/gvisor -name runsc -type f | head -1)
"$runsc" --version
sudo "$runsc" install
sudo systemctl restart docker
