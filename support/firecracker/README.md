# Firecracker sandbox artifacts

Exo's optional Firecracker backend accepts either an OCI image reference or an
operator-approved ext4 root filesystem, plus an uncompressed guest kernel and
a minimal initramfs. It launches Firecracker only through the matching `jailer` binary,
communicates with a static Rust PID 1 over virtio-vsock, and adds a TAP device
only when the sandbox requests networking.

See [sandbox egress](../../docs/egress.md) for network policies, credential
substitution, and the Firecracker proxy smoke tests.

## Compatible host artifact bundle

Install Firecracker, jailer, the guest kernel, and the Exo initramfs as one
immutable, checksummed bundle. A deployment image can copy all four into a
fixed directory; a standalone installation can distribute the same directory
as a release archive. No registry service is required beyond wherever that
immutable image or archive is already published.

Build the initramfs from the exact Exo source revision used by the host's
`exoharness` dependency. [`bundle.env`](bundle.env) pins the Firecracker
release and CI kernel build known to work with that revision, with SHA-256s for
the release archive (which includes the matching jailer) and `vmlinux` on
x86_64 and aarch64. It is plain `KEY=value` lines, so CI and deployment images
can source it from the same Exo checkout they build the initramfs from. Verify
downloaded files against it before installing them, and record the resulting
initramfs checksum after building it.

Filesystem capture requires Firecracker 1.16.2 or newer because
[upstream #6100](https://github.com/firecracker-microvm/firecracker/pull/6100)
fixes vsock connections hanging after bare pause/resume. Recreate full snapshots
after upgrading Firecracker. Exo requires the same runtime fingerprint, and
Firecracker 1.19.0 also changes the RAM snapshot format. Filesystem captures
cold-boot independently of the RAM snapshot format.

The host verifies that Firecracker and jailer report the same version, and the
versioned guest handshake rejects an incompatible host/guest protocol. It also
fingerprints the exact binaries, kernel, initramfs, architecture, and VM shape;
running machines are not adopted and snapshots are not restored under a
different fingerprint. These checks prevent accidental mixing but do not
replace checksum verification when the bundle is built or downloaded.

Build the CLI with the backend and its OCI/filesystem dependencies enabled:

```bash
cargo build -p exo --features firecracker
```

For an OCI reference, Exo resolves the platform manifest, pulls its layers
directly from the registry, applies OCI whiteouts, creates the guest-owned
workspace directories, and creates ext4 with `mkfs.ext4 -d`. This path does not
use Docker or containerd, and the host never mounts or executes image content.
Every manifest, config, and layer blob is verified against its sha256 digest
before use; downloads and layer decompression are held to budgets derived from
the configured image size, so a malicious image cannot exhaust host disk.
Setuid/setgid bits are preserved so guest tools such as `sudo` work. Xattrs,
including `security.capability`, are not extracted on the host. Images are
cached by immutable manifest-list digest and platform under
`EXO_FIRECRACKER_STATE_ROOT/images/v6`. After the first
materialization, a digest-pinned OCI reference reaches this cache without a
registry request. Tag references resolve through the registry over HTTPS and
then cache by the returned digest; the first resolution of a tag trusts
whatever the registry returns, so pin digests where that matters.

### Compatible OCI images

Most ordinary Linux container images work, subject to these constraints:

- The image must include a Linux manifest for the Firecracker host
  architecture (`linux/arm64` in an Apple Silicon Lima VM, for example). Exo
  selects the matching platform from a multi-architecture image but does not
  emulate another architecture.
- Exo uses the image's filesystem, not its OCI runtime configuration.
  `ENTRYPOINT`, `CMD`, `USER`, environment, and working-directory metadata are
  not applied; commands and their environment are supplied through the sandbox
  API instead.
- Workload processes start as UID/GID 10001. Guest privilege elevation is
  enabled by default. Operators can disable it with
  `FirecrackerConfig.allow_guest_root = false`,
  `--firecracker-disable-guest-root`, or
  `EXO_FIRECRACKER_DISABLE_GUEST_ROOT=true`. Restricted guests use
  `no_new_privs` and `nosuid` root mounts.
  Build and publish the updated generic Codex Dockerfile to provide
  passwordless `sudo` for package installation and Docker inside the guest;
  the currently pinned image predates that setup. This setting is part of VM and
  snapshot identity; a privileged VM cannot be adopted or restored by a
  restricted backend. Xattrs and file capabilities are not extracted while
  materializing the image.
- `sandbox connect` requires the selected shell to exist in the image. It uses
  `/bin/bash` by default; pass `--shell /bin/sh` for smaller images. Distroless
  and `scratch` images can still be used with `sandbox exec` when you name an
  executable they contain.
- The extracted filesystem must fit within `--firecracker-image-size-gib`
  (8 GiB by default).

The image does not need an init system, kernel, Python, or networking tools;
the Exo initramfs supplies the guest agent and performs VM boot and setup.

The cached ext4 image is an immutable lower layer shared by hard link across
VMs. Every VM gets a new sparse ext4 upper layer, and the initramfs mounts the
pair with OverlayFS. VM startup therefore never copies the base filesystem.
The kernel and initramfs are likewise copied into an immutable host cache once
and hard-linked into each jail.

Build the guest runtime on the Linux KVM host and install it as a trusted host
artifact:

```bash
guest_runtime="$(support/firecracker/build-guest.sh)"
sudo install -o root -g root -m 0755 "$guest_runtime" \
  /var/lib/exo/firecracker/exo-firecracker-guest
sudo support/firecracker/build-initramfs.sh \
  --guest-runtime /var/lib/exo/firecracker/exo-firecracker-guest \
  --output /var/lib/exo/firecracker/exo-firecracker-initramfs.cpio
```

The guest runtime is statically linked and runs directly as PID 1 from the
initramfs. It mounts the immutable base and sparse upper with OverlayFS, mounts
the pseudo filesystems, configures the guest network, mounts an optional
workspace, reaps orphaned descendants like an init should, and serves the
bounded process protocol only to the host vsock CID. Every workload child
clears supplementary groups and starts as UID/GID 10001. The root filesystem
permits setuid tools when guest root is enabled; repository
resource mounts remain `nosuid,nodev`.
Cgroup v2 and a writable `/dev/shm` tmpfs are mounted inside the guest.
Standard `/dev/fd` and stdio links are provided. Boot moves the
merged filesystem over the initramfs root so container exec joins the correct
mount namespace. The guest also gets a hostname and localhost mappings.
The host cgroup limits each VM to guest RAM plus 10%, rounded up to whole
MiB, including VMM, kernel, and block-device cache memory. Configure the
percentage with `FirecrackerConfig.memory_overhead_percent`,
`--firecracker-memory-overhead-percent`, or
`EXO_FIRECRACKER_MEMORY_OVERHEAD_PERCENT`. Host admission can use
`FirecrackerConfig::memory_footprint_mib` to apply the same calculation.
OCI images do not need Python, a shell, `ip`, `mount`, `setpriv`, or other
boot-time utilities.

Registry credentials come from the Docker credential configuration and helper
for the user running Exo. Credentials are selected for the exact registry
origin; Exo intentionally does not accept a global username/password pair that
could be sent to a caller-selected registry. For ECR, this supports
`docker-credential-ecr-login` without requiring a Docker daemon. Because Exo
and the Firecracker jailer run as root, set `DOCKER_CONFIG` to the intended
root-owned credential configuration when necessary. Exo rejects a credential
config, credential helper, or parent path writable by non-root users, and
executes a configured helper only at its validated absolute path.

The generated filesystem is 8 GiB by default; set
`EXO_FIRECRACKER_IMAGE_SIZE_GIB` to change it. That size also caps how much
host disk one image materialization may consume. Structured logs report
`duration_ms` for registry authentication, manifest resolution, cache lookup,
blob pulls, layer extraction, guest-root preparation, ext4 creation, and the
total materialization path. Blob-pull logs also report bytes and cache hit/miss
counts.

The guest kernel must contain `CONFIG_BLK_DEV_INITRD=y`, `CONFIG_EXT4_FS=y`,
`CONFIG_OVERLAY_FS=y`, and `CONFIG_VIRTIO_VSOCKETS=y`; the host requires KVM,
cgroup v2, iproute2, iptables, nftables, e2fsprogs, cpio, static glibc
development files for the guest-runtime build, and `CONFIG_VHOST_VSOCK`.
Networking-enabled sandboxes additionally require `net.ipv4.ip_forward=1`,
which Exo checks but deliberately does not set — enable it persistently (eg.
via `/etc/sysctl.d`) so it survives host reboots. If you
use forks, the guest kernel must additionally be 5.18 or newer with
`CONFIG_VMGENID=y` so clones reseed their CSPRNG on restore, and
`CONFIG_HW_RANDOM_VIRTIO=y` lets the guest draw extra entropy from the
attached virtio-rng device.

Live growth is opt-in through `FirecrackerConfig.live_resource_growth`.
The request remains the initial grant; memory capacity is detected from host RAM
and the jailer's allocation cgroups, accounting for the configured memory overhead. Daemon-thread
affinity and daemon-only quotas do not define sandbox capacity. A VM boots at its requested
memory size, rounded up by at most 1 MiB, with the remaining range unplugged.
Growth uses `virtio-mem`; a small balloon preserves exact odd-MiB grants.
Matching Firecracker/jailer 1.17 or newer and guest `CONFIG_VIRTIO_MEM=y`,
`CONFIG_MHP_MEMMAP_ON_MEMORY=y`, and `CONFIG_VIRTIO_BALLOON=y` are required.
New memory is automatically onlined with its metadata in the added memory,
so a large growth range does not consume the initial grant at boot.
Boot RAM uses transparent huge pages when growth is enabled.
Only the requested CPUs are online at boot (`maxcpus=<grant>`), while the VM
reserves its CPU topology for growth; `CONFIG_HOTPLUG_CPU=y` is required.
CPU growth raises the host quota before the guest agent onlines additional CPUs,
and completes only after the guest confirms the requested online count.
Capacity is bounded by the jailer allocation, KVM, and Exo's 32-vCPU maximum.
Existing VMs and RAM snapshots retain their boot geometry when detected capacity changes.

Use `SandboxResourceShape::new_with_cpu_millis(500, 1024)` for half a core and
1 GiB of RAM. Firecracker rounds the guest vCPU count up and enforces the exact
host quota with cgroup v2. CPU grants below 10 millicores are rejected.
Read `cpu_millis()` when accounting for CPU reservations; `vcpu_count` describes
the guest topology. With Lima, use a bridge built from the same Exo version
when requesting a fractional CPU quota.

Call `host_resource_reservation(resources, None)` before acquisition or growth.
It returns the full host reservation using `memory_overhead_percent` (10% by default).
Before restore, pass `Some(&snapshot)` to reserve at least its saved CPU and memory
grant, even when the original request was smaller. Keep that original request
shape when restoring; the quote does not change snapshot identity or resize it.
The cgroup hard limit enforces that reservation, `memory.high` remains unlimited,
and swap and automatic OOM balloon deflation are disabled. A guest can consume
the whole headroom; the balloon's page counts are guest-reported.
See Firecracker's [hotplug](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/memory-hotplug.md)
and [balloon security guidance](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/ballooning.md#security-disclaimer).

Growth persists the grant and raises host limits before changing guest resources.
`SandboxResourceUpdate::Applied` confirms convergence; `Incomplete` carries the
reservation to retain and the error. Shrinking and over-capacity
requests are rejected before mutation. Keep the reservation after failure or
disconnect until `live_resource_grant` reconciles it or terminate the VM;
retrying the same target is safe. Filesystem and RAM captures retain both grants
separately from request identity.

Lease renewal updates existing leases without waiting for the lifecycle lock, so
exec stays responsive during growth. This also applies when live growth is
disabled; a deleted lease is never recreated by an exec.

After boot and clock synchronization, one convergence deadline covers memory
adjustment and CPU onlining: 30 seconds plus one second per 128 MiB of the target
grant, capped at two minutes. The reaper skips busy VMs so one stalled guest does
not delay cleanup of others. Each API wait is capped at the lesser
of five seconds and the remaining budget; convergence is polled every 100 ms.
Device page counts are read on demand; guest statistics are polled once an hour.

This is a native Linux Rust API. The CLI and macOS bridge do not expose live
resource updates; invoke the native backend inside Lima for local validation.

Exo captures sparse memory snapshots. Live growth uses Firecracker's
[resident-page snapshots](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md#creating-diff-snapshots)
with host swap disabled, allowing huge KVM mappings. These snapshots may include
unchanged resident pages. VMs with growth disabled retain KVM dirty-page tracking.
Each capture merges changes into a private reflink of the machine's latest
captured memory, or its original restore
template on the first capture. The result is independently restorable. Published
templates remain read-only and shared by restored VMs; disk and memory are
captured while the guest is paused. RAM files retain the mapped capacity as
their logical size; copies must preserve sparse holes.

The latest memory base is retained outside the writable jail, counted against
the snapshot budget, and removed with the machine. An interrupted capture blocks
further snapshots until that sandbox is restarted: Firecracker may already have
cleared dirty bits, so repeating a diff against the previous base would be unsafe.
Host swap must remain disabled, including when adopting a VM started without
dirty-page tracking by an older backend.

Install matching official Firecracker and jailer release binaries under
`/usr/local/bin`, and install the guest kernel at
`/var/lib/exo/firecracker/vmlinux`. The binaries and all parent directories
must be root-owned and not writable by group or other users. Use the official
release (musl, statically linked) builds: debug and gnu builds ship without
Firecracker's seccomp filters, and Exo verifies the version match but not the
build flavor. Reserve host UID/GID range `100000-132767` for jailed VMMs, or
set `EXO_FIRECRACKER_JAILER_UID_BASE` to the beginning of another reserved
range of 32,768 IDs.

Run Exo as root, select the backend, and configure the provider binding:

```bash
sudo EXO_FIRECRACKER_KERNEL=/var/lib/exo/firecracker/vmlinux \
  EXO_FIRECRACKER_INITRAMFS=/var/lib/exo/firecracker/exo-firecracker-initramfs.cpio \
  target/debug/exo environment provider create \
  --backend firecracker \
  --default-image 123456789012.dkr.ecr.us-east-1.amazonaws.com/exo-sandbox@sha256:...
```

Run an agent with the Firecracker backend:

```bash
sudo target/debug/exo run \
  exoharness/examples/managed-agents/exo-developer.md \
  --sandbox firecracker
```

The agent's thread owns its sandbox. In the conversation, `/sandbox COMMAND`
runs a shell command in that sandbox. Use an environment definition to configure
its image, working directory, resource limits, mounts, and networking.

`exo run --serve --help` lists the `--firecracker-*` options for a persistent backend,
including VMM and jailer paths, kernel, initramfs, state root, VM sizing, DNS,
UID range, image/workspace sizes, and network rate limits. The corresponding
`EXO_FIRECRACKER_*` environment variables also work with `exo run`.

## Resource storage

Filesystem resources require the Firecracker state root to reside on XFS with
`reflink=1`. Exo verifies the filesystem and probes `cp --reflink=always`; it
never falls back to a full copy. Resource disks contain ext4 for the guest, while
XFS on the host supplies copy-on-write cloning. The Linux host needs `git`,
`xfsprogs`, `e2fsprogs`, and `util-linux`.

On macOS, Exo provisions XFS automatically inside Lima at the configured state
root (normally `/var/lib/exo/firecracker/state`). The first startup installs
`xfsprogs` if needed, creates a sparse backing file alongside the state root,
and preserves existing state in it. The volume is sized to 80% of the VM's
available disk space at creation; physical storage grows as data is written.
Subsequent starts reuse it and remount it after a VM reboot. Existing XFS
storage is used directly. Stop running sandboxes before the first migration.

No storage environment variable or manual mount is needed:

```sh
exo run \
  exoharness/examples/managed-agents/exo-developer.md \
  --environment-file exoharness/examples/environments/codex-firecracker.yaml
```

The rootfs must contain the selected harness. Rebuild the guest initramfs after
updating Exo. See [resources](../../docs/resources.md) for Git caching,
credentials, local directory imports, and thread cleanup.

## Security model

Workloads can become root inside the guest. The isolation boundary is the VM:
the guest is contained
by KVM's hardware boundary; the VMM runs under Firecracker's default seccomp
filters inside a jailer chroot with a unique unprivileged UID per VM, its own
PID namespace, network namespace, and cgroup v2 CPU/memory limits; and the
host-side control plane never parses or mounts guest-controlled data — the
only host↔guest channel is a bounded-frame JSON protocol over vsock, and the
guest agent accepts connections only from the host CID. VMM console output is
captured through a pipe and bounded on disk, because upstream documents that a
compromised guest kernel can reactivate the serial device.

Enabled networking permits public IPv4 egress and nothing else: source
addresses are anti-spoofed, guest-to-host and guest-to-guest traffic is
blocked (guest-to-guest cannot be opened even by the allow-list), link-local
ranges including the cloud metadata service and private/special-use ranges are
rejected unless explicitly admitted via a comma-separated
`--firecracker-allowed-egress-cidr <CIDR>` (repeatable), IPv6 is dropped
outright, and each VM gets a bandwidth cap. Disabled networking creates no TAP
interface at all — the control channel is vsock, so exec still works.

Forking pauses the source VM, snapshots memory and disk, and boots clones with
their own copy-on-write disk, network namespace, and IP; snapshot templates
are copied out of the source VM's jail (never shared by hard link) and
published root-owned and immutable. Snapshot capture and clone creation require
reflink support in the state-root filesystem and fail rather than silently
performing a full copy. Every fork snapshots the source at the time of that
call. The source resumes alongside its clones, which briefly share identical
userspace state (PRNG pools, session tokens, boot_id), and only a VMGenID-capable
guest kernel (5.18+) reseeds the kernel CSPRNG on restore. Forks are an explicit
API call, never guest-triggerable.

## Limitations and operator responsibilities

Be aware of what this backend does _not_ do, and what stays on the operator:

- **Host side-channel hardening is yours.** Exo does not disable SMT, KSM, or
  swap, and does not verify microcode or host kernel currency. For workloads
  from mutually distrusting tenants, follow the corresponding sections of
  Firecracker's [production host setup](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md).
- **Sandbox ports are reachable host-wide.** A host route makes each guest's
  IP reachable from the whole host, so any local user or process — not just
  Exo — can connect to services listening inside a networking-enabled sandbox.
  Treat in-sandbox services as unauthenticated local services.
- **No storage rate limiting.** Drives carry no I/O rate limiters and no blkio
  cgroup, so one guest can contend host disk bandwidth with its neighbors.
  Network bandwidth is capped per VM, but packet rates are not.
- **Fork snapshot hygiene is partial.** VMGenID reseeds the guest kernel
  CSPRNG and a rate-limited virtio-rng device is attached, but userspace
  processes already running at snapshot time may hold pre-snapshot randomness
  and identical secrets in source and clones. Don't fork workloads holding
  secrets that must diverge.
- **The in-guest boundary is the VM, not the chroot.** Guest workloads share
  the guest kernel with the agent, `/proc` is not mounted with `hidepid`, and
  the agent's chroot is a convenience, not a containment boundary. Isolation
  between sandboxes comes from KVM, not from anything inside the guest.
- **Command cancellation is process-group based.** Timeout and explicit
  cancellation kill the command's original process group. A deliberately
  evasive descendant can create a new session or process group and remain in
  a persistent microVM. Stop or terminate the sandbox when every descendant
  must be removed; full descendant cancellation requires per-command cgroups.
- **Tag references are trust-on-first-use.** Only digest-pinned references
  anchor the full download chain to something you chose.
- **Manifest and config responses are buffered in memory without a size
  cap** (a limitation of the underlying OCI client library). Two consequences:
  a hostile registry _server_ can exhaust the host process's memory, and even
  on an honest registry, a _published image_ can declare an oversized config
  blob that gets buffered whole — real registries cap manifest sizes at push
  but not config blobs. The failure mode is a crash of the Exo process, not a
  guest escape or data exposure. Layer blobs are not affected — they stream
  to disk under strict size budgets. Agents inside a turn cannot create
  sandboxes or choose images, but any full-scope API client can name an image
  reference; pass `--firecracker-allowed-registry <HOST>` (repeatable or
  comma-separated, eg.
  `--firecracker-allowed-registry docker.io,123456789012.dkr.ecr.us-east-1.amazonaws.com`)
  to restrict registry entry points, and only materialize images from
  publishers you trust. Permitted registries may redirect blob downloads to
  other object-storage hosts and OCI descriptors can name alternate blob
  URLs, so selecting an unrestricted registry grants that publisher outbound
  network access from the privileged materializer. This is a publisher
  allowlist rather than a host-network allowlist; do not give untrusted clients
  full-scope image selection. The durable fix is a bounded response read and
  destination policy in the OCI client library.
- **The image cache grows without bound.** Every unique image digest and layer
  blob a full-scope client requests is retained under
  `EXO_FIRECRACKER_STATE_ROOT/images` — the standard behavior of a
  digest-addressed store (Docker and containerd do the same), but there is no
  quota or eviction yet. Each individual materialization is budget-capped;
  the aggregate is bounded only by the volume. Size the state-root volume for
  your image set, and prune `images/` offline when needed — it is a cache, so
  deleting entries while no materialization is running is always safe (VMs in
  flight keep their content alive via hard links). Local `.ext4` images are
  operator-supplied trusted input and are not size-checked. The standard
  `/var/lib/exo/firecracker/rootfs.ext4` image is permitted by default; grant
  any other exact path with a repeatable
  `--firecracker-allowed-local-image <PATH>` flag.

The implementation follows Firecracker's upstream guidance for
[jailer operation](https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md),
[seccomp](https://github.com/firecracker-microvm/firecracker/blob/main/docs/seccomp.md)
(default filters, never overridden),
[network setup](https://github.com/firecracker-microvm/firecracker/blob/main/docs/network-setup.md),
and [virtio-vsock](https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md).
Of the [production host setup](https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md)
guidance it implements the jailer, seccomp, serial-device, egress-filtering,
and network rate-limit items; the host-level items listed above remain
operator responsibility. The initramfs follows Firecracker's
[custom initrd guidance](https://github.com/firecracker-microvm/firecracker/blob/main/docs/initrd.md#custom),
and the VMM uses a
[configuration file](https://github.com/firecracker-microvm/firecracker/blob/main/docs/getting-started.md#configuring-the-microvm-without-sending-api-requests)
for atomic startup while retaining its jailed API socket for point-in-time
forks.

## macOS development

Firecracker itself requires Linux KVM. On Apple M3 and newer, Exo uses Lima to
run its Firecracker backend in an ARM64 Linux guest while the CLI stays native
on macOS. Create a dedicated VM whose only writable host mount is the Exo
checkout:

```bash
brew install lima
limactl start \
  --name=exo-firecracker \
  --vm-type=vz \
  --arch=aarch64 \
  --nested-virt \
  --cpus=6 \
  --memory=4 \
  --disk=50 \
  --containerd=none \
  --mount-only="$PWD:w" \
  template:default
limactl shell exo-firecracker
sudo test -r /dev/kvm && sudo test -w /dev/kvm
```

Lima documents nested virtualization as supported with its `vz` driver on M3
and newer:
https://github.com/lima-vm/lima/blob/master/templates/default.yaml

A 4 GiB outer VM is sufficient for development. The macOS backend defaults
inner microVMs to 1 GiB, builds a Linux bridge binary in the shared checkout,
installs it to a root-owned path inside the VM, and runs it through
passwordless `sudo` in the `exo-firecracker` Lima instance. Exo refuses to
auto-create the instance: it must already exist, so a typo'd
`EXO_FIRECRACKER_LIMA_INSTANCE` cannot silently provision a default VM that
mounts your home directory. The Firecracker binaries, kernel, initramfs, and
state directory remain inside that VM. Run the macOS Exo CLI normally with
`--sandbox firecracker`.

Use `make restart-firecracker-lima` to restart the outer VM without removing
Exo state. Use `make clean-firecracker-microvms` to restart it and remove all
per-microVM state while retaining downloaded OCI images and the cached kernel
and initramfs. Both commands honor `EXO_FIRECRACKER_LIMA_INSTANCE` and
`EXO_FIRECRACKER_STATE_ROOT`; the clean command refuses state roots outside
`/var/lib/exo/firecracker`.

This path is for development only. Isolation _between_ microVMs inside the
Lima VM is the same as on Linux, but the Lima VM itself belongs to your macOS
user: its default account holds passwordless sudo, the Exo checkout is mounted
writable, and the bridge protocol is unauthenticated stdio between your own
processes. None of the Linux host's control-plane trust properties hold here —
do not present it as a production configuration.

The nested-virtualization macOS setup comes from Firecracker's
[development environment guide](https://github.com/firecracker-microvm/firecracker/blob/main/docs/dev-machine-setup.md#macos-with-vmware-fusion).
