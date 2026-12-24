#!/bin/sh
# Runs /init of the file system in /root.tar on the old kernel. What it writes goes to the output; the last line of a
# good run is `exit code: 0`.
set -eu
mkdir /root-fs && tar -xf /root.tar -C /root-fs
cp /guest-init /root-fs/init
cp /bin/busybox /root-fs/busybox
(cd /root-fs && find . | cpio --create --format=newc --quiet) > /initramfs
rm -rf /root-fs
# The random numbers of the host: without them the first program that wants some waits for minutes.
exec timeout 120 qemu-system-x86_64 -accel kvm -cpu host -smp 4 -m 4096 -nodefaults -no-reboot -device virtio-rng-pci -display none -serial stdio \
  -kernel /vmlinuz -initrd /initramfs -append "console=ttyS0 quiet panic=-1 rdinit=/init"
