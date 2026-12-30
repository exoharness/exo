#!/bin/bash
# PID 1 of the macOS development VM: runs firecracker-vm-service, then powers off.
set -uo pipefail
export HOME=/root PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

finish() {
  exec 2> /dev/null
  kill -KILL -1
  # Dying jailed processes can hold the state disk after umount succeeds.
  for _ in {1..30}; do
    umount -a -t xfs
    [[ -d /sys/fs/xfs/vdb ]] || break
    sleep 0.1
  done
  sync
  echo o > /proc/sysrq-trigger
  sleep infinity
}

fail() {
  echo "firecracker-vm: $*"
  finish
}

mount -t proc proc /proc
mount -t sysfs sysfs /sys
mountpoint -q /dev || mount -t devtmpfs dev /dev
mkdir -p /dev/pts /dev/shm
mount -t devpts devpts /dev/pts
mount -t tmpfs tmpfs /dev/shm
mount -t tmpfs tmpfs /tmp
mount -t tmpfs tmpfs /run
mount -t cgroup2 cgroup2 /sys/fs/cgroup
echo "+cpu +memory" > /sys/fs/cgroup/cgroup.subtree_control || fail "cgroup controllers are unavailable"
modprobe -a vmw_vsock_virtio_transport vsock_loopback loop tun || fail "missing kernel modules"
[[ -c /dev/kvm ]] || fail "nested virtualization is unavailable"

hostname firecracker-vm
ip link set lo up
/usr/lib/klibc/bin/ipconfig -t 20 eth0 > /dev/null || fail "no address from the macOS network"
. /run/net-eth0.conf
echo "nameserver $IPV4DNS0" > /run/resolv.conf

# Runs a command in the background. The VM fails if any of them exits.
declare -A names
start() {
  "${@:2}" &
  names[$!]=$1
}

# The VM clock stops while macOS sleeps.
sync_clock() {
  local now
  while sleep 5; do
    now=$(< /sys/class/rtc/rtc0/since_epoch)
    if ((now - $(date +%s) > 2)); then date -s "@$now" > /dev/null; fi
  done
}

# Prints the comma-separated ports in a kernel argument, one per line.
ports() {
  sed -nE "s/.*firecracker_vm\.$1=([0-9,]+).*/\1/p" /proc/cmdline | tr , '\n'
}

start "the clock sync" sync_clock
for port in $(ports publish); do
  start "the forwarder for VM port $port" \
    socat -t 300 "VSOCK-LISTEN:$port,fork" "TCP:127.0.0.1:$port"
done
for port in $(ports host); do
  start "the forwarder for Mac port $port" \
    socat -t 300 "TCP-LISTEN:$port,bind=127.0.0.1,reuseaddr,fork" "VSOCK-CONNECT:2:$port"
done
start "the exec listener" socat -t 86400 VSOCK-LISTEN:2,fork EXEC:/sbin/firecracker-vm-exec
start "the health listener" \
  socat -U VSOCK-LISTEN:4,fork SYSTEM:'timeout 8 firecracker-vm-health > /dev/null && echo ok || true'
start "the service" firecracker-vm-service
service=$!
socat -u VSOCK-LISTEN:1 OPEN:/dev/null &
stop=$!

wait -n -p finished "$stop" "${!names[@]}"
status=$?
if [[ "$finished" != "$stop" ]]; then
  fail "${names[$finished]} exited with status $status"
fi
kill -TERM "$service"
timeout 2 tail --pid="$service" -f /dev/null
finish
