# Starts Linux 4.18 in a virtual machine: a container has the kernel of its host.
FROM debian:12-slim
RUN apt-get update && apt-get install -y --no-install-recommends qemu-system-x86 rpm2cpio cpio busybox-static curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*
# The first kernel of RHEL 8, as CentOS built it.
RUN curl --fail --silent --show-error --location --output kernel.rpm \
      https://vault.centos.org/8.0.1905/BaseOS/x86_64/os/Packages/kernel-core-4.18.0-80.1.2.el8_0.x86_64.rpm \
 && echo "b38fd02fbb2b51afdefde387d16b24ebd8c40f7a6f4c2f13592746819d075453  kernel.rpm" | sha256sum --check \
 && rpm2cpio kernel.rpm | cpio --extract --make-directories --quiet './lib/modules/*/vmlinuz' \
 && mv lib/modules/*/vmlinuz /vmlinuz && rm kernel.rpm
COPY start.sh /
ENTRYPOINT ["/start.sh"]
