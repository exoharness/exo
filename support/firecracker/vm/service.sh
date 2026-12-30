#!/bin/bash
set -euo pipefail

if ! blkid /dev/vdb > /dev/null; then
  mkfs.xfs -q -m reflink=1 /dev/vdb
fi
mount -o noatime /dev/vdb /var/lib/exo
# No microVM survives a restart, and its saved PID may now be another process.
find /var/lib/exo -path '*/root/firecracker.pid' -delete
install -d -m 0755 /var/lib/exo/firecracker
install -m 0644 /usr/local/share/exo-firecracker/* /var/lib/exo/firecracker/
sysctl -qw net.ipv4.ip_forward=1
exec socat -t 10 VSOCK-LISTEN:3,fork EXEC:/usr/local/bin/firecracker-bridge
