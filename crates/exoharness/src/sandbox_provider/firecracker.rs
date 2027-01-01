//! Linux Firecracker sandbox backend.
//!
//! Security-sensitive choices follow Firecracker's upstream production guidance:
//! https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md

use std::collections::{HashMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::fs::{self, File, OpenOptions, Permissions};
use std::future::Future;
use std::io::{BufRead, BufReader as StdBufReader, Read, Seek, SeekFrom, Write};
use std::net::Ipv4Addr;
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::chown;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use exo_firecracker_protocol::{
    GuestRequest as ProtocolGuestRequest, GuestResponse, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES,
    Message, PROTOCOL_VERSION, TerminalSize as GuestTerminalSize, decode_frame_length,
};
use ipnet::Ipv4Net;
#[cfg(target_os = "linux")]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FlockOperation, flock};
#[cfg(target_os = "linux")]
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
#[cfg(target_os = "linux")]
use tokio::net::TcpStream;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::Instrument;
use uuid::Uuid;

use crate::egress::{EgressCredentialResolver, UpstreamResolver};
use crate::egress::{EgressRuntime, PublicUpstreamResolver, SandboxEgress};
use crate::sandbox::{
    BoxSandboxTcpStream, ManagedSandboxBackend, ManagedSandboxHandle, SandboxCommand,
    SandboxCommandOutput, SandboxNetworkPolicy, SandboxRequest, SandboxSpec, SnapshotFormat,
    SnapshotPayload, sandbox_spec_hash,
};
use crate::sandbox_provider::process_bridge;
use crate::{
    FileSystemMountMode, SandboxAttachment, SandboxId, SandboxProcessParts, SandboxResourceShape,
    SandboxResult, SandboxTerminalParts, SandboxTerminalSize,
};

use super::DEFAULT_SNAPSHOT_BUDGET_BYTES;
use super::capture_store::{self, allocated_files as snapshot_directory_bytes};
use super::firecracker_image::resolve_image;
#[cfg(test)]
use super::firecracker_image::validate_ext4_image;
use super::snapshot_lease::SnapshotLease;

#[cfg(target_os = "macos")]
#[path = "firecracker_macos.rs"]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::set_image_owners;
#[cfg(target_os = "macos")]
pub(super) use macos::trusted_uid;
#[cfg(target_os = "macos")]
use macos::*;
#[cfg(target_os = "macos")]
pub(super) use macos::{BuildVolume, allow_attributes, record_owner};
#[path = "firecracker_balloon.rs"]
mod balloon;
#[path = "firecracker_filesystem.rs"]
mod filesystem;
pub use filesystem::{
    DiskRole as FirecrackerFilesystemDiskRole, FirecrackerDiskCapture, FirecrackerFilesystemDisk,
    FirecrackerFilesystemDiskBinding, FirecrackerFilesystemDisks, FirecrackerFilesystemImportDisk,
    FirecrackerFilesystemSnapshot, FirecrackerFilesystemSnapshotDisk, FirecrackerProviderSnapshot,
    FirecrackerSnapshotDurability,
};

type GuestRequest = ProtocolGuestRequest<process_bridge::Request>;
const MAX_MACHINE_ID: &str = "fc-0000000000000000-00000000";
// sockaddr_un.sun_path is 108 bytes including the trailing NUL on Linux.
// The machine id length is budgeted against it: the jailed API socket lives at
// {state_root}/jailer/{bin}/{machine_id}/root/run/firecracker.socket, and with
// the documented default state root a 16-hex-character id fits with one byte
// to spare while a longer id does not. Growing the id breaks every install
// using the README defaults — see default_state_root_fits_all_jailed_socket_paths.
// https://github.com/torvalds/linux/blob/master/include/uapi/linux/un.h
const UNIX_SOCKET_PATH_CAPACITY: usize = if cfg!(target_os = "macos") { 104 } else { 108 };
// The guest agent drops to UID 10001 before binding, so keep its AF_VSOCK port
// above Linux's privileged range. The kernel enforces that in vsock_bind().
// https://github.com/torvalds/linux/blob/master/net/vmw_vsock/af_vsock.c
const GUEST_AGENT_PORT: u32 = 10_052;
// A guest-initiated vsock connection becomes an event-driven ready signal on
// the host, avoiding repeated CONNECT probes that contend with early boot.
// https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md#guest-initiated-connections
const GUEST_READY_HOST_PORT: u32 = 10_053;
const MAX_RESOURCE_SLOTS: u32 = 32_768;
const MAX_RESOURCE_MOUNTS: usize = 20;
const NETWORK_BASE: Ipv4Addr = Ipv4Addr::new(10, 240, 0, 0);
const EXO_NETWORK_CIDR: &str = "10.240.0.0/14";
pub const DEFAULT_FIRECRACKER_BINARY: &str = "/usr/local/bin/firecracker";
pub const DEFAULT_FIRECRACKER_JAILER: &str = "/usr/local/bin/jailer";
pub const DEFAULT_FIRECRACKER_KERNEL: &str = "/var/lib/exo/firecracker/vmlinux";
pub const DEFAULT_FIRECRACKER_INITRAMFS: &str =
    "/var/lib/exo/firecracker/exo-firecracker-initramfs.cpio";
pub const DEFAULT_FIRECRACKER_STATE_ROOT: &str = "/var/lib/exo/firecracker/state";
pub const DEFAULT_WORKSPACE_SIZE_GIB: u64 = 20;
pub const DEFAULT_IMAGE_SIZE_GIB: u64 = 8;
pub const DEFAULT_NETWORK_BYTES_PER_SECOND: u64 = 100 * 1024 * 1024;
pub const DEFAULT_JAILER_UID_BASE: u32 = 100_000;
pub const DEFAULT_VCPU_COUNT: u8 = crate::DEFAULT_SANDBOX_VCPU_COUNT;
pub const DEFAULT_MEMORY_MIB: u32 = crate::DEFAULT_SANDBOX_MEMORY_MIB;
const SNAPSHOT_FORMAT_VERSION: u32 = 2;
static CONSUMABLE_SNAPSHOT_FORMATS: [SnapshotFormat; 3] = [
    SnapshotFormat::FirecrackerHostRef,
    SnapshotFormat::FirecrackerFilesystemRef,
    SnapshotFormat::FirecrackerLazyFilesystemRef,
];
// Upstream warns that a compromised guest kernel can reactivate the serial
// device even with 8250.nr_uarts=0, and unbounded console output written to a
// host file is their named disk-fill DoS. VMM output therefore goes to
// /dev/null; importantly, that sink also remains valid after the controller
// process exits so a later controller can adopt the running VM.
// https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md#8250-serial-device
// Every Unix socket the jail binds, in one place. These in-jail absolute
// paths are exactly what Firecracker receives, they resolve to host paths via
// jailed_path_on_host, and validate_jailed_socket_paths budgets each of them
// (including the "_<port>" ready-listener suffix Firecracker appends to the
// vsock path) against sun_path. Machine-id length, state-root length, and
// these names all trade against the same 107 usable bytes.
const JAILED_API_SOCKET: &str = "run/firecracker.socket";
const JAILED_VSOCK: &str = "run/exo.vsock";
// The API socket peer is the jailed VMM, which counts as untrusted once a
// guest compromises it. Bounding what root reads back keeps a hostile VMM
// from ballooning this process's memory with endless status lines, headers,
// or an absurd Content-Length.
const FIRECRACKER_API_MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const FIRECRACKER_API_TIMEOUT: Duration = Duration::from_secs(5);
const FIRECRACKER_SNAPSHOT_CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const SNAPSHOT_DELETE_FILE: &str = "deleted";
const SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const SNAPSHOT_STATE_RESERVE_BYTES: u64 = 16 * 1024 * 1024;
const SNAPSHOT_LEASE_FILE: &str = "lease";
const SNAPSHOT_FORK_TEMPLATE_FILE: &str = "fork-template";
// Firecracker forwards guest packets without filtering them. Keep special-use,
// link-local, host-private, and cross-VM ranges closed unless explicitly admitted.
// https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md#filtering-guest-egress-network-traffic
const BLOCKED_EGRESS_CIDRS: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/4",
    "240.0.0.0/4",
];
static ONE_SHOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);
// One counter serves every temporary-file name in the state root: the names
// already differ by purpose and pid, so all the counter adds is uniqueness
// within this process.
static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(super) const PROXIED_SNAPSHOT_UNSUPPORTED: &str =
    "proxied Firecracker snapshots require a fresh egress binding; not implemented yet";

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Controls whether Firecracker attaches a network device. The sandbox's
/// [`SandboxNetworkPolicy`] independently controls what egress the firewall permits.
pub enum FirecrackerNetworkDevicePolicy {
    /// Attach a network device only when the sandbox requests enabled networking.
    #[default]
    EnabledSandboxes,
    /// Attach a network device to every sandbox, including network-disabled sandboxes that
    /// need host-to-guest connectivity. Their configured egress restrictions still apply.
    AllSandboxes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct FirecrackerTimeouts {
    /// Wait for the guest agent during boot or restore.
    pub guest_ready_timeout_ms: u64,
    /// Wait for the Firecracker process or its API socket to become observable.
    pub pid_file_startup_timeout_ms: u64,
    /// Wait for the process to stop and for its cgroup to become removable.
    pub process_stop_timeout_ms: u64,
    /// Deadline for a guest agent request or an individual workspace growth tool.
    pub guest_request_timeout_ms: u64,
    /// Wait before pinging the guest agent while a readiness command is pending.
    pub guest_liveness_probe_delay_ms: u64,
}

impl Default for FirecrackerTimeouts {
    fn default() -> Self {
        Self {
            guest_ready_timeout_ms: 30_000,
            pid_file_startup_timeout_ms: 5_000,
            process_stop_timeout_ms: 5_000,
            guest_request_timeout_ms: 40_000,
            guest_liveness_probe_delay_ms: 2_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FirecrackerConfig {
    #[serde(default)]
    pub timeouts: FirecrackerTimeouts,
    #[serde(default)]
    pub egress_listen: Option<crate::EgressListenConfig>,
    pub firecracker_bin: PathBuf,
    pub jailer_bin: PathBuf,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    pub state_root: PathBuf,
    pub image_size_gib: u64,
    pub workspace_size_gib: u64,
    /// Shared budget for RAM templates, filesystem captures, and retained snapshot
    /// memory under `state_root`, in allocated bytes. Defaults to 64 GiB.
    #[serde(default = "default_snapshot_budget_bytes")]
    pub snapshot_budget_bytes: u64,
    #[serde(default)]
    pub template_resource_slots: u8,
    pub jailer_uid_base: u32,
    pub dns_server: Ipv4Addr,
    pub allowed_egress_cidrs: Vec<Ipv4Net>,
    #[serde(default)]
    pub network_device_policy: FirecrackerNetworkDevicePolicy,
    /// Permit workload processes to elevate to root inside the guest, for
    /// example through sudo. Enabled by default; workloads start as UID 10001.
    #[serde(default = "default_allow_guest_root")]
    pub allow_guest_root: bool,
    pub allowed_local_images: Vec<PathBuf>,
    // Registry entry points the root-run materializer may contact; empty =
    // unrestricted. Permitted registries are trusted for process availability
    // and any cross-host blob redirects they return.
    pub allowed_registries: Vec<String>,
    pub network_bytes_per_second: u64,
    /// Hard physical ceiling for live and admitted-but-not-yet-live VMs owned
    /// by this backend. Logical sandbox ownership and tenant quotas belong to
    /// the caller and do not affect this host-level safety limit. Each
    /// Firecracker process owns exactly one microVM.
    /// https://github.com/firecracker-microvm/firecracker/blob/main/docs/design.md#L23-L24
    /// https://github.com/firecracker-microvm/firecracker/blob/main/docs/design.md#L71-L72
    pub max_machines: Option<NonZeroUsize>,
    /// Host memory overhead as a percentage of guest RAM. Defaults to 10%.
    #[serde(default = "default_memory_overhead_percent")]
    pub memory_overhead_percent: u8,
    /// Opt in to live CPU and memory growth up to the host's capacity.
    /// The requested shape remains the initial grant. Reserve backend host
    /// overhead as well as the grant before requesting growth.
    #[serde(default)]
    pub live_resource_growth: bool,
}

impl Default for FirecrackerConfig {
    fn default() -> Self {
        // Where support/firecracker/install-macos.sh puts them.
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            let directory = PathBuf::from(home).join(".exo/firecracker");
            return Self {
                firecracker_bin: directory.join("firecracker"),
                jailer_bin: directory.join("firecracker"),
                kernel: directory.join("vmlinux"),
                initramfs: directory.join("exo-firecracker-initramfs.cpio"),
                state_root: directory.join("state"),
                ..Self::linux_paths()
            };
        }
        Self::linux_paths()
    }
}

impl FirecrackerConfig {
    fn linux_paths() -> Self {
        Self {
            timeouts: FirecrackerTimeouts::default(),
            egress_listen: None,
            firecracker_bin: PathBuf::from(DEFAULT_FIRECRACKER_BINARY),
            jailer_bin: PathBuf::from(DEFAULT_FIRECRACKER_JAILER),
            kernel: PathBuf::from(DEFAULT_FIRECRACKER_KERNEL),
            initramfs: PathBuf::from(DEFAULT_FIRECRACKER_INITRAMFS),
            state_root: PathBuf::from(DEFAULT_FIRECRACKER_STATE_ROOT),
            image_size_gib: DEFAULT_IMAGE_SIZE_GIB,
            workspace_size_gib: DEFAULT_WORKSPACE_SIZE_GIB,
            snapshot_budget_bytes: DEFAULT_SNAPSHOT_BUDGET_BYTES,
            template_resource_slots: 0,
            jailer_uid_base: DEFAULT_JAILER_UID_BASE,
            dns_server: Ipv4Addr::new(1, 1, 1, 1),
            allowed_egress_cidrs: Vec::new(),
            network_device_policy: FirecrackerNetworkDevicePolicy::default(),
            allow_guest_root: default_allow_guest_root(),
            allowed_local_images: vec![PathBuf::from(super::default_firecracker_image())],
            allowed_registries: Vec::new(),
            network_bytes_per_second: DEFAULT_NETWORK_BYTES_PER_SECOND,
            max_machines: None,
            memory_overhead_percent: default_memory_overhead_percent(),
            live_resource_growth: false,
        }
    }
}

/// The default configuration with the artifacts that the environment names.
#[cfg(test)]
pub(crate) fn live_test_config() -> FirecrackerConfig {
    let mut config = FirecrackerConfig::default();
    for (variable, path) in [
        ("EXO_FIRECRACKER_BINARY", &mut config.firecracker_bin),
        ("EXO_FIRECRACKER_JAILER", &mut config.jailer_bin),
        ("EXO_FIRECRACKER_KERNEL", &mut config.kernel),
        ("EXO_FIRECRACKER_INITRAMFS", &mut config.initramfs),
        ("EXO_FIRECRACKER_STATE_ROOT", &mut config.state_root),
    ] {
        if let Some(value) = std::env::var_os(variable) {
            *path = value.into();
        }
    }
    if let Some(image) = std::env::var_os("FIRECRACKER_IMAGE") {
        config.allowed_local_images = vec![image.into()];
    }
    config
}

/// A directory for the state of a live test, on the filesystem that the backend needs.
#[cfg(test)]
pub(crate) fn live_test_directory(prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    Ok(if cfg!(target_os = "macos") {
        builder.tempdir()?
    } else {
        builder.tempdir_in("/var/lib/exo")?
    })
}

impl FirecrackerConfig {
    /// Total host memory required for guest RAM and its configured overhead.
    pub fn memory_footprint_mib(&self, guest_memory_mib: u32) -> u64 {
        let guest = u64::from(guest_memory_mib);
        guest + (guest * u64::from(self.memory_overhead_percent)).div_ceil(100)
    }
}

fn default_memory_overhead_percent() -> u8 {
    10
}

fn default_allow_guest_root() -> bool {
    true
}

fn default_snapshot_budget_bytes() -> u64 {
    DEFAULT_SNAPSHOT_BUDGET_BYTES
}

/// Snapshot storage exceeded [`FirecrackerConfig::snapshot_budget_bytes`].
/// Does not imply sandbox termination or acquisition rollback.
#[derive(Debug, thiserror::Error)]
#[error("Firecracker snapshot storage budget exhausted; delete unused snapshots")]
pub struct SnapshotBudgetExhausted {
    /// Configured snapshot storage limit, in allocated bytes.
    pub limit_bytes: u64,
    /// Total allocated bytes accounted at rejection, including staged captures.
    pub accounted_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FirecrackerProviderState {
    machine_id: String,
    spec_hash: String,
    // `prepare_network` installs a host route to this per-VM address. Returning
    // the address lets the host controller reach an explicitly selected guest
    // service without publishing it outside the host or weakening guest-to-host
    // and guest-to-guest firewall rules.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/network-setup.md#host-network-setup
    guest_ip: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FirecrackerGrowthCapacity {
    resources: SandboxResourceShape,
    memory_slot_size_mib: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FirecrackerRuntimeFingerprint {
    architecture: String,
    protocol_version: u32,
    firecracker_version: String,
    firecracker_sha256: String,
    jailer_sha256: String,
    kernel_sha256: String,
    initramfs_sha256: String,
    vcpu_count: u8,
    memory_mib: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    growth_capacity: Option<FirecrackerGrowthCapacity>,
    #[serde(default)]
    network_device_policy: FirecrackerNetworkDevicePolicy,
    #[serde(default)]
    template_resource_slots: u8,
    #[serde(default)]
    allow_guest_root: bool,
}

impl FirecrackerRuntimeFingerprint {
    fn boot_memory_mib(&self) -> u32 {
        if self.growth_capacity.is_some() {
            self.memory_mib.div_ceil(2) * 2
        } else {
            self.memory_mib
        }
    }

    fn hotplug_memory_mib(&self) -> u32 {
        self.growth_capacity.map_or(0, |capacity| {
            let slot = capacity.memory_slot_size_mib;
            capacity
                .resources
                .memory_mib
                .get()
                .saturating_sub(self.boot_memory_mib())
                .div_ceil(slot)
                * slot
        })
    }

    fn mapped_memory_mib(&self) -> u32 {
        self.boot_memory_mib() + self.hotplug_memory_mib()
    }

    fn physical_memory_mib(&self, grant: u32) -> u32 {
        if self.growth_capacity.is_some() {
            self.boot_memory_mib().max(grant.div_ceil(2) * 2)
        } else {
            self.memory_mib
        }
    }

    fn validate_memory_grant(&self, grant: u32) -> Result<()> {
        let capacity = self.growth_capacity.map_or(self.memory_mib, |capacity| {
            capacity.resources.memory_mib.get()
        });
        ensure!(
            grant > 0 && grant >= self.memory_mib && grant <= capacity,
            "Firecracker memory grant {grant} MiB must be within the initial {} MiB and capacity {capacity} MiB; restore requires capacity for the saved grant",
            self.memory_mib
        );
        let slot = self
            .growth_capacity
            .map_or(128, |capacity| capacity.memory_slot_size_mib);
        ensure!(
            slot >= 128 && slot.is_power_of_two(),
            "invalid Firecracker hotplug slot size"
        );
        let boot = u64::from(self.memory_mib).div_ceil(2) * 2;
        let ceiling = u64::from(capacity);
        let mapped =
            boot + ceiling.saturating_sub(boot).div_ceil(u64::from(slot)) * u64::from(slot);
        ensure!(
            mapped <= u64::from(u32::MAX),
            "Firecracker memory range overflow"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FirecrackerHostFingerprint {
    growth_capacity: Option<FirecrackerGrowthCapacity>,
    architecture: String,
    protocol_version: u32,
    firecracker_version: String,
    firecracker_sha256: String,
    jailer_sha256: String,
    kernel_sha256: String,
    initramfs_sha256: String,
    network_device_policy: FirecrackerNetworkDevicePolicy,
    template_resource_slots: u8,
    allow_guest_root: bool,
}

impl FirecrackerHostFingerprint {
    fn matches_runtime(
        &self,
        runtime: &FirecrackerRuntimeFingerprint,
        resources: SandboxResourceShape,
    ) -> bool {
        let mut expected = self.for_resources(resources);
        if expected.growth_capacity.is_some() != runtime.growth_capacity.is_some() {
            return false;
        }
        // Detection admits new VMs; existing VMs retain their immutable boot geometry.
        expected.growth_capacity = runtime.growth_capacity;
        expected == *runtime
    }

    fn validate_resources(&self, resources: SandboxResourceShape) -> Result<()> {
        if let Some(capacity) = self.growth_capacity {
            ensure!(
                resources.cpu_millis() <= capacity.resources.cpu_millis(),
                "requested CPUs exceed sandbox allocation capacity of {} millicores",
                capacity.resources.cpu_millis()
            );
            ensure!(
                resources.memory_mib <= capacity.resources.memory_mib,
                "requested memory exceeds sandbox allocation capacity {} MiB",
                capacity.resources.memory_mib
            );
        }
        Ok(())
    }

    fn for_resources(&self, resources: SandboxResourceShape) -> FirecrackerRuntimeFingerprint {
        FirecrackerRuntimeFingerprint {
            architecture: self.architecture.clone(),
            protocol_version: self.protocol_version,
            firecracker_version: self.firecracker_version.clone(),
            firecracker_sha256: self.firecracker_sha256.clone(),
            jailer_sha256: self.jailer_sha256.clone(),
            kernel_sha256: self.kernel_sha256.clone(),
            initramfs_sha256: self.initramfs_sha256.clone(),
            vcpu_count: resources.vcpu_count.get(),
            memory_mib: resources.memory_mib.get(),
            growth_capacity: self.growth_capacity,
            network_device_policy: self.network_device_policy.clone(),
            template_resource_slots: self.template_resource_slots,
            allow_guest_root: self.allow_guest_root,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FirecrackerSnapshotManifest {
    format_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_grant: Option<SandboxResourceShape>,
    #[serde(default)]
    template: bool,
    template_key: String,
    spec_hash: String,
    source_network_slot: u32,
    runtime: FirecrackerRuntimeFingerprint,
}

impl FirecrackerSnapshotManifest {
    fn from_payload(payload: SnapshotPayload) -> crate::SandboxResult<Self> {
        if payload.format != SnapshotFormat::FirecrackerHostRef {
            return Err(crate::SandboxFailure::InvalidRequest {
                message: format!(
                    "Firecracker sandbox backend can only restore a {} payload, got {}",
                    SnapshotFormat::FirecrackerHostRef,
                    payload.format
                ),
            }
            .into());
        }
        let manifest: Self = serde_json::from_slice(&payload.bytes).map_err(|error| {
            crate::SandboxFailure::SnapshotUnavailable {
                message: format!("decoding snapshot manifest: {error}"),
            }
        })?;
        manifest
            .validate()
            .map_err(|error| crate::SandboxFailure::SnapshotUnavailable {
                message: error.to_string(),
            })?;
        Ok(manifest)
    }

    fn into_payload(self) -> Result<SnapshotPayload> {
        let bytes =
            serde_json::to_vec(&self).context("serializing FirecrackerSnapshot manifest")?;
        Ok(SnapshotPayload {
            format: SnapshotFormat::FirecrackerHostRef,
            bytes: Bytes::from(bytes),
        })
    }

    fn validate(&self) -> Result<()> {
        if self.format_version != SNAPSHOT_FORMAT_VERSION {
            bail!(
                "unsupported Firecracker snapshot format version {}; expected {}",
                self.format_version,
                SNAPSHOT_FORMAT_VERSION
            );
        }
        validate_snapshot_key(&self.template_key)?;
        balloon::validate_grant(&self.runtime, self.resource_grant)?;
        if self.source_network_slot >= MAX_RESOURCE_SLOTS {
            bail!(
                "invalid Firecracker snapshot source network slot: {}",
                self.source_network_slot
            );
        }
        Ok(())
    }
}

fn template_spec_hash(spec: &SandboxSpec) -> String {
    let mut spec = spec.clone();
    spec.mounts.clear();
    sandbox_spec_hash(&spec)
}

struct CapturedSnapshot {
    manifest: FirecrackerSnapshotManifest,
    lease: File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotTemplateReference {
    key: String,
    lifecycle: SnapshotTemplateLifecycle,
}

enum SnapshotMachineRecord {
    Ram {
        template: SnapshotTemplateReference,
        source_network_slot: u32,
        runtime: FirecrackerRuntimeFingerprint,
    },
    WorkspaceRecovery(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceRecovery {
    checkpoint_key: String,
    slot_device: u64,
    slot_inode: u64,
}

impl WorkspaceRecovery {
    async fn verify_slot(&self, state_root: &Path, record: &MachineRecord) -> Result<()> {
        let mut claim = tokio::fs::File::open(resource_slot_path(state_root, record.slot))
            .await
            .context("opening interrupted Firecracker restore slot claim")?;
        let metadata = claim.metadata().await?;
        ensure!(
            metadata.is_file()
                && (metadata.dev(), metadata.ino()) == (self.slot_device, self.slot_inode),
            "interrupted Firecracker restore no longer owns its resource slot"
        );
        let mut owner = String::new();
        claim.read_to_string(&mut owner).await?;
        ensure!(
            owner.trim() == record.machine_id,
            "interrupted Firecracker restore no longer owns its resource slot"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SnapshotTemplateLifecycle {
    /// Point-in-time `fork` snapshots exist for exactly one target machine.
    Machine,
    /// Explicit snapshots outlive every machine restored from them.
    Snapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MachineRecord {
    machine_id: String,
    spec_hash: String,
    runtime: FirecrackerRuntimeFingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_grant: Option<SandboxResourceShape>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    external_disks: Vec<filesystem::DiskRole>,
    resolved_image: String,
    slot: u32,
    network_enabled: bool,
    workspace_id: Option<String>,
    #[serde(default)]
    resource_paths: Vec<String>,
    // The lease mtime is refreshed on use; keeping the TTL in the
    // manifest lets a later CLI process reap a VM without process-local state.
    idle_ttl_seconds: Option<u64>,
    snapshot_template: Option<SnapshotTemplateReference>,
    snapshot_network_slot: Option<u32>,
    // Provenance for retrying while the workspace recovery marker still exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_recovery: Option<WorkspaceRecovery>,
}

enum GuestReadiness {
    Signal(StdUnixListener),
    Probe,
}

#[derive(Serialize)]
struct FirecrackerVmState<'a> {
    state: &'a str,
}

#[derive(Serialize)]
struct FirecrackerSnapshotCreate<'a> {
    snapshot_type: &'a str,
    snapshot_path: &'a str,
    mem_file_path: &'a str,
}

#[derive(Serialize)]
struct FirecrackerDriveUpdate {
    drive_id: String,
    path_on_host: String,
}

#[derive(Serialize)]
struct FirecrackerSnapshotLoad<'a> {
    snapshot_path: &'a str,
    mem_backend: FirecrackerMemoryBackend<'a>,
    track_dirty_pages: bool,
    resume_vm: bool,
}

#[derive(Serialize)]
struct FirecrackerMemoryBackend<'a> {
    backend_path: &'a str,
    backend_type: &'a str,
}

#[derive(Debug, Clone)]
#[cfg_attr(target_os = "macos", expect(dead_code))]
struct NetworkConfig {
    namespace: String,
    host_veth: String,
    namespace_veth: String,
    nft_table: String,
    transit_host: Ipv4Addr,
    transit_namespace: Ipv4Addr,
    guest_gateway: Ipv4Addr,
    guest_ip: Ipv4Addr,
    guest_cidr: String,
    guest_mac: String,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct FirecrackerVmConfiguration {
    boot_source: FirecrackerBootSource,
    drives: Vec<FirecrackerDrive>,
    machine_config: FirecrackerMachineConfiguration,
    network_interfaces: Vec<FirecrackerNetworkInterface>,
    vsock: FirecrackerVsock,
    entropy: FirecrackerEntropy,
    #[serde(skip_serializing_if = "Option::is_none")]
    balloon: Option<balloon::Configuration>,
    #[serde(rename = "memory-hotplug", skip_serializing_if = "Option::is_none")]
    memory_hotplug: Option<balloon::HotplugConfiguration>,
}

#[derive(Serialize)]
struct FirecrackerEntropy {
    rate_limiter: FirecrackerRateLimiter,
}

#[derive(Serialize)]
struct FirecrackerBootSource {
    kernel_image_path: &'static str,
    initrd_path: &'static str,
    boot_args: String,
}

#[derive(Serialize)]
struct FirecrackerDrive {
    drive_id: String,
    path_on_host: String,
    is_root_device: bool,
    is_read_only: bool,
    cache_type: &'static str,
    io_engine: &'static str,
}

#[derive(Serialize)]
struct FirecrackerMachineConfiguration {
    vcpu_count: u8,
    mem_size_mib: u32,
    smt: bool,
    track_dirty_pages: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    huge_pages: Option<&'static str>,
}

#[derive(Clone, Serialize)]
struct FirecrackerRateLimiter {
    bandwidth: FirecrackerTokenBucket,
}

#[derive(Clone, Serialize)]
struct FirecrackerTokenBucket {
    size: u64,
    refill_time: u64,
}

#[derive(Serialize)]
struct FirecrackerNetworkInterface {
    iface_id: &'static str,
    guest_mac: String,
    host_dev_name: &'static str,
    rx_rate_limiter: FirecrackerRateLimiter,
    tx_rate_limiter: FirecrackerRateLimiter,
}

#[derive(Serialize)]
struct FirecrackerVsock {
    guest_cid: u32,
    uds_path: &'static str,
}

#[derive(Debug, Clone)]
struct Machine {
    record: MachineRecord,
    vsock_path: PathBuf,
}

struct AllocationClaim {
    machine_id: String,
    slot: u32,
    file: File,
    committed: AtomicBool,
    restore: Option<StagedRestore>,
}

#[derive(Default)]
struct StagedRestore {
    links_committed: AtomicBool,
    workspace_marker: Option<PathBuf>,
}

impl AllocationClaim {
    fn can_adopt(&self) -> bool {
        self.restore
            .as_ref()
            .is_none_or(|restore| restore.links_committed.load(Ordering::Acquire))
    }

    fn owns_slot(&self, state_root: &Path) -> Result<bool> {
        let current = match fs::metadata(resource_slot_path(state_root, self.slot)) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let claim = self.file.metadata()?;
        Ok((current.dev(), current.ino()) == (claim.dev(), claim.ino()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskPreparation {
    Fresh,
    Staged,
    Restart,
}

enum ResolvedAcquisition {
    Ordinary(Option<Arc<filesystem::AttachedDisks>>),
    Restore {
        capacity: MachineCapacityReservation,
        preparation: DiskPreparation,
        record: Box<MachineRecord>,
    },
}

enum MachineStart {
    Acquire(Option<Arc<filesystem::AttachedDisks>>),
    Restore(DiskPreparation),
}

pub(super) struct AcquisitionGuard {
    shared: Arc<Shared>,
    claim: StdMutex<Option<Arc<AllocationClaim>>>,
}

impl AcquisitionGuard {
    fn arm(&self, record: &MachineRecord, file: File, restore: Option<StagedRestore>) {
        let mut claim = self.claim.lock().unwrap();
        assert!(claim.is_none(), "acquisition already owns an allocation");
        let allocation = Arc::new(AllocationClaim {
            machine_id: record.machine_id.clone(),
            slot: record.slot,
            file,
            committed: AtomicBool::new(false),
            restore,
        });
        self.shared
            .uncommitted_allocations
            .lock()
            .unwrap()
            .insert(record.machine_id.clone(), Arc::downgrade(&allocation));
        *claim = Some(allocation);
    }

    // Called under the lifecycle lock after the VM is ready and its lease is
    // updated. Share any pending claim through the rest of this acquisition.
    fn adopt(&self, machine_id: &str) {
        let mut claim = self.claim.lock().unwrap();
        if claim.is_none() {
            *claim = self
                .shared
                .uncommitted_allocation(machine_id)
                .filter(|claim| claim.can_adopt());
        }
    }

    // The restore still holds the lifecycle lock here. Record failure before a
    // queued acquire can observe the VM, even if the caller was cancelled.
    fn finish_restore<T>(&self, result: SandboxResult<T>) -> SandboxResult<T> {
        let claim = self.claim.lock().unwrap();
        let claim = claim
            .as_ref()
            .expect("staged restore must own an allocation");
        if result.is_ok() {
            claim
                .restore
                .as_ref()
                .expect("expected a staged restore")
                .links_committed
                .store(true, Ordering::Release);
        } else {
            self.shared.mark_teardown_pending(&claim.machine_id, None);
        }
        result
    }

    async fn commit(self: &Arc<Self>) -> Result<()> {
        let recovery_machine = self.claim.lock().unwrap().as_ref().and_then(|claim| {
            claim.restore.as_ref()?.workspace_marker.as_ref()?;
            Some(claim.machine_id.clone())
        });
        if let Some(machine_id) = recovery_machine {
            let lifecycle = self.shared.lifecycle_locks.lock_machine(&machine_id).await;
            let guard = Arc::clone(self);
            tokio::task::spawn_blocking(move || {
                let _lock = lifecycle;
                guard.commit_locked()
            })
            .await
            .context("joining Firecracker workspace recovery commit")?
        } else {
            self.commit_locked()
        }
    }

    fn commit_locked(&self) -> Result<()> {
        let mut acquired = self.claim.lock().unwrap();
        if let Some(claim) = acquired.as_ref() {
            if let Some(marker) = claim
                .restore
                .as_ref()
                .and_then(|restore| restore.workspace_marker.as_ref())
            {
                ensure!(
                    !self.shared.machine_teardown_pending(&claim.machine_id)
                        && claim.owns_slot(&self.shared.config.state_root)?,
                    "Firecracker allocation changed during workspace recovery"
                );
                clear_workspace_restore_requirement(marker)?;
            }
            claim.committed.store(true, Ordering::Release);
            self.shared
                .forget_uncommitted_allocation(&claim.machine_id, &Arc::downgrade(&claim));
            drop(acquired.take());
        }
        Ok(())
    }

    fn is_armed(&self) -> bool {
        self.claim.lock().unwrap().is_some()
    }

    fn rollback(&self) -> Option<tokio::task::JoinHandle<()>> {
        let claim = self.claim.lock().unwrap().take()?;
        let shared = Arc::clone(&self.shared);
        Some(tokio::spawn(async move {
            let machine_id = claim.machine_id.clone();
            if let Err(error) = shared.rollback_acquire(claim).await {
                tracing::warn!(%machine_id, %error, "Firecracker acquisition cleanup failed");
            }
        }))
    }
}

impl Drop for AcquisitionGuard {
    fn drop(&mut self) {
        // An in-flight worker keeps the guard alive if its caller is cancelled.
        drop(self.rollback());
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
struct EgressInitFault {
    stop_pid_override: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct WarmMachineEntry {
    egress_proxy: Option<crate::SandboxEgressProxy>,
    networking: SandboxNetworkPolicy,
    machine_id: String,
    spec_hash: String,
    idle_ttl: Option<Duration>,
    last_used_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirecrackerRequest {
    pub sandbox: SandboxRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_proxy: Option<crate::SandboxEgressProxy>,
}

impl From<SandboxRequest> for FirecrackerRequest {
    fn from(sandbox: SandboxRequest) -> Self {
        Self {
            sandbox,
            egress_proxy: None,
        }
    }
}

impl std::ops::Deref for FirecrackerRequest {
    type Target = SandboxRequest;
    fn deref(&self) -> &SandboxRequest {
        &self.sandbox
    }
}

impl std::ops::DerefMut for FirecrackerRequest {
    fn deref_mut(&mut self) -> &mut SandboxRequest {
        &mut self.sandbox
    }
}

#[derive(Default)]
struct MachineLifecycleLocks {
    locks: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
}

impl MachineLifecycleLocks {
    async fn lock_machine(&self, machine_id: &str) -> OwnedMutexGuard<()> {
        self.lock_key(machine_lifecycle_key(machine_id)).await
    }

    fn try_lock_machine(&self, machine_id: &str) -> Option<OwnedMutexGuard<()>> {
        self.mutex_for_key(machine_lifecycle_key(machine_id))
            .try_lock_owned()
            .ok()
    }

    async fn lock_sandbox(&self, sandbox_id: &str) -> OwnedMutexGuard<()> {
        self.lock_key(sandbox_lifecycle_key(sandbox_id)).await
    }

    async fn lock_sandbox_pair(
        &self,
        first: &str,
        second: &str,
    ) -> (OwnedMutexGuard<()>, Option<OwnedMutexGuard<()>>) {
        let first = sandbox_lifecycle_key(first);
        let second = sandbox_lifecycle_key(second);
        if first == second {
            return (self.lock_key(first).await, None);
        }
        let (first, second) = if first < second {
            (first, second)
        } else {
            (second, first)
        };
        let first_guard = self.lock_key(first).await;
        let second_guard = self.lock_key(second).await;
        (first_guard, Some(second_guard))
    }

    async fn lock_key(&self, key: String) -> OwnedMutexGuard<()> {
        self.mutex_for_key(key).lock_owned().await
    }

    fn mutex_for_key(&self, key: String) -> Arc<Mutex<()>> {
        let mut locks = self
            .locks
            .lock()
            .expect("Firecracker lifecycle lock map must not be poisoned");
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(Mutex::new(()));
            locks.insert(key, Arc::downgrade(&lock));
            lock
        }
    }
}

struct MachineCapacityReservation {
    machine_id: Option<String>,
    starting_machines: Arc<StdMutex<HashSet<String>>>,
}

impl MachineCapacityReservation {
    fn inactive(starting_machines: Arc<StdMutex<HashSet<String>>>) -> Self {
        Self {
            machine_id: None,
            starting_machines,
        }
    }
}

impl Drop for MachineCapacityReservation {
    fn drop(&mut self) {
        let Some(machine_id) = self.machine_id.as_ref() else {
            return;
        };
        let removed = self
            .starting_machines
            .lock()
            .expect("Firecracker starting-machine set must not be poisoned")
            .remove(machine_id);
        debug_assert!(removed, "Firecracker capacity reservation disappeared");
    }
}

struct Shared {
    config: FirecrackerConfig,
    host_fingerprint: FirecrackerHostFingerprint,
    // Serialize controllers for a state root. A later controller adopts live,
    // matching machines after the prior controller releases this lock; the
    // lock prevents concurrent controllers from racing that reconciliation.
    _state_lock: File,
    warm_machines: Mutex<HashMap<SandboxId, WarmMachineEntry>>,
    // VM cleanup owns listener closure.
    // Close these before releasing a VM's address for another allocation.
    egress_transports: StdMutex<HashMap<String, Arc<dyn crate::egress::EgressTransport>>>,
    lifecycle_locks: MachineLifecycleLocks,
    capacity_gate: Mutex<()>,
    starting_machines: Arc<StdMutex<HashSet<String>>>,
    filesystem_disks: StdMutex<HashMap<SandboxId, Arc<filesystem::AttachedDisks>>>,
    active_filesystem_disks: StdMutex<HashMap<String, Arc<filesystem::AttachedDisks>>>,
    uncommitted_allocations: StdMutex<HashMap<String, Weak<AllocationClaim>>>,
    pending_machine_teardowns: StdMutex<HashMap<String, Option<MachineRecord>>>,
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    stop_cgroup_override: StdMutex<Option<PathBuf>>,
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    stop_pid_override: StdMutex<Option<PathBuf>>,
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    egress_init_fault: StdMutex<Option<EgressInitFault>>,
    #[cfg(all(test, target_os = "linux"))]
    remove_disk_before_restore_commit: AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // External device servers are process-owned and cannot be adopted by a
        // later controller. Stop their VMMs before releasing the device owners.
        for (machine_id, attached) in self
            .active_filesystem_disks
            .get_mut()
            .expect("filesystem disks poisoned")
            .drain()
        {
            if let Err(error) = stop_machine_process_blocking(
                &machine_id,
                &jail_root(&self.config, &machine_id).join("firecracker.pid"),
                &firecracker_cgroup_dir(&self.config, &machine_id),
                Duration::from_millis(self.config.timeouts.process_stop_timeout_ms),
            ) {
                tracing::error!(%machine_id, %error, "could not stop external-disk VM; retaining its device owners");
                // A stuck VMM may still issue I/O. Releasing its device owners
                // would permit device-number reuse while it remains alive.
                std::mem::forget(attached);
            } else {
                attached.detach();
            }
        }
        for transport in self
            .egress_transports
            .get_mut()
            .expect("Firecracker egress map poisoned")
            .drain()
            .map(|(_, transport)| transport)
        {
            transport.close();
        }
    }
}

#[derive(Clone)]
pub struct FirecrackerSandboxBackend {
    external_proxy: Option<crate::egress::ExternalProxyConfig>,
    egress: Arc<EgressRuntime<FirecrackerSandboxHandle>>,
    shared: Arc<Shared>,
}

#[derive(Clone, Copy)]
enum ShutdownMode {
    Stop,
    Terminate,
}

impl FirecrackerSandboxBackend {
    #[cfg(test)]
    async fn stop_request(&self, request: SandboxRequest) -> Result<()> {
        self.shutdown_request(request, ShutdownMode::Stop).await
    }

    async fn shutdown_request(&self, request: SandboxRequest, mode: ShutdownMode) -> Result<()> {
        let persisted_machine_id = request
            .provider_state
            .as_ref()
            .map(parse_provider_state)
            .transpose()?
            .map(|state| state.machine_id);
        if let Some(machine_id) = persisted_machine_id.as_deref() {
            let machine_key_prefix = format!("fc-{}-", stable_id(request.sandbox_id.as_str()));
            if !valid_machine_id(machine_id) || !machine_id.starts_with(&machine_key_prefix) {
                bail!("Firecracker provider state does not match the requested sandbox key");
            }
        }
        let _lifecycle_guard = self
            .shared
            .lifecycle_locks
            .lock_sandbox(request.sandbox_id.as_str())
            .await;
        let machine_id = self
            .shared
            .warm_machines
            .lock()
            .await
            .get(request.sandbox_id.as_str())
            .map(|entry| entry.machine_id.clone())
            .or(persisted_machine_id)
            .unwrap_or_else(|| {
                let spec_hash = sandbox_spec_hash(&request.spec);
                machine_id(request.sandbox_id.as_str(), &spec_hash)
            });
        self.shared
            .shutdown_machine_locked(
                &machine_id,
                &request.sandbox_id,
                &request.spec.default_workdir,
                mode,
            )
            .await?;
        if matches!(mode, ShutdownMode::Terminate) {
            let marker = self.shared.workspace_restore_marker(&request.sandbox_id);
            tokio::task::spawn_blocking(move || clear_workspace_restore_requirement(&marker))
                .await??;
        }
        Ok(())
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn with_egress(
        mut self,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        upstream: Arc<dyn UpstreamResolver>,
    ) -> Self {
        self.egress = Arc::new(EgressRuntime::new(resolver, upstream));
        self
    }

    pub fn shutdown_egress(&self) {
        self.egress.shutdown();
    }

    /// Stops external-disk VMs before the controller releases their device owners.
    /// The allocation records are kept so a later controller requires a checkpoint restore.
    pub async fn shutdown_external_filesystems(&self) -> Result<()> {
        let machine_ids = self
            .shared
            .active_filesystem_disks
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut result = Ok(());
        for machine_id in machine_ids {
            let _guard = self.shared.lifecycle_locks.lock_machine(&machine_id).await;
            let shutdown = if self.shared.machine_teardown_pending(&machine_id) {
                self.shared.finish_machine_teardown(&machine_id).await
            } else {
                self.shared.stop_external_allocation(&machine_id).await
            };
            result = result.and(shutdown);
        }
        result
    }

    pub async fn acquire_request(
        &self,
        request: FirecrackerRequest,
    ) -> crate::SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.with_acquisition(|guard| async move {
            Ok(Arc::new(self.acquire_raw(request, guard).await?) as Arc<dyn ManagedSandboxHandle>)
        })
        .await
    }

    pub(super) async fn with_acquisition<T>(
        &self,
        build: impl AsyncFnOnce(Arc<AcquisitionGuard>) -> SandboxResult<T>,
    ) -> SandboxResult<T> {
        let guard = Arc::new(AcquisitionGuard {
            shared: Arc::clone(&self.shared),
            claim: StdMutex::default(),
        });
        let result = async {
            let value = build(Arc::clone(&guard)).await?;
            guard.commit().await?;
            Ok(value)
        }
        .await;
        if result.is_err()
            && let Some(rollback) = guard.rollback()
            && let Err(error) = rollback.await
        {
            tracing::warn!(%error, "joining Firecracker acquisition rollback failed");
        }
        result
    }

    #[tracing::instrument(name = "firecracker.acquire", skip_all)]
    pub(super) async fn acquire_raw(
        &self,
        request: FirecrackerRequest,
        acquisition: Arc<AcquisitionGuard>,
    ) -> crate::SandboxResult<FirecrackerSandboxHandle> {
        self.reap_stale_machines().await?;
        self.reap_expired_machines().await?;
        self.shared.reap_orphaned_fork_snapshot_templates().await;
        let request = self.resolve_request(request).await?;
        self.acquire_resolved_guarded(request, acquisition).await
    }

    pub async fn egress_source(
        &self,
        handle: &dyn ManagedSandboxHandle,
    ) -> Result<Option<Ipv4Addr>> {
        let Some(state) = handle.provider_state() else {
            return Ok(None);
        };
        let state = parse_provider_state(&state)?;
        let record = self
            .shared
            .load_machine_record(&state.machine_id)
            .await?
            .context("Firecracker sandbox manifest is missing")?;
        Ok(record.network_enabled.then(|| record.network().guest_ip))
    }

    async fn egress_transport(
        &self,
        policy: &crate::EgressPolicy,
    ) -> Result<Arc<dyn crate::egress::EgressTransport>> {
        Ok(Arc::new(
            native_egress_transport(
                &self.shared.config.state_root,
                policy,
                self.shared.config.egress_listen,
            )
            .await?,
        ))
    }

    pub async fn new(config: FirecrackerConfig) -> Result<Self> {
        Self::new_with_egress(config, None, Arc::new(PublicUpstreamResolver)).await
    }

    pub(crate) async fn new_with_egress(
        config: FirecrackerConfig,
        resolver: Option<Arc<dyn EgressCredentialResolver>>,
        upstream: Arc<dyn UpstreamResolver>,
    ) -> Result<Self> {
        let egress = Arc::new(EgressRuntime::new(resolver, upstream));
        tokio::task::spawn_blocking(move || Self::new_blocking(config, egress))
            .await
            .context("joining Firecracker backend construction")?
    }

    pub async fn terminate_all(&self) -> Result<usize> {
        let config = self.shared.config.clone();
        let capacity = tokio::task::spawn_blocking(move || {
            machine_capacity_state(&config.state_root, |candidate| {
                process_running(&jail_root(&config, candidate).join("firecracker.pid"))
            })
        })
        .await
        .context("joining Firecracker machine scan")??;
        let machine_ids = capacity
            .live_machine_ids
            .into_iter()
            .chain(capacity.dead_machine_ids)
            .collect::<Vec<_>>();
        for machine_id in &machine_ids {
            let _lifecycle_guard = self.shared.lifecycle_locks.lock_machine(machine_id).await;
            self.shared
                .warm_machines
                .lock()
                .await
                .retain(|_, entry| entry.machine_id != *machine_id);
            self.shared.cleanup_machine(machine_id, true).await?;
        }
        Ok(machine_ids.len())
    }

    fn new_blocking(
        mut config: FirecrackerConfig,
        egress: Arc<EgressRuntime<FirecrackerSandboxHandle>>,
    ) -> Result<Self> {
        let firecracker_version = validate_host_blocking(&config)?;
        fs::create_dir_all(&config.state_root).with_context(|| {
            format!(
                "creating Firecracker state root {}",
                config.state_root.display()
            )
        })?;
        fs::set_permissions(&config.state_root, Permissions::from_mode(0o700))?;
        for directory in [
            "artifacts",
            "cows",
            "jailer",
            "leases",
            "manifests",
            "slots",
            "snapshots",
            "workspaces",
        ] {
            let path = config.state_root.join(directory);
            fs::create_dir_all(&path)?;
            fs::set_permissions(path, Permissions::from_mode(0o700))?;
        }
        config.firecracker_bin = fs::canonicalize(&config.firecracker_bin)?;
        config.jailer_bin = fs::canonicalize(&config.jailer_bin)?;
        config.kernel = fs::canonicalize(&config.kernel)?;
        config.initramfs = fs::canonicalize(&config.initramfs)?;
        config.state_root = fs::canonicalize(&config.state_root)?;
        validate_private_root(&config.state_root)?;
        let state_lock_path = config.state_root.join("backend.lock");
        let state_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&state_lock_path)
            .with_context(|| {
                format!(
                    "opening Firecracker state-root lock {}",
                    state_lock_path.display()
                )
            })?;
        fs::set_permissions(&state_lock_path, Permissions::from_mode(0o600))?;
        flock(&state_lock, FlockOperation::NonBlockingLockExclusive).with_context(|| {
            format!(
                "locking Firecracker state root {}; another backend may still own it",
                config.state_root.display()
            )
        })?;
        // Best-effort reclamation of temporaries stranded by crashed prior
        // processes. Every publish in the state root stages under a dotted or
        // .tmp name and renames atomically, so anything still carrying a
        // staging name after a day is garbage that would otherwise accumulate
        // on the root-owned volume forever.
        super::firecracker_image::sweep_stale_image_artifacts(&config.state_root);
        for directory in ["artifacts", "snapshots"] {
            super::firecracker_image::sweep_stale_temporaries(
                &config.state_root.join(directory),
                |name| name.starts_with('.'),
            );
        }
        for directory in ["manifests", "leases"] {
            super::firecracker_image::sweep_stale_temporaries(
                &config.state_root.join(directory),
                |name| name.ends_with(".tmp"),
            );
        }
        config.kernel = cache_immutable_artifact(&config.state_root, "kernel", &config.kernel)?;
        config.initramfs =
            cache_immutable_artifact(&config.state_root, "initramfs", &config.initramfs)?;
        let host_fingerprint = firecracker_host_fingerprint(&config, firecracker_version)?;
        #[cfg(target_os = "macos")]
        {
            config.state_root = short_state_root(&config.state_root)?;
        }
        validate_jailed_socket_paths(&config)?;

        Ok(Self {
            external_proxy: None,
            egress,
            shared: Arc::new(Shared {
                config,
                host_fingerprint,
                _state_lock: state_lock,
                warm_machines: Mutex::new(HashMap::new()),
                egress_transports: StdMutex::new(HashMap::new()),
                lifecycle_locks: MachineLifecycleLocks::default(),
                capacity_gate: Mutex::new(()),
                starting_machines: Arc::new(StdMutex::new(HashSet::new())),
                filesystem_disks: StdMutex::new(HashMap::new()),
                active_filesystem_disks: StdMutex::new(HashMap::new()),
                uncommitted_allocations: StdMutex::default(),
                pending_machine_teardowns: StdMutex::default(),
                #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                stop_cgroup_override: StdMutex::default(),
                #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                stop_pid_override: StdMutex::default(),
                #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
                egress_init_fault: StdMutex::default(),
                #[cfg(all(test, target_os = "linux"))]
                remove_disk_before_restore_commit: AtomicBool::default(),
            }),
        })
    }

    async fn reap_stale_machines(&self) -> Result<()> {
        let pending = self
            .shared
            .pending_machine_teardowns
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for machine_id in pending {
            if let Some(_guard) = self.shared.lifecycle_locks.try_lock_machine(&machine_id)
                && let Err(error) = self.shared.finish_machine_teardown(&machine_id).await
            {
                tracing::debug!(%machine_id, %error, "machine teardown still pending");
            }
        }
        if self.shared.config.max_machines.is_none() {
            return Ok(());
        }
        let config = self.shared.config.clone();
        let capacity = tokio::task::spawn_blocking(move || {
            machine_capacity_state(&config.state_root, |candidate| {
                process_running(&jail_root(&config, candidate).join("firecracker.pid"))
            })
        })
        .await
        .context("joining Firecracker stale-machine scan")??;
        for machine_id in capacity.dead_machine_ids {
            let Some(_lifecycle_guard) = self.shared.lifecycle_locks.try_lock_machine(&machine_id)
            else {
                continue;
            };
            self.shared.cleanup_stale_machine(&machine_id).await?;
        }
        Ok(())
    }

    async fn reap_expired_machines(&self) -> Result<()> {
        let now = Instant::now();
        let mut expired = {
            let machines = self.shared.warm_machines.lock().await;
            machines
                .values()
                .filter_map(|entry| {
                    entry
                        .idle_ttl
                        .filter(|ttl| entry.last_used_at + *ttl <= now)
                        .map(|_| entry.machine_id.clone())
                })
                .collect::<Vec<_>>()
        };
        let state_root = self.shared.config.state_root.clone();
        let persisted = tokio::task::spawn_blocking(move || {
            expired_machine_ids(&state_root, SystemTime::now())
        })
        .await
        .context("joining Firecracker lease scan")??;
        expired.extend(persisted);

        let expired = expired.into_iter().collect::<HashSet<_>>();
        for machine_id in expired {
            let Some(_lifecycle_guard) = self.shared.lifecycle_locks.try_lock_machine(&machine_id)
            else {
                continue;
            };
            let state_root = self.shared.config.state_root.clone();
            let machine_id_for_check = machine_id.clone();
            let expired = tokio::task::spawn_blocking(move || {
                expired_machine_record(&state_root, &machine_id_for_check, SystemTime::now())
            })
            .await
            .context("joining Firecracker lease revalidation")??;
            let Some(record) = expired else {
                continue;
            };
            if self.shared.machine_teardown_pending(&machine_id) {
                continue;
            }
            self.shared
                .preserve_external_workspace(&record, &machine_lifecycle_key(&machine_id))
                .await?;
            self.shared
                .warm_machines
                .lock()
                .await
                .retain(|_, entry| entry.machine_id != machine_id);
            self.shared
                .cleanup_machine_with_record(&machine_id, true, Some(record))
                .await?;
        }
        Ok(())
    }

    async fn resolve_request(
        &self,
        request: FirecrackerRequest,
    ) -> crate::SandboxResult<FirecrackerRequest> {
        let mut request = prepare_request(request)?;
        validate_resource_shape(request.spec.resources.unwrap_or_default())?;
        let image = resolve_image(
            &self.shared.config.state_root,
            &request.spec.image,
            self.shared.config.image_size_gib,
            &self.shared.config.allowed_local_images,
            &self.shared.config.allowed_registries,
        )
        .await?;
        request.spec.image = image.to_string_lossy().into_owned();
        // Only warm sandboxes can be captured. Hash a new image now, so the first capture
        // does not have to.
        if request.lifecycle.idle_ttl.is_some() {
            tokio::task::spawn_blocking(move || {
                if let Err(error) = super::firecracker_image::image_digest(&image) {
                    tracing::warn!(image = %image.display(), %error, "hashing Firecracker image failed");
                }
            });
        }
        Ok(request)
    }

    // The caller holds the source machine's lifecycle lock until capture has
    // resumed the VM and published the immutable template.
    #[tracing::instrument(name = "firecracker.snapshot_capture", skip_all)]
    async fn capture_snapshot_locked(
        shared: &Arc<Shared>,
        request: &FirecrackerRequest,
        source_machine_id: &str,
        source_spec_hash: &str,
        template_key: String,
        lifecycle: SnapshotTemplateLifecycle,
    ) -> crate::SandboxResult<CapturedSnapshot> {
        if request.egress_proxy.is_some() {
            return Err(anyhow::anyhow!(PROXIED_SNAPSHOT_UNSUPPORTED).into());
        }
        if !request.spec.durable_file_systems.is_empty() || !request.spec.mounts.is_empty() {
            return Err(anyhow::anyhow!(
                "Firecracker snapshotting does not support durable filesystems or resource mounts"
            )
            .into());
        }
        validate_snapshot_key(&template_key)?;

        let source = shared
            .load_machine_record(source_machine_id)
            .await?
            .context("Firecracker snapshot source manifest is missing")?;
        if source.has_external_disks() {
            return Err(anyhow::anyhow!(
                "Firecracker RAM snapshots do not support external disks; use filesystem snapshots"
            )
            .into());
        }
        if source.spec_hash != source_spec_hash
            || sandbox_spec_hash(&request.spec) != source_spec_hash
        {
            return Err(
                anyhow::anyhow!("Firecracker snapshot source specification changed").into(),
            );
        }
        if !shared
            .host_fingerprint
            .matches_runtime(&source.runtime, request.spec.resources.unwrap_or_default())
        {
            return Err(anyhow::anyhow!(
                "Firecracker snapshot source runtime does not match the configured runtime"
            )
            .into());
        }
        if !process_running(&shared.pid_path(&source.machine_id)) {
            return Err(anyhow::anyhow!("Firecracker snapshot source is not running").into());
        }

        let guest = GuestClient::new(
            Arc::clone(shared),
            machine_from_record(&shared.config, source.clone()).vsock_path,
        );
        guest
            .sync_filesystem(&request.spec.default_workdir)
            .await
            .context("syncing Firecracker snapshot source filesystem")?;

        let config = shared.config.clone();
        let source_for_snapshot = source.clone();
        let key_for_snapshot = template_key.clone();
        let span = tracing::Span::current();
        let captured = tokio::task::spawn_blocking(move || {
            let _entered = span.enter();
            capture_snapshot_template(&config, &source_for_snapshot, &key_for_snapshot, lifecycle)
        })
        .await
        .context("joining Firecracker snapshot creation")?;
        let clock = guest.sync_clock().await;
        let lease = captured?;
        clock?;

        let resource_grant = (source.resource_grant.is_some()
            || source.runtime.growth_capacity.is_some())
        .then(|| balloon::resources(&source))
        .transpose()?;
        Ok(CapturedSnapshot {
            manifest: FirecrackerSnapshotManifest {
                format_version: SNAPSHOT_FORMAT_VERSION,
                resource_grant,
                template: false,
                template_key,
                spec_hash: source.spec_hash,
                source_network_slot: source.slot,
                runtime: source.runtime,
            },
            lease,
        })
    }

    async fn restore_snapshot(
        &self,
        request: FirecrackerRequest,
        manifest: FirecrackerSnapshotManifest,
        lifecycle: SnapshotTemplateLifecycle,
        captured_lease: Option<File>,
        acquisition: Arc<AcquisitionGuard>,
    ) -> crate::SandboxResult<FirecrackerSandboxHandle> {
        let spec_hash = sandbox_spec_hash(&request.spec);
        let machine_id = machine_id(request.sandbox_id.as_str(), &spec_hash);
        let lifecycle_guard = self
            .shared
            .lifecycle_locks
            .lock_sandbox(request.sandbox_id.as_str())
            .await;
        let backend = self.clone();
        tokio::spawn(
            async move {
                // Readiness retains lifecycle ownership after caller cancellation.
                let _lifecycle_guard = lifecycle_guard;
                backend
                    .restore_snapshot_locked(
                        request,
                        manifest,
                        lifecycle,
                        captured_lease,
                        (spec_hash, machine_id),
                        &acquisition,
                    )
                    .await
            }
            .in_current_span(),
        )
        .await
        .map_err(anyhow::Error::from)?
    }

    // The caller holds the target machine family's lifecycle lock. Fork holds
    // source and target together in deterministic order through publication so
    // another fork cannot replace its single-use template before restore.
    async fn restore_snapshot_locked(
        &self,
        request: FirecrackerRequest,
        manifest: FirecrackerSnapshotManifest,
        lifecycle: SnapshotTemplateLifecycle,
        captured_lease: Option<File>,
        identity: (String, String),
        acquisition: &AcquisitionGuard,
    ) -> crate::SandboxResult<FirecrackerSandboxHandle> {
        if request.egress_proxy.is_some() && !manifest.template {
            return Err(anyhow::anyhow!(PROXIED_SNAPSHOT_UNSUPPORTED).into());
        }
        let (spec_hash, machine_id) = identity;
        let template_key = manifest.template_key.clone();
        let restore = async {
            manifest.validate()?;
            if self.shared.filesystem_disks.lock().unwrap().contains_key(&request.sandbox_id) {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message: "Firecracker memory snapshot restore does not support external filesystem disks".into(),
                }.into());
            }
            if request.lifecycle.idle_ttl.is_none() {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message: "Firecracker snapshot restore requires a warm sandbox lifecycle"
                        .into(),
                }
                .into());
            }
            if !request.spec.durable_file_systems.is_empty() {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message: "Firecracker snapshot restore does not support durable filesystems"
                        .into(),
                }
                .into());
            }
            let expected_hash = if manifest.template {
                if request.spec.mounts.len()
                    > usize::from(self.shared.config.template_resource_slots)
                {
                    return Err(anyhow::anyhow!("template has too few resource slots").into());
                }
                if !(request
                    .spec
                    .mounts
                    .iter()
                    .all(|mount| mount.access == crate::SandboxMountAccess::ReadWrite))
                {
                    return Err(anyhow::anyhow!(
                        "template resources must be private writable disks"
                    )
                    .into());
                }
                template_spec_hash(&request.spec)
            } else {
                spec_hash.clone()
            };
            if expected_hash != manifest.spec_hash {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message:
                        "Firecracker snapshot specification does not match the requested sandbox"
                            .into(),
                }
                .into());
            }
            if !self.shared.host_fingerprint.matches_runtime(
                &manifest.runtime,
                request.spec.resources.unwrap_or_default(),
            ) {
                return Err(crate::SandboxFailure::SnapshotUnavailable {
                    message: "Firecracker snapshot runtime does not match the configured runtime"
                        .into(),
                }
                .into());
            }

            self.shared.finish_machine_teardown(&machine_id).await?;
            let capacity_reservation = self.shared.reserve_machine_capacity(&machine_id).await?;
            let config = self.shared.config.clone();
            let key = template_key.clone();
            let memory_mib = manifest.runtime.mapped_memory_mib();
            let template_ready = tokio::task::spawn_blocking(move || {
                snapshot_template_ready(&config, &key, memory_mib)
            })
            .await
            .context("joining Firecracker snapshot template validation")??;
            if !template_ready {
                return Err(crate::SandboxFailure::SnapshotUnavailable {
                    message: format!(
                        "Firecracker snapshot {template_key} is not available on this host"
                    ),
                }
                .into());
            }
            let snapshot_lease = match captured_lease {
                Some(lease) => lease,
                None => {
                    let config = self.shared.config.clone();
                    let lease_key = template_key.clone();
                    tokio::task::spawn_blocking(move || {
                        open_snapshot_template_lease(&config, &lease_key)
                    })
                    .await
                    .context("joining Firecracker snapshot lease acquisition")??
                }
            };
            let (record, claim) = self
                .shared
                .new_machine_record(
                    &request,
                    &machine_id,
                    &spec_hash,
                    Some(SnapshotMachineRecord::Ram {
                        template: SnapshotTemplateReference {
                            key: template_key.clone(),
                            lifecycle,
                        },
                        source_network_slot: manifest.source_network_slot,
                        runtime: manifest.runtime.clone(),
                    }),
                    manifest.resource_grant,
                    Vec::new(),
                )
                .await?;
            acquisition.arm(&record, claim, None);
            drop(snapshot_lease);
            self.acquire_resolved_locked(
                request,
                spec_hash,
                machine_id.clone(),
                ResolvedAcquisition::Restore {
                    capacity: capacity_reservation,
                    preparation: DiskPreparation::Fresh,
                    record: Box::new(record),
                },
                acquisition,
            )
            .await
        }
        .await;

        match restore {
            Err(error)
                if lifecycle == SnapshotTemplateLifecycle::Machine && !acquisition.is_armed() =>
            {
                if let Err(cleanup_error) =
                    self.shared.remove_snapshot_template(&template_key).await
                {
                    return Err(error.context(format!(
                        "cleaning up failed single-use Firecracker snapshot also failed: {cleanup_error:#}"
                    )));
                }
                Err(error)
            }
            result => result,
        }
    }

    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    async fn acquire_resolved(
        &self,
        request: FirecrackerRequest,
    ) -> SandboxResult<FirecrackerSandboxHandle> {
        self.with_acquisition(async |guard| self.acquire_resolved_guarded(request, guard).await)
            .await
    }

    async fn acquire_resolved_guarded(
        &self,
        request: FirecrackerRequest,
        acquisition: Arc<AcquisitionGuard>,
    ) -> SandboxResult<FirecrackerSandboxHandle> {
        let spec_hash = sandbox_spec_hash(&request.spec);
        let one_shot = request.lifecycle.idle_ttl.is_none();
        let machine_id = if one_shot {
            let sequence = ONE_SHOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            one_shot_machine_id(request.sandbox_id.as_str(), &spec_hash, sequence)
        } else {
            machine_id(request.sandbox_id.as_str(), &spec_hash)
        };
        let lifecycle_guard = self
            .shared
            .lifecycle_locks
            .lock_sandbox(request.sandbox_id.as_str())
            .await;
        let backend = self.clone();
        tokio::spawn(
            async move {
                let _lifecycle_guard = lifecycle_guard;
                let marker = backend.shared.workspace_restore_marker(&request.sandbox_id);
                if tokio::fs::try_exists(marker).await? {
                    return Err(crate::SandboxFailure::InvalidRequest {
                        message: "external workspace requires a filesystem checkpoint restore"
                            .into(),
                    }
                    .into());
                }
                if backend
                    .shared
                    .uncommitted_allocation(&machine_id)
                    .is_some_and(|claim| !claim.can_adopt())
                {
                    return Err(anyhow!(
                        "Firecracker filesystem restore has not committed its disks"
                    )
                    .into());
                }
                let disks = backend.shared.fresh_disk_bindings(&request.sandbox)?;
                backend
                    .acquire_resolved_locked(
                        request,
                        spec_hash,
                        machine_id,
                        ResolvedAcquisition::Ordinary(disks),
                        &acquisition,
                    )
                    .await
            }
            .in_current_span(),
        )
        .await
        .map_err(anyhow::Error::from)?
    }

    // The caller holds this machine family's lifecycle lock. The capacity
    // reservation remains live until the VMM is running or fully cleaned up,
    // while unrelated machine families may launch concurrently.
    async fn acquire_resolved_locked(
        &self,
        request: FirecrackerRequest,
        spec_hash: String,
        target_machine_id: String,
        launch: ResolvedAcquisition,
        acquisition: &AcquisitionGuard,
    ) -> crate::SandboxResult<FirecrackerSandboxHandle> {
        let one_shot = request.lifecycle.idle_ttl.is_none();
        let stable_machine_id = machine_id(request.sandbox_id.as_str(), &spec_hash);
        let machine_key_prefix = format!("fc-{}-", stable_id(request.sandbox_id.as_str()));
        let resources = request.spec.resources.unwrap_or_default();
        if self.shared.machine_teardown_pending(&target_machine_id) {
            return Err(anyhow!("Firecracker machine teardown is pending").into());
        }
        let restoring = matches!(&launch, ResolvedAcquisition::Restore { .. });
        let (mut existing, mut fresh_disks, capacity_reservation, preparation) = match launch {
            ResolvedAcquisition::Ordinary(disks) => (
                self.shared.load_machine_record(&target_machine_id).await?,
                disks,
                None,
                DiskPreparation::Fresh,
            ),
            ResolvedAcquisition::Restore {
                capacity,
                preparation,
                record,
            } => (Some(*record), None, Some(capacity), preparation),
        };
        if let Some(record) = &existing {
            if let Some(disks) = fresh_disks.take()
                && self
                    .shared
                    .disk_owners(record)?
                    .is_none_or(|active| !Arc::ptr_eq(&active, &disks))
            {
                return Err(anyhow!(
                    "fresh external filesystem disks require a sandbox without an allocation"
                )
                .into());
            }
        } else {
            let family = self.shared.machine_family(&request.sandbox_id).await?;
            if fresh_disks.is_some() && !family.is_empty() {
                return Err(anyhow!(
                    "fresh external filesystem disks require a sandbox without an allocation"
                )
                .into());
            }
            if fresh_disks
                .as_ref()
                .and_then(|disks| disks.workspace_capacity())
                .is_some()
                && let Some(workspace) = request.spec.durable_file_systems.first()
            {
                let path = workspace_disk(
                    &self.shared.config,
                    &workspace_id(&request.sandbox_id, &workspace.name),
                );
                match tokio::fs::symlink_metadata(path).await {
                    Ok(_) => {
                        return Err(crate::SandboxFailure::InvalidRequest {
                            message: "attaching an external device to an existing workspace requires a filesystem checkpoint restore".into(),
                        }.into());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            for record in family {
                record.validate_replacement()?;
            }
        }
        if existing.as_ref().is_none_or(|record| {
            record.spec_hash != spec_hash
                || !self
                    .shared
                    .host_fingerprint
                    .matches_runtime(&record.runtime, resources)
        }) {
            self.shared
                .host_fingerprint
                .validate_resources(resources)
                .map_err(|error| crate::SandboxFailure::InvalidRequest {
                    message: error.to_string(),
                })?;
        }

        if preparation != DiskPreparation::Staged
            && let Some(workspace) = request.spec.durable_file_systems.first()
            && let Some(size) = workspace.size_bytes
        {
            let capacity = if let Some(record) = existing
                .as_ref()
                .filter(|record| record.is_external_disk(filesystem::DiskRole::Workspace))
            {
                self.shared
                    .disk_owners(record)?
                    .and_then(|disks| disks.workspace_capacity())
                    .context("external workspace disk is missing")?
            } else if let Some(capacity) = fresh_disks
                .as_ref()
                .and_then(|disks| disks.workspace_capacity())
            {
                capacity
            } else {
                let path = workspace_disk(
                    &self.shared.config,
                    &workspace_id(&request.sandbox_id, &workspace.name),
                );
                match tokio::fs::metadata(&path).await {
                    Ok(metadata) => metadata.len(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => size.get(),
                    Err(error) => {
                        return Err(anyhow::Error::new(error)
                            .context(format!("checking workspace disk {}", path.display()))
                            .into());
                    }
                }
            };
            if capacity < size.get() {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message: "growing an existing Firecracker workspace requires a filesystem checkpoint restore".into(),
                }.into());
            }
        }

        if let Some(state) = request
            .provider_state
            .as_ref()
            .map(parse_provider_state)
            .transpose()?
            && (state.machine_id != stable_machine_id || state.spec_hash != spec_hash)
        {
            if !valid_machine_id(&state.machine_id)
                || !state.machine_id.starts_with(&machine_key_prefix)
            {
                return Err(anyhow::anyhow!(
                    "Firecracker provider state does not match the requested sandbox key"
                )
                .into());
            }
            self.shared.validate_replacement(&state.machine_id).await?;
            self.shared.cleanup_machine(&state.machine_id, true).await?;
            if state.machine_id == target_machine_id {
                existing = None;
            }
        }

        if !one_shot {
            let replaced = self
                .shared
                .warm_machines
                .lock()
                .await
                .get(request.sandbox_id.as_str())
                .filter(|entry| entry.spec_hash != spec_hash)
                .cloned();
            if let Some(entry) = replaced {
                self.shared.validate_replacement(&entry.machine_id).await?;
                self.shared.cleanup_machine(&entry.machine_id, true).await?;
                if entry.machine_id == target_machine_id {
                    existing = None;
                }
                self.shared
                    .warm_machines
                    .lock()
                    .await
                    .remove(&request.sandbox_id);
            }
        }

        let _capacity_reservation = match capacity_reservation {
            Some(reservation) => reservation,
            None => {
                self.shared
                    .reserve_machine_capacity(&target_machine_id)
                    .await?
            }
        };
        let machine = self
            .shared
            .ensure_machine(
                &request,
                (&target_machine_id, &spec_hash),
                existing,
                if restoring {
                    MachineStart::Restore(preparation)
                } else {
                    MachineStart::Acquire(fresh_disks)
                },
                acquisition,
            )
            .await?;
        if !one_shot {
            self.shared.touch_machine_lease(&target_machine_id).await?;
            self.shared.warm_machines.lock().await.insert(
                request.sandbox_id.clone(),
                WarmMachineEntry {
                    egress_proxy: request.egress_proxy,
                    networking: request.policy.networking.clone(),
                    machine_id: target_machine_id.clone(),
                    spec_hash: spec_hash.clone(),
                    idle_ttl: request.lifecycle.idle_ttl,
                    last_used_at: Instant::now(),
                },
            );
        }
        acquisition.adopt(&target_machine_id);

        let id = if one_shot {
            format!("firecracker-oneshot:{target_machine_id}")
        } else {
            format!("firecracker:{target_machine_id}")
        };
        Ok(FirecrackerSandboxHandle {
            egress: None,
            id,
            machine,
            request,
            spec_hash,
            shared: Arc::clone(&self.shared),
            one_shot,
        })
    }

    async fn acquire_managed(
        &self,
        request: SandboxRequest,
        snapshot: Option<FirecrackerSnapshotManifest>,
    ) -> crate::SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.with_acquisition(async |acquisition| {
            self.egress
                .acquire(
                    crate::egress::AcquisitionMode::Acquire,
                    request.clone(),
                    self.external_proxy.as_ref(),
                    |policy| async move { self.egress_transport(&policy).await },
                    |egress| async move {
                        let request = FirecrackerRequest {
                            sandbox: request,
                            egress_proxy: egress.as_ref().map(|egress| egress.endpoints()),
                        };
                        let mut handle = match snapshot {
                            Some(snapshot) => {
                                self.restore_snapshot(
                                    self.resolve_request(request).await?,
                                    snapshot,
                                    SnapshotTemplateLifecycle::Snapshot,
                                    None,
                                    acquisition,
                                )
                                .await?
                            }
                            None => self.acquire_raw(request, acquisition).await?,
                        };
                        if let Some(egress) = egress {
                            let _guard = self
                                .shared
                                .lifecycle_locks
                                .lock_machine(&handle.machine.record.machine_id)
                                .await;
                            self.shared
                                .initialize_egress_locked(&mut handle, egress)
                                .await?;
                        }
                        Ok(handle)
                    },
                    std::future::ready(Ok(())),
                )
                .await
                .map(|handle| handle as Arc<dyn crate::ManagedSandboxHandle>)
        })
        .await
    }
}

#[async_trait]
impl ManagedSandboxBackend for FirecrackerSandboxBackend {
    fn host_resource_reservation(
        &self,
        resources: SandboxResourceShape,
        snapshot: Option<&SnapshotPayload>,
    ) -> Result<SandboxResourceShape> {
        validate_resource_shape(resources)?;
        let saved = match snapshot {
            Some(payload) if filesystem::is_format(&payload.format) => {
                filesystem::resource_grant(payload)?
            }
            Some(payload) => {
                let manifest = FirecrackerSnapshotManifest::from_payload(payload.clone())?;
                Some(balloon::validate_grant(
                    &manifest.runtime,
                    manifest.resource_grant,
                )?)
            }
            None => None,
        };
        let mut reservation = saved.map_or(resources, |grant| max_resources(grant, resources));
        reservation.memory_mib = u32::try_from(
            self.shared
                .config
                .memory_footprint_mib(reservation.memory_mib.get()),
        )?
        .try_into()?;
        Ok(reservation)
    }

    fn with_external_proxy(
        &self,
        proxy: crate::egress::ExternalProxyConfig,
    ) -> Result<Arc<dyn ManagedSandboxBackend>> {
        proxy.validate()?;
        Ok(Arc::new(Self {
            external_proxy: Some(proxy),
            ..self.clone()
        }))
    }

    async fn materialize_resources(
        &self,
        request: crate::resources::MaterializeResourcesRequest,
    ) -> Result<Vec<crate::FileSystemMount>> {
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || {
            crate::resources::ResourceStore::image_store(
                &config.state_root,
                gib_bytes(config.workspace_size_gib, "workspace")?,
            )?
            .materialize_images(request)
        })
        .await?
    }

    async fn remove_thread_resources(
        &self,
        agent: crate::AgentId,
        thread: crate::ThreadId,
    ) -> Result<()> {
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || {
            crate::resources::ResourceStore::image_store(
                &config.state_root,
                gib_bytes(config.workspace_size_gib, "workspace")?,
            )?
            .remove_thread(agent, thread)
        })
        .await?
    }

    fn is_local(&self) -> bool {
        true
    }

    fn capabilities(&self) -> crate::SandboxBackendCapabilities {
        crate::SandboxBackendCapabilities {
            durable_file_systems: true,
            default_workdir: Some(crate::SANDBOX_MAIN_MOUNT_DIR.to_string()),
            networking_always_enabled: false,
        }
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        &CONSUMABLE_SNAPSHOT_FORMATS
    }

    async fn resolve_image(&self, image: &str) -> Result<crate::ResolvedSandboxImage> {
        let path = resolve_image(
            &self.shared.config.state_root,
            image,
            self.shared.config.image_size_gib,
            &self.shared.config.allowed_local_images,
            &self.shared.config.allowed_registries,
        )
        .await?;
        tokio::task::spawn_blocking(move || {
            let file = File::open(path.with_extension("config.json"))?;
            let configuration = serde_json::from_reader(std::io::Read::take(file, 65_536))?;
            Ok(crate::ResolvedSandboxImage {
                image: path.to_string_lossy().into_owned(),
                configuration,
            })
        })
        .await
        .context("joining Firecracker image configuration read")?
    }

    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.acquire_managed(request, None).await
    }

    async fn suspend(
        &self,
        request: SandboxRequest,
        kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        if kind != crate::SnapshotKind::Filesystem {
            return Err(anyhow!("Firecracker full suspension is not implemented").into());
        }
        let id = request.sandbox_id.clone();
        self.egress
            .suspend(
                &id,
                filesystem::snapshot_filesystem(Arc::clone(&self.shared), request, true, false),
            )
            .await
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("Firecracker sandboxes do not support external attachments")
    }

    async fn delete_snapshot(&self, payload: SnapshotPayload) -> Result<()> {
        self.shared.delete_snapshot(payload).await
    }

    #[tracing::instrument(name = "firecracker.terminate", skip_all)]
    async fn terminate(&self, request: SandboxRequest) -> Result<()> {
        let id = request.sandbox_id.clone();
        self.egress
            .terminate(&id, self.shutdown_request(request, ShutdownMode::Terminate))
            .await
    }

    async fn fork_sandbox(
        &self,
        source: SandboxRequest,
        target: SandboxRequest,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        source
            .policy
            .validate_basic("Firecracker snapshot source")?;
        target
            .policy
            .validate_basic("Firecracker snapshot target")?;
        let mut source = prepare_request(source.into())?;
        let target = self.resolve_request(target.into()).await?;
        if source.sandbox_id == target.sandbox_id {
            bail!("Firecracker fork source and target must be different sandboxes")
        }
        let target_spec_hash = sandbox_spec_hash(&target.spec);
        let target_machine_id = machine_id(&target.sandbox_id, &target_spec_hash);
        let lifecycle_guards = self
            .shared
            .lifecycle_locks
            .lock_sandbox_pair(&source.sandbox_id, &target.sandbox_id)
            .await;
        let source_entry = self
            .shared
            .warm_machines
            .lock()
            .await
            .get(&source.sandbox_id)
            .cloned()
            .context("Firecracker fork source is not active")?;
        let source_record = self
            .shared
            .load_machine_record(&source_entry.machine_id)
            .await?
            .context("Firecracker fork source manifest is missing")?;
        source.spec.image = source_record.resolved_image.clone();
        if sandbox_spec_hash(&source.spec) != source_record.spec_hash {
            bail!("Firecracker fork source specification does not match the running machine")
        }
        if source.spec != target.spec {
            bail!("Firecracker fork source and target specifications must match")
        }

        let template_key = fork_snapshot_template_key(&source_record, &target_machine_id);
        let captured = Self::capture_snapshot_locked(
            &self.shared,
            &source,
            &source_record.machine_id,
            &source_record.spec_hash,
            template_key,
            SnapshotTemplateLifecycle::Machine,
        )
        .await?;
        let backend = self.clone();
        self.with_acquisition(async |acquisition| {
            tokio::spawn(
                async move {
                    let _lifecycle_guards = lifecycle_guards;
                    Ok(Arc::new(
                        backend
                            .restore_snapshot_locked(
                                target,
                                captured.manifest,
                                SnapshotTemplateLifecycle::Machine,
                                Some(captured.lease),
                                (target_spec_hash, target_machine_id),
                                &acquisition,
                            )
                            .await?,
                    ) as Arc<dyn ManagedSandboxHandle>)
                }
                .in_current_span(),
            )
            .await
            .map_err(anyhow::Error::from)?
        })
        .await
        .map_err(anyhow::Error::from)
    }

    #[tracing::instrument(name = "firecracker.restore", skip_all)]
    async fn acquire_from_snapshot(
        &self,
        request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        if filesystem::is_format(&payload.format) {
            return self.acquire_filesystem_snapshot(request, payload).await;
        }
        self.acquire_managed(
            request,
            Some(FirecrackerSnapshotManifest::from_payload(payload)?),
        )
        .await
    }
}

pub(super) struct FirecrackerSandboxHandle {
    egress: Option<Arc<SandboxEgress>>,
    id: String,
    machine: Machine,
    request: FirecrackerRequest,
    spec_hash: String,
    shared: Arc<Shared>,
    one_shot: bool,
}

#[async_trait]
impl ManagedSandboxHandle for FirecrackerSandboxHandle {
    async fn command_environment(&self) -> Result<HashMap<String, String>> {
        match &self.egress {
            Some(egress) => egress.environment(),
            None => Ok(HashMap::new()),
        }
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn provider_state(&self) -> Option<Value> {
        (!self.one_shot).then(|| {
            serde_json::to_value(FirecrackerProviderState {
                machine_id: self.machine.record.machine_id.clone(),
                spec_hash: self.spec_hash.clone(),
                guest_ip: self
                    .machine
                    .record
                    .network_enabled
                    .then(|| self.machine.record.network().guest_ip),
            })
            .expect("Firecracker provider state should serialize")
        })
    }

    fn effective_image(&self) -> Option<String> {
        Some(self.request.spec.image.clone())
    }

    async fn is_running(&self) -> Result<Option<bool>> {
        self.shared
            .is_running(&self.machine.record.machine_id)
            .await
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput> {
        let command = SandboxEgress::prepare_command(self.egress.as_deref(), command)?;
        let command = command.as_ref();
        let output = GuestClient::new(Arc::clone(&self.shared), self.machine.vsock_path.clone())
            .exec(&self.request.spec, command)
            .await;
        if self.one_shot {
            let _lifecycle_guard = self
                .shared
                .lifecycle_locks
                .lock_machine(&self.machine.record.machine_id)
                .await;
            let cleanup = self
                .shared
                .cleanup_machine(&self.machine.record.machine_id, true)
                .await;
            return match (output, cleanup) {
                (Ok(output), Ok(())) => Ok(output),
                (Ok(_), Err(error)) | (Err(error), _) => Err(error),
            };
        }
        {
            touch_machine(
                &self.shared,
                &self.shared.warm_machines,
                self.request.sandbox_id.as_str(),
                &self.machine.record.machine_id,
            )
            .await?;
        }
        output
    }

    async fn exec_with_guest_liveness(
        &self,
        command: &SandboxCommand,
    ) -> crate::SandboxResult<SandboxCommandOutput> {
        if self.one_shot {
            return Ok(self.exec(command).await?);
        }
        GuestClient::new(Arc::clone(&self.shared), self.machine.vsock_path.clone())
            .with_liveness_probe(self.exec(command))
            .await
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<SandboxProcessParts> {
        let command = SandboxEgress::prepare_command(self.egress.as_deref(), command)?;
        let command = command.as_ref();
        let cleanup_machine_id = self
            .one_shot
            .then(|| self.machine.record.machine_id.clone());
        let process = GuestClient::new(Arc::clone(&self.shared), self.machine.vsock_path.clone())
            .start_process(&self.request.spec, command, cleanup_machine_id)
            .await?;
        if !self.one_shot {
            touch_machine(
                &self.shared,
                &self.shared.warm_machines,
                self.request.sandbox_id.as_str(),
                &self.machine.record.machine_id,
            )
            .await?;
        }
        Ok(process)
    }

    async fn start_terminal(
        &self,
        command: &SandboxCommand,
        size: SandboxTerminalSize,
    ) -> Result<SandboxTerminalParts> {
        let command = SandboxEgress::prepare_command(self.egress.as_deref(), command)?;
        let command = command.as_ref();
        let cleanup_machine_id = self
            .one_shot
            .then(|| self.machine.record.machine_id.clone());
        let terminal = GuestClient::new(Arc::clone(&self.shared), self.machine.vsock_path.clone())
            .start_terminal(&self.request.spec, command, size, cleanup_machine_id)
            .await?;
        if !self.one_shot {
            touch_machine(
                &self.shared,
                &self.shared.warm_machines,
                self.request.sandbox_id.as_str(),
                &self.machine.record.machine_id,
            )
            .await?;
        }
        Ok(terminal)
    }

    fn supports_tcp(&self) -> bool {
        true
    }

    #[tracing::instrument(name = "firecracker.connect_tcp", skip_all)]
    async fn connect_tcp(&self, port: u16) -> Result<Option<BoxSandboxTcpStream>> {
        if !self.machine.record.network_enabled {
            bail!("Firecracker sandbox does not have networking enabled");
        }
        let network = self.machine.record.network();
        connect_guest_tcp(&self.shared.config.state_root, &network, port)
            .await
            .map(Some)
    }

    fn live_resource_ceiling(&self) -> Option<SandboxResourceShape> {
        self.machine
            .record
            .runtime
            .growth_capacity
            .map(|capacity| capacity.resources)
    }

    async fn live_resource_grant(&self) -> Result<Option<SandboxResourceShape>> {
        let _guard = self
            .shared
            .lifecycle_locks
            .lock_machine(&self.machine.record.machine_id)
            .await;
        let record = self
            .shared
            .load_machine_record(&self.machine.record.machine_id)
            .await?
            .context("Firecracker allocation is missing")?;
        Ok(Some(balloon::resources(&record)?))
    }

    async fn expand_resources(
        &self,
        resources: SandboxResourceShape,
    ) -> crate::SandboxResult<crate::SandboxResourceUpdate> {
        let shared = Arc::clone(&self.shared);
        let machine_id = self.machine.record.machine_id.clone();
        // Grant queries must not overtake growth that has already been dispatched.
        let guard = shared.lifecycle_locks.lock_machine(&machine_id).await;
        let task = async move {
            let _guard = guard;
            let record = shared
                .load_machine_record(&machine_id)
                .await?
                .context("Firecracker expansion source is missing")?;
            let guest = GuestClient::new(
                Arc::clone(&shared),
                machine_from_record(&shared.config, record.clone()).vsock_path,
            );
            let config = shared.config.clone();
            let host_capacity = shared
                .host_fingerprint
                .growth_capacity
                .ok_or_else(|| crate::SandboxFailure::InvalidRequest {
                    message: "Firecracker live resource growth is disabled".into(),
                })?
                .resources;
            let deadline = balloon::deadline(resources.memory_mib.get());
            let span = tracing::Span::current();
            let update = tokio::task::spawn_blocking(move || {
                span.in_scope(|| {
                    balloon::expand(&config, &record, resources, host_capacity, deadline)
                })
            })
            .await
            .map_err(anyhow::Error::from)??;
            if !matches!(update, crate::SandboxResourceUpdate::Applied { .. }) {
                return Ok(update);
            }
            Ok(
                match guest
                    .ensure_online_cpus(resources.vcpu_count.get(), deadline)
                    .await
                {
                    Ok(()) => update,
                    Err(error) => crate::SandboxResourceUpdate::Incomplete {
                        reservation: resources,
                        error: error.into(),
                    },
                },
            )
        };
        tokio::spawn(task.in_current_span())
            .await
            .map_err(anyhow::Error::from)?
    }

    #[tracing::instrument(name = "firecracker.stop", skip_all)]
    async fn stop(&self) -> Result<()> {
        let _sandbox_guard = self
            .shared
            .lifecycle_locks
            .lock_sandbox(&self.request.sandbox_id)
            .await;
        // One-shot execution uses a separate machine lock for its cleanup.
        let _one_shot_guard = if self.one_shot {
            Some(
                self.shared
                    .lifecycle_locks
                    .lock_machine(&self.machine.record.machine_id)
                    .await,
            )
        } else {
            None
        };
        self.shared
            .shutdown_machine_locked(
                &self.machine.record.machine_id,
                &self.request.sandbox_id,
                &self.request.spec.default_workdir,
                ShutdownMode::Stop,
            )
            .await?;
        if let Some(egress) = &self.egress {
            egress.close();
        }
        Ok(())
    }

    async fn detach(&self) -> Result<SandboxAttachment> {
        bail!("Firecracker sandboxes cannot be detached")
    }

    async fn delete_snapshot(&self, payload: SnapshotPayload) -> Result<()> {
        self.shared.delete_snapshot(payload).await
    }

    async fn snapshot(&self, kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        if kind == crate::SnapshotKind::Filesystem {
            return filesystem::snapshot_filesystem(
                Arc::clone(&self.shared),
                self.request.sandbox.clone(),
                false,
                false,
            )
            .await;
        }
        self.capture_snapshot(false).await
    }

    async fn snapshot_template(&self, kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        if kind == crate::SnapshotKind::Filesystem {
            return filesystem::snapshot_filesystem(
                Arc::clone(&self.shared),
                self.request.sandbox.clone(),
                false,
                true,
            )
            .await;
        }
        self.capture_snapshot(true).await
    }
}

impl FirecrackerSandboxHandle {
    async fn capture_snapshot(&self, template: bool) -> crate::SandboxResult<SnapshotPayload> {
        if template {
            if self.request.policy != SandboxNetworkPolicy::Disabled.into() {
                return Err(anyhow::anyhow!(
                    "template capture requires disabled networking and no credentials"
                )
                .into());
            }
            if !self.machine.record.network_enabled {
                return Err(anyhow::anyhow!(
                    "template capture requires a network device for restore"
                )
                .into());
            }
        }
        // TODO: Retain lifecycle ownership through blocking capture after cancellation.
        // A queued capture can outlive this guard, letting growth make its saved grant
        // and disk-space estimate stale.
        let _lifecycle_guard = self
            .shared
            .lifecycle_locks
            .lock_machine(&self.machine.record.machine_id)
            .await;
        let mut captured = FirecrackerSandboxBackend::capture_snapshot_locked(
            &self.shared,
            &self.request,
            &self.machine.record.machine_id,
            &self.spec_hash,
            explicit_snapshot_template_key(&self.machine.record, Uuid::new_v4()),
            SnapshotTemplateLifecycle::Snapshot,
        )
        .await?;
        if template {
            captured.manifest.template = true;
            captured.manifest.spec_hash = template_spec_hash(&self.request.spec);
        }
        drop(captured.lease);

        // The generic Exo payload stays small: copying multi-gigabyte RAM and
        // disk images through conversation storage would defeat local snapshot
        // restores. The reference is intentionally usable only by a backend
        // sharing this private Firecracker state root.
        Ok(captured.manifest.into_payload()?)
    }
}

impl Shared {
    async fn track_egress_locked(
        &self,
        machine_id: &str,
        transport: Arc<dyn crate::egress::EgressTransport>,
    ) -> Result<()> {
        ensure!(
            self.is_running(machine_id).await? == Some(true),
            "egress VM is no longer running"
        );
        ensure!(!transport.is_closed(), "egress listener is closed");
        let previous = self
            .egress_transports
            .lock()
            .expect("Firecracker egress map poisoned")
            .insert(machine_id.to_owned(), transport.clone());
        if let Some(previous) = previous
            && !Arc::ptr_eq(&previous, &transport)
        {
            previous.close();
        }
        Ok(())
    }

    async fn initialize_egress_locked(
        &self,
        handle: &mut FirecrackerSandboxHandle,
        egress: Arc<SandboxEgress>,
    ) -> Result<()> {
        let record = &handle.machine.record;
        self.track_egress_locked(&record.machine_id, egress.transport())
            .await?;
        let source = record.network().guest_ip;
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        let source = if let Some(fault) = self.egress_init_fault.lock().unwrap().take() {
            if let Some(path) = fault.stop_pid_override {
                *self.stop_pid_override.lock().unwrap() = Some(path);
            }
            Ipv4Addr::UNSPECIFIED
        } else {
            source
        };
        egress.initialize(handle, source).await?;
        handle.egress = Some(egress);
        Ok(())
    }

    async fn is_running(&self, machine_id: &str) -> Result<Option<bool>> {
        if !valid_machine_id(machine_id) {
            bail!("invalid Firecracker machine id");
        }
        let pid_path = self.pid_path(machine_id);
        let state_root = self.config.state_root.clone();
        let machine_id = machine_id.to_owned();
        tokio::task::spawn_blocking(move || {
            if expired_machine_record(&state_root, &machine_id, SystemTime::now())?.is_some() {
                return Ok(Some(false));
            }
            observe_machine_process(&pid_path)
        })
        .await
        .context("joining Firecracker liveness observation")?
    }

    fn close_egress(&self, machine_id: &str) {
        if let Some(transport) = self
            .egress_transports
            .lock()
            .expect("Firecracker egress map poisoned")
            .remove(machine_id)
        {
            transport.close();
        }
    }

    async fn delete_snapshot(&self, payload: SnapshotPayload) -> Result<()> {
        if filesystem::is_format(&payload.format) {
            let config = self.config.clone();
            return tokio::task::spawn_blocking(move || {
                filesystem::delete_capture(&config, payload)
            })
            .await?;
        }
        let manifest = FirecrackerSnapshotManifest::from_payload(payload)?;
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let directory = snapshot_template_dir(&config, &manifest.template_key)?;
            if !directory.try_exists()? {
                return Ok(());
            }
            File::create(directory.join(SNAPSHOT_DELETE_FILE))?.sync_all()?;
            reap_orphaned_fork_snapshot_templates_blocking(&config)?;
            Ok(())
        })
        .await
        .context("joining Firecracker snapshot deletion")?
    }

    async fn reap_orphaned_fork_snapshot_templates(&self) {
        let config = self.config.clone();
        match tokio::task::spawn_blocking(move || {
            reap_orphaned_fork_snapshot_templates_blocking(&config)
        })
        .await
        {
            Ok(Ok(removed)) => {
                for template_key in removed {
                    tracing::info!(
                        template_key,
                        "reaped orphaned Firecracker fork snapshot template"
                    );
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "failed scanning Firecracker fork snapshot templates"
                );
            }
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "failed joining Firecracker fork snapshot template scan"
                );
            }
        }
    }

    #[tracing::instrument(name = "firecracker.capacity", skip_all)]
    async fn reserve_machine_capacity(
        &self,
        machine_id: &str,
    ) -> crate::SandboxResult<MachineCapacityReservation> {
        let Some(max_machines) = self.config.max_machines else {
            return Ok(MachineCapacityReservation::inactive(Arc::clone(
                &self.starting_machines,
            )));
        };
        let _capacity_guard = self.capacity_gate.lock().await;
        let config = self.config.clone();
        let mut capacity = tokio::task::spawn_blocking(move || {
            machine_capacity_state(&config.state_root, |candidate| {
                process_running(&jail_root(&config, candidate).join("firecracker.pid"))
            })
        })
        .await
        .context("joining Firecracker capacity scan")??;
        capacity.live_machine_ids.extend(
            self.pending_machine_teardowns
                .lock()
                .unwrap()
                .keys()
                .cloned(),
        );

        let mut starting_machines = self
            .starting_machines
            .lock()
            .expect("Firecracker starting-machine set must not be poisoned");
        admit_machine_capacity(
            max_machines,
            &capacity.live_machine_ids,
            &mut starting_machines,
            machine_id,
        )?;
        drop(starting_machines);
        Ok(MachineCapacityReservation {
            machine_id: Some(machine_id.to_string()),
            starting_machines: Arc::clone(&self.starting_machines),
        })
    }

    async fn cleanup_stale_machine(self: &Arc<Self>, machine_id: &str) -> Result<()> {
        let starting = self
            .starting_machines
            .lock()
            .expect("Firecracker starting-machine set must not be poisoned")
            .contains(machine_id);
        if starting || process_running(&self.pid_path(machine_id)) {
            return Ok(());
        }
        let Some(record) = self.load_machine_record(machine_id).await? else {
            return Ok(());
        };
        if record.has_external_disks() || self.machine_teardown_pending(machine_id) {
            return Ok(());
        }
        self.warm_machines
            .lock()
            .await
            .retain(|_, entry| entry.machine_id != machine_id);
        self.cleanup_machine(machine_id, true).await?;
        tracing::info!(machine_id, "reaped stale Firecracker machine record");
        Ok(())
    }

    async fn validate_replacement(&self, machine_id: &str) -> SandboxResult<()> {
        if let Some(record) = self.load_machine_record(machine_id).await? {
            record.validate_replacement()?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "firecracker.ensure_machine", skip_all)]
    async fn ensure_machine(
        self: &Arc<Self>,
        request: &FirecrackerRequest,
        (machine_id, spec_hash): (&str, &str),
        existing: Option<MachineRecord>,
        start: MachineStart,
        acquisition: &AcquisitionGuard,
    ) -> SandboxResult<Machine> {
        let restoring = matches!(&start, MachineStart::Restore(_));
        let (fresh_disks, preparation) = match start {
            MachineStart::Acquire(disks) => (disks, DiskPreparation::Fresh),
            MachineStart::Restore(preparation) => (None, preparation),
        };
        let resources = request.spec.resources.unwrap_or_default();
        let runtime = existing
            .as_ref()
            .filter(|record| {
                self.host_fingerprint
                    .matches_runtime(&record.runtime, resources)
            })
            .map_or_else(
                || self.host_fingerprint.for_resources(resources),
                |record| record.runtime.clone(),
            );
        let reusing_existing_machine = existing
            .as_ref()
            .is_some_and(|record| record.spec_hash == spec_hash && record.runtime == runtime);
        if !restoring && let Some(record) = existing.as_ref() {
            if !reusing_existing_machine {
                record.validate_replacement()?;
                self.cleanup_machine(machine_id, true).await?;
            } else {
                let machine = machine_from_record(&self.config, record.clone());
                let running = process_running(&self.pid_path(machine_id));
                if running {
                    self.attached_disks(record).await?;
                }
                if running
                    && GuestClient::new(Arc::clone(self), machine.vsock_path.clone())
                        .ping()
                        .await
                        .is_ok()
                {
                    let (persisted, refresh_firewall) = {
                        let warm = self.warm_machines.lock().await;
                        let entry = warm
                            .get(&request.sandbox_id)
                            .filter(|entry| entry.machine_id == machine_id);
                        (
                            entry.is_none(),
                            record.network_enabled
                                && entry.is_none_or(|entry| {
                                    entry.egress_proxy != request.egress_proxy
                                        || entry.networking != request.policy.networking
                                }),
                        )
                    };
                    if persisted {
                        self.validate_persisted_local_disks(request, record).await?;
                    }
                    if !record.network_enabled && request.egress_proxy.is_some() {
                        return Err(
                            anyhow!("the running Firecracker VM has no network device").into()
                        );
                    }
                    // TODO: Reapply memory limits on warm adoption even when nothing grew.
                    // Changing memory_overhead_percent across restarts can leave memory.max
                    // inconsistent with host_resource_reservation.
                    self.initialize_resources(&machine.record, Some(resources.cpu_millis()))
                        .await?;

                    if refresh_firewall {
                        let network = machine.record.network();
                        let config = self.config.clone();
                        let policy = request.policy.clone();
                        let proxy = request.egress_proxy;
                        tokio::task::spawn_blocking(move || {
                            let rules = format!(
                                "delete table inet {}\n{}",
                                network.nft_table,
                                network_firewall_rules(&config, &network, &policy, proxy)?
                            );
                            apply_firewall(&config.state_root, &network, &rules)
                        })
                        .await
                        .context("joining Firecracker firewall update")??;
                        // Track the rules that were installed even if a later
                        // acquisition step (such as proxy setup) fails.
                        if let Some(entry) =
                            self.warm_machines.lock().await.get_mut(&request.sandbox_id)
                            && entry.machine_id == machine_id
                        {
                            entry.egress_proxy = proxy;
                            entry.networking = request.policy.networking.clone();
                        }
                    }
                    return Ok(machine);
                }
                self.host_fingerprint
                    .validate_resources(balloon::resources(record)?)?;
                self.cleanup_machine(machine_id, false).await?;
            }
        }

        let record = match existing {
            Some(record) if reusing_existing_machine => record,
            _ => {
                let external = fresh_disks
                    .as_ref()
                    .map_or_else(Vec::new, |disks| disks.roles());
                let (record, claim) = self
                    .new_machine_record(request, machine_id, spec_hash, None, None, external)
                    .await?;
                acquisition.arm(&record, claim, None);
                if let Some(disks) = fresh_disks {
                    self.active_filesystem_disks
                        .lock()
                        .unwrap()
                        .insert(machine_id.to_owned(), disks);
                }
                record
            }
        };
        let restarting = !restoring && reusing_existing_machine;
        let preparation = if restarting && record.has_external_disks() {
            DiskPreparation::Restart
        } else {
            preparation
        };
        let machine = machine_from_record(&self.config, record);
        let ready = async {
            let readiness = self
                .prepare_and_launch(request, &machine.record, preparation)
                .await?;
            match readiness {
                GuestReadiness::Signal(listener) => {
                    wait_for_guest(self, machine_id, listener).await?
                }
                GuestReadiness::Probe => wait_for_restored_guest(self, &machine).await?,
            }
            GuestClient::new(Arc::clone(self), machine.vsock_path.clone())
                .sync_clock()
                .await?;
            self.initialize_resources(&machine.record, None).await?;
            if machine.record.network_enabled
                && machine
                    .record
                    .snapshot_network_slot
                    .is_some_and(|slot| slot != machine.record.slot)
            {
                // A clone must use its own address, including after resuming guest memory.
                self.reconfigure_restored_network(&machine).await?;
            }
            if machine.record.snapshot_template.is_some() && !request.spec.mounts.is_empty() {
                let mounts = request
                    .spec
                    .mounts
                    .iter()
                    .enumerate()
                    .map(
                        |(index, mount)| exo_firecracker_protocol::GuestResourceMount {
                            device: format!("/dev/vd{}", char::from(b'c' + index as u8)),
                            path: mount.guest_path.clone(),
                            read_only: mount.access == crate::SandboxMountAccess::ReadOnly,
                        },
                    )
                    .collect();
                GuestClient::new(Arc::clone(self), machine.vsock_path.clone())
                    .mount_resources(mounts)
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = ready {
            if restarting && let Err(cleanup_error) = self.cleanup_machine(machine_id, false).await
            {
                tracing::warn!(%cleanup_error, machine_id, "failed cleaning up unsuccessful Firecracker restart");
            }
            return Err(error.into());
        }
        Ok(machine)
    }

    async fn initialize_resources(
        self: &Arc<Self>,
        record: &MachineRecord,
        adopted_boot_cpu_millis: Option<u32>,
    ) -> Result<()> {
        if record.runtime.growth_capacity.is_some() {
            let resources = balloon::resources(record)?;
            let deadline = balloon::deadline(resources.memory_mib.get());
            let config = self.config.clone();
            let record_for_limits = record.clone();
            let span = tracing::Span::current();
            tokio::task::spawn_blocking(move || {
                span.in_scope(|| {
                    let record = &record_for_limits;
                    let cgroup = firecracker_cgroup_dir(&config, &record.machine_id);
                    if resources.memory_mib.get() > record.runtime.memory_mib {
                        // A journaled expansion can precede the host-limit writes.
                        balloon::apply_host_memory_limits(&config, &cgroup, resources)?;
                    }
                    if adopted_boot_cpu_millis.is_some_and(|boot| resources.cpu_millis() > boot) {
                        let cpu_max = cgroup.join("cpu.max");
                        let quota = balloon::cpu_quota(resources.cpu_millis());
                        if cfg!(target_os = "linux")
                            && fs::read_to_string(&cpu_max)?.trim() != quota
                        {
                            fs::write(cpu_max, quota)?;
                        }
                    }
                    balloon::initialize_until(&config, record, deadline)
                })
            })
            .await??;
            GuestClient::new(
                Arc::clone(self),
                machine_from_record(&self.config, record.clone()).vsock_path,
            )
            .ensure_online_cpus(resources.vcpu_count.get(), deadline)
            .await?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "firecracker.restore_network", skip_all)]
    async fn reconfigure_restored_network(self: &Arc<Self>, machine: &Machine) -> Result<()> {
        // Snapshot memory contains the source guest's configured IP, while each
        // clone gets a distinct host TAP/resource slot. Reset the address before
        // exposing the clone's TCP endpoint.
        // https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md
        // https://github.com/firecracker-microvm/firecracker/blob/main/docs/network-setup.md
        let network = machine.record.network();
        GuestClient::new(Arc::clone(self), machine.vsock_path.clone())
            .configure_network(network.guest_ip, network.guest_gateway, 30)
            .await
    }

    async fn load_machine_record(&self, machine_id: &str) -> Result<Option<MachineRecord>> {
        let path = self.manifest_path(machine_id);
        tokio::task::spawn_blocking(move || {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("reading Firecracker manifest {}", path.display())
                    });
                }
            };
            let record = serde_json::from_slice::<MachineRecord>(&bytes)
                .with_context(|| format!("decoding Firecracker manifest {}", path.display()))?;
            Ok(Some(record))
        })
        .await
        .context("joining Firecracker manifest read")?
    }

    async fn machine_family(&self, sandbox_id: &str) -> Result<Vec<MachineRecord>> {
        let prefix = format!("fc-{}-", stable_id(sandbox_id));
        let directory = self.config.state_root.join("manifests");
        tokio::task::spawn_blocking(move || {
            let mut records = Vec::new();
            for entry in fs::read_dir(directory)? {
                let path = entry?.path();
                let Some(id) = path.file_stem().and_then(|id| id.to_str()) else {
                    continue;
                };
                if !id.starts_with(&prefix) || path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                let bytes = fs::read(&path)
                    .with_context(|| format!("reading Firecracker manifest {}", path.display()))?;
                let record: MachineRecord = serde_json::from_slice(&bytes)
                    .with_context(|| format!("decoding Firecracker manifest {}", path.display()))?;
                ensure!(
                    record.machine_id == id,
                    "mismatched Firecracker manifest {}",
                    path.display()
                );
                records.push(record);
            }
            Ok(records)
        })
        .await?
    }

    async fn touch_machine_lease(&self, machine_id: &str) -> Result<()> {
        let state_root = self.config.state_root.clone();
        let machine_id = machine_id.to_string();
        tokio::task::spawn_blocking(move || touch_machine_lease(&state_root, &machine_id))
            .await
            .context("joining Firecracker lease update")?
    }

    fn uncommitted_allocation(&self, machine_id: &str) -> Option<Arc<AllocationClaim>> {
        self.uncommitted_allocations
            .lock()
            .unwrap()
            .get(machine_id)
            .and_then(Weak::upgrade)
    }

    fn forget_uncommitted_allocation(&self, machine_id: &str, claim: &Weak<AllocationClaim>) {
        let mut allocations = self.uncommitted_allocations.lock().unwrap();
        if allocations
            .get(machine_id)
            .is_some_and(|current| current.ptr_eq(claim))
        {
            allocations.remove(machine_id);
        }
    }

    async fn rollback_acquire(self: &Arc<Self>, allocation: Arc<AllocationClaim>) -> Result<()> {
        let _guard = self
            .lifecycle_locks
            .lock_machine(&allocation.machine_id)
            .await;
        let claim = Arc::downgrade(&allocation);
        // Only the final unfinished acquisition can tear down the allocation.
        // Take the reference under the lifecycle lock so a queued retry can
        // adopt it before cleanup starts.
        let Some(allocation) = Arc::into_inner(allocation) else {
            return Ok(());
        };
        self.forget_uncommitted_allocation(&allocation.machine_id, &claim);
        if allocation.committed.load(Ordering::Acquire) {
            return Ok(());
        }
        // The slot number can be reused. The open claim pins the identity of
        // this allocation even if it was replaced while egress was initialized.
        if allocation.owns_slot(&self.config.state_root)? {
            self.teardown_machine(&allocation.machine_id, None).await?;
        }
        Ok(())
    }

    #[tracing::instrument(name = "firecracker.allocate_machine", skip_all)]
    async fn new_machine_record(
        &self,
        request: &FirecrackerRequest,
        machine_id: &str,
        spec_hash: &str,
        snapshot: Option<SnapshotMachineRecord>,
        resource_grant: Option<SandboxResourceShape>,
        external_disks: Vec<filesystem::DiskRole>,
    ) -> Result<(MachineRecord, File)> {
        ensure!(
            !self.machine_teardown_pending(machine_id),
            "Firecracker machine teardown is pending"
        );
        let state_root = self.config.state_root.clone();
        let machine_id = machine_id.to_string();
        let spec_hash = spec_hash.to_string();
        let resolved_image = request.spec.image.clone();
        let network_enabled = request.egress_proxy.is_some()
            || network_device_enabled(&self.config, &request.policy.networking);
        let workspace_id = if !matches!(snapshot, Some(SnapshotMachineRecord::Ram { .. })) {
            request
                .spec
                .durable_file_systems
                .first()
                .map(|file_system| workspace_id(&request.sandbox_id, &file_system.name))
        } else {
            None
        };
        let resource_paths = request
            .spec
            .mounts
            .iter()
            .map(|m| m.guest_path.clone())
            .collect();
        let idle_ttl_seconds = request.lifecycle.idle_ttl.map(|ttl| ttl.as_secs());
        let resources = request.spec.resources.unwrap_or_default();
        self.host_fingerprint.validate_resources(resources)?;
        let runtime = match &snapshot {
            Some(SnapshotMachineRecord::Ram { runtime, .. }) => runtime.clone(),
            _ => self.host_fingerprint.for_resources(resources),
        };
        let resource_grant = resource_grant
            .or_else(|| {
                (runtime.growth_capacity.is_some() || resources.cpu_millis.is_some())
                    .then_some(resources)
            })
            .map(|grant| max_resources(grant, resources));
        balloon::validate_grant(&runtime, resource_grant)?;
        self.host_fingerprint
            .validate_resources(resource_grant.unwrap_or(resources))?;
        tokio::task::spawn_blocking(move || {
            let (snapshot_template, snapshot_network_slot, recovery_checkpoint) = match snapshot {
                Some(SnapshotMachineRecord::Ram {
                    template,
                    source_network_slot,
                    ..
                }) => {
                    validate_snapshot_key(&template.key)?;
                    (Some(template), Some(source_network_slot), None)
                }
                Some(SnapshotMachineRecord::WorkspaceRecovery(key)) => (None, None, Some(key)),
                None => (None, None, None),
            };
            let (slot, claim) = if snapshot_template.is_some() {
                allocate_resource_slot_from(&state_root, &machine_id, 0)?
            } else {
                allocate_resource_slot(&state_root, &machine_id)?
            };
            let mut record = MachineRecord {
                machine_id,
                spec_hash,
                runtime,
                resource_grant,
                external_disks,
                resolved_image,
                slot,
                network_enabled,
                workspace_id,
                resource_paths,
                idle_ttl_seconds,
                snapshot_template,
                snapshot_network_slot,
                workspace_recovery: None,
            };
            let written = (|| {
                if let Some(checkpoint_key) = recovery_checkpoint {
                    let metadata = claim.metadata()?;
                    record.workspace_recovery = Some(WorkspaceRecovery {
                        checkpoint_key,
                        slot_device: metadata.dev(),
                        slot_inode: metadata.ino(),
                    });
                }
                write_manifest(&state_root, &record)
            })();
            if let Err(error) = written {
                if let Err(release_error) =
                    release_resource_slot(&state_root, record.slot, &record.machine_id)
                {
                    return Err(error.context(format!(
                        "also failed to release resource slot: {release_error:#}"
                    )));
                }
                return Err(error);
            }
            Ok((record, claim))
        })
        .await
        .context("joining Firecracker machine allocation")?
    }

    #[tracing::instrument(name = "firecracker.prepare_launch", skip_all)]
    async fn prepare_and_launch(
        &self,
        request: &FirecrackerRequest,
        record: &MachineRecord,
        preparation: DiskPreparation,
    ) -> Result<GuestReadiness> {
        let attached = self.disk_owners(record)?;
        let config = self.config.clone();
        let request = request.clone();
        let record = record.clone();
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || {
            let _entered = span.enter();
            let network = record.network();
            let result = (|| {
                let root = jail_root(&config, &record.machine_id);
                match preparation {
                    DiskPreparation::Fresh => {
                        if let Some(attached) = attached {
                            attached.install(&root, jailer_uid(&config, &record)?)?
                        }
                    }
                    DiskPreparation::Staged | DiskPreparation::Restart => {
                        if let Some(attached) = attached {
                            attached.validate(&root)?;
                        }
                        validate_local_disks(&config, &request, &record, &root, preparation)?;
                    }
                }
                if record.network_enabled {
                    prepare_network(
                        &config,
                        &network,
                        &request.policy,
                        request.egress_proxy,
                        jailer_uid(&config, &record)?,
                    )?;
                }
                prepare_and_launch_blocking(&config, &request, &record, preparation)
            })();
            if result.is_err() && record.network_enabled {
                cleanup_network_blocking(&config.state_root, &network);
            }
            result
        })
        .await
        .context("joining Firecracker launch task")?
    }

    // Stop leaves the VM and its network usable if syncing fails. Terminate
    // still destroys it after a failed or timed-out sync. Neither path boots a VM.
    async fn shutdown_machine_locked(
        self: &Arc<Self>,
        machine_id: &str,
        sandbox_id: &str,
        workdir: &str,
        mode: ShutdownMode,
    ) -> Result<()> {
        let record = self.load_machine_record(machine_id).await?;
        if let Some(record) = &record
            && (record.workspace_id.is_some() || !record.resource_paths.is_empty())
            && process_running(&self.pid_path(machine_id))
        {
            // Firecracker's clean-shutdown API is x86-only. On every architecture,
            // sync the durable filesystem through the guest before terminating the
            // VMM so completed writes are not stranded in the guest page cache.
            // https://github.com/firecracker-microvm/firecracker/blob/main/docs/api_requests/actions.md#intel-and-amd-only-sendctrlaltdel
            let paths = record
                .resource_paths
                .iter()
                .map(String::as_str)
                .chain(record.workspace_id.as_ref().map(|_| workdir));
            let machine = machine_from_record(&self.config, record.clone());
            let guest = GuestClient::new(Arc::clone(self), machine.vsock_path);
            for path in paths {
                if let Err(error) = guest.sync_filesystem(path).await {
                    match mode {
                        ShutdownMode::Stop => {
                            return Err(error)
                                .context("syncing Firecracker durable filesystem before stop");
                        }
                        ShutdownMode::Terminate => {
                            tracing::warn!(machine_id, %error, "durable filesystem sync failed; terminating Firecracker VM anyway");
                        }
                    }
                }
            }
        }
        if matches!(mode, ShutdownMode::Stop)
            && let Some(record) = &record
        {
            self.preserve_external_workspace(record, &sandbox_lifecycle_key(sandbox_id))
                .await?;
        }
        self.warm_machines
            .lock()
            .await
            .retain(|_, entry| entry.machine_id != machine_id);
        self.teardown_machine(machine_id, record).await
    }

    #[tracing::instrument(name = "firecracker.stop_process", skip_all)]
    async fn stop_machine_process(&self, machine_id: &str) -> Result<()> {
        let pid_path = self.pid_path(machine_id);
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        let pid_path = self
            .stop_pid_override
            .lock()
            .unwrap()
            .take()
            .unwrap_or(pid_path);
        let cgroup = firecracker_cgroup_dir(&self.config, machine_id);
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        let cgroup = self
            .stop_cgroup_override
            .lock()
            .unwrap()
            .take()
            .unwrap_or(cgroup);
        let machine_id = machine_id.to_string();
        let timeout = Duration::from_millis(self.config.timeouts.process_stop_timeout_ms);
        tokio::task::spawn_blocking(move || {
            stop_machine_process_blocking(&machine_id, &pid_path, &cgroup, timeout)
        })
        .await
        .context("joining Firecracker stop task")?
    }

    #[tracing::instrument(name = "firecracker.cleanup_network", skip_all)]
    async fn cleanup_network(&self, network: &NetworkConfig) {
        let network = network.clone();
        let state_root = self.config.state_root.clone();
        if let Err(error) =
            tokio::task::spawn_blocking(move || cleanup_network_blocking(&state_root, &network))
                .await
        {
            tracing::warn!(%error, "failed to join Firecracker network cleanup task");
        }
    }

    async fn cleanup_machine(
        self: &Arc<Self>,
        machine_id: &str,
        delete_rootfs: bool,
    ) -> Result<()> {
        let record = self.load_machine_record(machine_id).await?;
        self.cleanup_machine_with_record(machine_id, delete_rootfs, record)
            .await
    }

    async fn cleanup_machine_with_record(
        self: &Arc<Self>,
        machine_id: &str,
        delete_rootfs: bool,
        record: Option<MachineRecord>,
    ) -> Result<()> {
        if let Some(record) = &record
            && !record.resource_paths.is_empty()
            && process_running(&self.pid_path(machine_id))
        {
            let machine = machine_from_record(&self.config, record.clone());
            let guest = GuestClient::new(Arc::clone(self), machine.vsock_path);
            for path in &record.resource_paths {
                if let Err(error) = guest.sync_filesystem(path).await {
                    tracing::warn!(machine_id, %error, "resource filesystem sync failed before Firecracker cleanup");
                }
            }
        }
        if delete_rootfs {
            self.teardown_machine(machine_id, record).await
        } else {
            self.cleanup_machine_after_sync(machine_id, false, record)
                .await
        }
    }

    #[tracing::instrument(name = "firecracker.cleanup", skip_all)]
    async fn cleanup_machine_after_sync(
        self: &Arc<Self>,
        machine_id: &str,
        delete_rootfs: bool,
        record: Option<MachineRecord>,
    ) -> Result<()> {
        self.close_egress(machine_id);
        if !valid_machine_id(machine_id) {
            bail!("invalid Firecracker machine id: {machine_id}");
        }
        self.stop_machine_process(machine_id).await?;
        if delete_rootfs {
            self.release_filesystem_disks(machine_id).await?;
        }
        if delete_rootfs && let Some(record) = record.as_ref() {
            let cow = snapshot_cow_path(&self.config, &record.machine_id);
            tokio::task::spawn_blocking(move || {
                if cow.try_exists()? {
                    fs::remove_file(&cow).with_context(|| {
                        format!("removing Firecracker snapshot overlay {}", cow.display())
                    })?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await
            .context("joining Firecracker snapshot overlay cleanup")??;
        }
        if let Some(record) = record.as_ref().filter(|record| record.network_enabled) {
            self.cleanup_network(&record.network()).await;
        }
        let cgroup_dir = firecracker_cgroup_dir(&self.config, machine_id);
        let timeout = Duration::from_millis(self.config.timeouts.process_stop_timeout_ms);
        tokio::task::spawn_blocking(move || remove_firecracker_cgroup(&cgroup_dir, timeout))
            .await
            .context("joining Firecracker cgroup cleanup")??;
        if !delete_rootfs
            && record
                .as_ref()
                .is_some_and(|record| record.snapshot_template.is_some())
        {
            let jail_dir = self.jail_dir(machine_id);
            tokio::task::spawn_blocking(move || remove_directory_if_present(&jail_dir))
                .await
                .context("joining Firecracker snapshot jail cleanup")??;
        }
        if delete_rootfs
            && let Some(template) = record.as_ref().and_then(|record| {
                record
                    .snapshot_template
                    .as_ref()
                    .filter(|template| template.lifecycle == SnapshotTemplateLifecycle::Machine)
            })
        {
            self.remove_snapshot_template(&template.key).await?;
        }
        if delete_rootfs {
            let jail_dir = self.jail_dir(machine_id);
            let manifest = self.manifest_path(machine_id);
            let lease = lease_path(&self.config.state_root, machine_id);
            let slot_claim = record
                .as_ref()
                .map(|record| (record.slot, record.machine_id.clone()));
            let state_root = self.config.state_root.clone();
            tokio::task::spawn_blocking(move || {
                remove_directory_if_present(&jail_dir)?;
                if manifest.try_exists()? {
                    fs::remove_file(&manifest).with_context(|| {
                        format!("removing Firecracker manifest {}", manifest.display())
                    })?;
                }
                if lease.try_exists()? {
                    fs::remove_file(&lease).with_context(|| {
                        format!("removing Firecracker lease {}", lease.display())
                    })?;
                }
                if let Some((slot, machine_id)) = slot_claim {
                    release_resource_slot(&state_root, slot, &machine_id)?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await
            .context("joining Firecracker file cleanup")??;
            self.pending_machine_teardowns
                .lock()
                .unwrap()
                .remove(machine_id);
            self.reap_orphaned_fork_snapshot_templates().await;
        }
        Ok(())
    }

    fn has_active_filesystem_disks(&self, machine_id: &str) -> bool {
        self.active_filesystem_disks
            .lock()
            .unwrap()
            .contains_key(machine_id)
    }

    async fn release_filesystem_disks(&self, machine_id: &str) -> Result<()> {
        let disks = self
            .active_filesystem_disks
            .lock()
            .unwrap()
            .remove(machine_id);
        if let Some(disks) = disks {
            tokio::task::spawn_blocking(move || disks.detach()).await?;
        }
        Ok(())
    }

    async fn stop_external_allocation(self: &Arc<Self>, machine_id: &str) -> Result<()> {
        self.cleanup_machine(machine_id, false).await?;
        self.release_filesystem_disks(machine_id).await?;
        self.warm_machines
            .lock()
            .await
            .retain(|_, entry| entry.machine_id != machine_id);
        Ok(())
    }

    fn machine_teardown_pending(&self, machine_id: &str) -> bool {
        self.pending_machine_teardowns
            .lock()
            .unwrap()
            .contains_key(machine_id)
    }

    // The caller holds the machine lifecycle lock. Keep the slot owner available
    // for retry even if cleanup has already removed its on-disk manifest.
    async fn teardown_machine(
        self: &Arc<Self>,
        machine_id: &str,
        record: Option<MachineRecord>,
    ) -> Result<()> {
        self.mark_teardown_pending(machine_id, record);
        let result = self.finish_machine_teardown(machine_id).await;
        if result.is_err() {
            self.retry_machine_teardown(machine_id.to_owned());
        }
        result
    }

    fn mark_teardown_pending(&self, machine_id: &str, record: Option<MachineRecord>) {
        self.pending_machine_teardowns
            .lock()
            .unwrap()
            .entry(machine_id.to_owned())
            .or_insert(record);
    }

    async fn finish_machine_teardown(self: &Arc<Self>, machine_id: &str) -> Result<()> {
        let pending = self
            .pending_machine_teardowns
            .lock()
            .unwrap()
            .get(machine_id)
            .cloned();
        let Some(saved_record) = pending else {
            return Ok(());
        };
        let record = match saved_record {
            Some(record) => Some(record),
            None => {
                let record = self.load_machine_record(machine_id).await?;
                if let Some(record) = &record {
                    self.pending_machine_teardowns
                        .lock()
                        .unwrap()
                        .insert(machine_id.to_owned(), Some(record.clone()));
                }
                record
            }
        };
        self.cleanup_machine_after_sync(machine_id, true, record)
            .await?;
        self.warm_machines
            .lock()
            .await
            .retain(|_, entry| entry.machine_id != machine_id);
        Ok(())
    }

    fn retry_machine_teardown(self: &Arc<Self>, machine_id: String) {
        let shared = Arc::downgrade(self);
        let configured = self.config.timeouts.process_stop_timeout_ms;
        let delay = Duration::from_millis(if configured == 0 {
            FirecrackerTimeouts::default().process_stop_timeout_ms
        } else {
            configured
        });
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(delay).await;
                let Some(shared) = shared.upgrade() else {
                    break;
                };
                let _guard = shared.lifecycle_locks.lock_machine(&machine_id).await;
                match shared.finish_machine_teardown(&machine_id).await {
                    Ok(()) => break,
                    Err(error) => {
                        tracing::debug!(%machine_id, %error, "machine teardown still pending")
                    }
                }
            }
        });
    }

    async fn remove_snapshot_template(&self, key: &str) -> Result<()> {
        let snapshot = snapshot_template_dir(&self.config, key)?;
        tokio::task::spawn_blocking(move || remove_directory_if_present(&snapshot))
            .await
            .context("joining Firecracker snapshot cleanup")?
    }

    fn manifest_path(&self, machine_id: &str) -> PathBuf {
        manifest_path(&self.config.state_root, machine_id)
    }

    fn workspace_restore_marker(&self, sandbox_id: &str) -> PathBuf {
        workspace_restore_marker(&self.config.state_root, &sandbox_lifecycle_key(sandbox_id))
    }

    async fn preserve_external_workspace(
        &self,
        record: &MachineRecord,
        family: &str,
    ) -> Result<()> {
        if let Some(requirement) = self.external_workspace_requirement(record, family)? {
            requirement.save_async().await?;
        }
        Ok(())
    }

    fn external_workspace_requirement(
        &self,
        record: &MachineRecord,
        family: &str,
    ) -> Result<Option<WorkspaceRestoreRequirement>> {
        if !record.is_external_disk(filesystem::DiskRole::Workspace) {
            return Ok(None);
        }
        let workspace = record
            .workspace_id
            .clone()
            .context("external workspace allocation has no workspace ID")?;
        let marker = workspace_restore_marker(&self.config.state_root, family);
        Ok(Some(WorkspaceRestoreRequirement { marker, workspace }))
    }

    async fn validate_persisted_local_disks(
        &self,
        request: &SandboxRequest,
        record: &MachineRecord,
    ) -> Result<()> {
        if record.workspace_id.is_none() && record.resource_paths.is_empty() {
            return Ok(());
        }
        let config = self.config.clone();
        let request = request.clone();
        let record = record.clone();
        tokio::task::spawn_blocking(move || {
            let root = jail_root(&config, &record.machine_id);
            validate_local_disks(&config, &request, &record, &root, DiskPreparation::Restart)
        })
        .await
        .context("joining Firecracker persisted disk validation")?
    }

    fn jail_dir(&self, machine_id: &str) -> PathBuf {
        jail_dir(&self.config, machine_id)
    }

    fn pid_path(&self, machine_id: &str) -> PathBuf {
        jail_root(&self.config, machine_id).join("firecracker.pid")
    }
}

fn prepare_request(request: FirecrackerRequest) -> crate::SandboxResult<FirecrackerRequest> {
    validate_request(request).map_err(|error| {
        crate::SandboxFailure::InvalidRequest {
            message: error.to_string(),
        }
        .into()
    })
}

fn validate_request(mut request: FirecrackerRequest) -> Result<FirecrackerRequest> {
    if let Some(proxy) = request.egress_proxy {
        proxy.validate()?;
    } else {
        request
            .policy
            .validate_basic("Firecracker without a configured egress runtime")?;
    }
    if request.spec.image.trim().is_empty() {
        request.spec.image = super::default_firecracker_image();
    }
    ensure!(
        request.spec.mounts.len() <= MAX_RESOURCE_MOUNTS,
        "Firecracker supports at most {MAX_RESOURCE_MOUNTS} resource mounts"
    );
    for (index, mount) in request.spec.mounts.iter().enumerate() {
        ensure!(
            mount.internal,
            "Firecracker does not support host bind mounts; declare a filesystem resource instead"
        );
        let path = Path::new(&mount.guest_path);
        ensure!(
            path.is_absolute()
                && path != Path::new("/")
                && path.components().all(|c| matches!(
                    c,
                    std::path::Component::RootDir | std::path::Component::Normal(_)
                ))
                && !mount.guest_path.contains('\0'),
            "resource mount path must be absolute and normalized"
        );
        for other in &request.spec.mounts[..index] {
            crate::resources::validate_mount_overlap(&mount.guest_path, &other.guest_path)?;
        }
        for workspace in &request.spec.durable_file_systems {
            if !path
                .strip_prefix(&workspace.mount_path)
                .is_ok_and(|relative| !relative.as_os_str().is_empty())
            {
                crate::resources::validate_mount_overlap(&mount.guest_path, &workspace.mount_path)?;
            }
        }
    }
    match request.spec.durable_file_systems.as_slice() {
        [] => {}
        [file_system] => {
            if let Some(size) = file_system.size_bytes {
                ensure!(
                    size.get().is_multiple_of(4096),
                    "Firecracker workspace size must be a multiple of 4096 bytes"
                );
            }
            if file_system.mode == FileSystemMountMode::ReadOnly {
                bail!("Firecracker durable workspace must be read-write");
            }
            let mount = Path::new(&file_system.mount_path);
            let workdir = Path::new(&request.spec.default_workdir);
            ensure!(
                mount.is_absolute()
                    && mount != Path::new("/")
                    && !file_system.mount_path.contains('\0')
                    && !file_system.mount_path.chars().any(char::is_whitespace)
                    && workdir.starts_with(mount)
                    && [mount, workdir]
                        .iter()
                        .all(|path| path.components().all(|part| {
                            matches!(
                                part,
                                std::path::Component::RootDir | std::path::Component::Normal(_)
                            )
                        })),
                "Firecracker durable workspace must be an absolute non-root path containing the default workdir"
            );
        }
        _ => bail!("Firecracker supports at most one durable file system"),
    }
    if request.spec.default_workdir.split_whitespace().count() != 1
        || !request.spec.default_workdir.starts_with('/')
    {
        bail!("Firecracker workdir must be an absolute path without whitespace");
    }
    Ok(request)
}

fn parse_provider_state(value: &Value) -> Result<FirecrackerProviderState> {
    serde_json::from_value(value.clone()).context("invalid Firecracker provider state")
}

#[cfg(target_os = "linux")]
fn validate_host() -> Result<()> {
    if fs::metadata("/proc/self")?.uid() != 0 {
        bail!("Firecracker sandbox execution must run as root so jailer can set up isolation");
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("Firecracker requires read/write access to /dev/kvm")?;
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        bail!("Firecracker sandbox execution requires cgroup v2");
    }
    let controllers = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers")?;
    for required in ["cpu", "memory"] {
        if !controllers
            .split_whitespace()
            .any(|value| value == required)
        {
            bail!("Firecracker sandbox execution requires the cgroup v2 {required} controller");
        }
    }
    for program in ["cp", "ip", "iptables", "mkfs.ext4", "nft", "sysctl"] {
        trusted_host_command(program)
            .with_context(|| format!("required trusted host command {program}"))?;
    }
    Ok(())
}

fn validate_host_blocking(config: &FirecrackerConfig) -> Result<String> {
    validate_host()?;
    validate_trusted_file("Firecracker binary", &config.firecracker_bin)?;
    validate_trusted_file("Firecracker jailer", &config.jailer_bin)?;
    validate_trusted_file("Firecracker guest kernel", &config.kernel)?;
    validate_trusted_file("Firecracker guest initramfs", &config.initramfs)?;
    ensure!(
        config.template_resource_slots <= 16,
        "at most 16 template resource slots are supported"
    );
    if config.image_size_gib == 0 {
        bail!("Firecracker OCI image size must be positive");
    }
    gib_bytes(config.image_size_gib, "image")?;
    if config.workspace_size_gib == 0 {
        bail!("Firecracker workspace size must be positive");
    }
    gib_bytes(config.workspace_size_gib, "workspace")?;
    if config.network_bytes_per_second == 0 {
        bail!("Firecracker network rate limit must be positive");
    }
    if config.jailer_uid_base < 65_536 {
        bail!("Firecracker jailer UID base must be at least 65536");
    }
    config
        .jailer_uid_base
        .checked_add(MAX_RESOURCE_SLOTS)
        .context("Firecracker jailer UID range overflows u32")?;
    let firecracker_version = binary_version(&config.firecracker_bin)?;
    let jailer_version = binary_version(&config.jailer_bin)?;
    if firecracker_version != jailer_version {
        bail!(
            "Firecracker and jailer versions must match: {firecracker_version} != {jailer_version}"
        );
    }
    if config.live_resource_growth {
        ensure!(
            semver::Version::parse(firecracker_version.trim_start_matches('v'))?
                >= semver::Version::new(1, 17, 0),
            "live memory growth requires Firecracker and jailer 1.17 or newer"
        );
    }
    Ok(firecracker_version)
}

fn firecracker_host_fingerprint(
    config: &FirecrackerConfig,
    firecracker_version: String,
) -> Result<FirecrackerHostFingerprint> {
    let growth_capacity = config
        .live_resource_growth
        .then(|| balloon::host_growth_capacity(config))
        .transpose()?;
    Ok(FirecrackerHostFingerprint {
        growth_capacity,
        architecture: std::env::consts::ARCH.to_string(),
        protocol_version: PROTOCOL_VERSION,
        firecracker_version,
        firecracker_sha256: super::firecracker_image::sha256_hex_of_file(&config.firecracker_bin)?,
        jailer_sha256: super::firecracker_image::sha256_hex_of_file(&config.jailer_bin)?,
        kernel_sha256: super::firecracker_image::sha256_hex_of_file(&config.kernel)?,
        initramfs_sha256: super::firecracker_image::sha256_hex_of_file(&config.initramfs)?,
        network_device_policy: config.network_device_policy.clone(),
        template_resource_slots: config.template_resource_slots,
        allow_guest_root: config.allow_guest_root,
    })
}

fn max_resources(left: SandboxResourceShape, right: SandboxResourceShape) -> SandboxResourceShape {
    let mut resources = if left.cpu_millis() >= right.cpu_millis() {
        left
    } else {
        right
    };
    resources.memory_mib = left.memory_mib.max(right.memory_mib);
    resources
}

fn validate_resource_shape(resources: SandboxResourceShape) -> Result<()> {
    if let Some(cpu_millis) = resources.cpu_millis {
        let millis = cpu_millis.get();
        ensure!(
            millis >= balloon::MIN_CPU_MILLIS
                && !millis.is_multiple_of(1000)
                && millis.div_ceil(1000) == u32::from(resources.vcpu_count.get()),
            "Firecracker cpu_millis must be a fractional quota of at least {} millicores that rounds up to the guest vCPU count",
            balloon::MIN_CPU_MILLIS,
        );
    }
    if resources.vcpu_count.get() > 32 {
        bail!("Firecracker vCPU count must be between 1 and 32");
    }
    if resources.memory_mib.get() < 128 {
        bail!("Firecracker memory must be at least 128 MiB");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn trusted_uid() -> u32 {
    0
}

/// Whether nobody but root can change it.
#[cfg(target_os = "linux")]
fn is_trusted(metadata: &fs::Metadata) -> bool {
    metadata.uid() == 0 && metadata.mode() & 0o022 == 0
}

fn validate_file(label: &str, path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!(
            "{label} does not exist or is not a file: {}",
            path.display()
        );
    }
    Ok(())
}

pub(super) fn validate_trusted_file(label: &str, path: &Path) -> Result<()> {
    validate_file(label, path)?;
    let path = fs::canonicalize(path)?;
    // Jailer treats its executable and path arguments as trusted input. A writable
    // parent would let a local unprivileged user replace what root executes.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md#observations
    for component in path.ancestors() {
        let metadata = fs::metadata(component)?;
        if !is_trusted(&metadata) {
            bail!(
                "{label} and every parent must be root-owned and not group/world-writable: {}",
                component.display()
            );
        }
    }
    Ok(())
}

fn cache_immutable_artifact(state_root: &Path, label: &str, source: &Path) -> Result<PathBuf> {
    let digest = super::firecracker_image::sha256_hex_of_file(source)?;
    let artifacts = state_root.join("artifacts");
    let cached = artifacts.join(format!("{label}-{digest}"));
    if !cached.try_exists()? {
        let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = artifacts.join(format!(".{label}.{}.{}", std::process::id(), sequence));
        fs::copy(source, &temporary).with_context(|| {
            format!("staging immutable Firecracker {label} {}", source.display())
        })?;
        fs::set_permissions(&temporary, Permissions::from_mode(0o444))?;
        File::open(&temporary)?.sync_all()?;
        match fs::hard_link(&temporary, &cached) {
            Ok(()) => {}
            Err(error) if cached.try_exists()? => {
                tracing::debug!(%error, path = %cached.display(), "another process cached the Firecracker artifact first");
            }
            Err(error) => {
                fs::remove_file(&temporary)?;
                return Err(error).with_context(|| {
                    format!(
                        "publishing immutable Firecracker {label} {}",
                        cached.display()
                    )
                });
            }
        }
        fs::remove_file(&temporary)?;
    }
    let metadata = fs::metadata(&cached)?;
    if metadata.uid() != trusted_uid()
        || metadata.mode() & 0o222 != 0
        || metadata.mode() & 0o004 == 0
    {
        bail!(
            "cached Firecracker {label} must be root-owned, immutable, and readable in its jail: {}",
            cached.display()
        );
    }
    Ok(cached)
}

fn validate_private_root(path: &Path) -> Result<()> {
    let metadata = fs::metadata(path)?;
    if metadata.uid() != trusted_uid() || metadata.mode() & 0o077 != 0 {
        bail!(
            "Firecracker state root must be root-owned with mode 0700: {}",
            path.display()
        );
    }
    for parent in path.ancestors().skip(1) {
        let metadata = fs::metadata(parent)?;
        if !is_trusted(&metadata) {
            bail!(
                "Firecracker state root parents must be root-owned and not group/world-writable: {}",
                parent.display()
            );
        }
    }
    Ok(())
}

fn validate_jailed_socket_paths(config: &FirecrackerConfig) -> Result<()> {
    let root = jail_root(config, MAX_MACHINE_ID);
    for jailed in [
        JAILED_API_SOCKET.to_string(),
        // Firecracker binds the vsock UDS itself and the host binds the
        // guest-ready listener at the port-suffixed variant; the suffixed form
        // is the longer of the two.
        format!("{JAILED_VSOCK}_{GUEST_READY_HOST_PORT}"),
    ] {
        let path = jailed_path_on_host(&root, &jailed);
        if path.as_os_str().as_bytes().len() >= UNIX_SOCKET_PATH_CAPACITY {
            bail!(
                "Firecracker state root is too long for the jailed Unix socket {jailed}: {}",
                config.state_root.display()
            );
        }
    }
    Ok(())
}

fn jailed_path_on_host(jail_root: &Path, jailed: &str) -> PathBuf {
    jail_root.join(jailed)
}

fn find_executable(program: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    std::env::split_paths(&path)
        // Homebrew does not link it, since macOS has tools of the same names.
        .chain(cfg!(target_os = "macos").then(|| "/opt/homebrew/opt/e2fsprogs/sbin".into()))
        .map(|directory| directory.join(program))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        })
        .ok_or_else(|| anyhow!("{program} is not executable on PATH"))
}

pub(crate) fn trusted_host_command(program: &str) -> Result<PathBuf> {
    let executable = find_executable(program)?;
    let file_name = executable
        .file_name()
        .context("trusted host command has no file name")?;
    let parent = fs::canonicalize(
        executable
            .parent()
            .context("trusted host command has no parent")?,
    )?;
    let executable = parent.join(file_name);
    validate_trusted_file(&format!("host command {program}"), &executable)?;
    // Not redundant with validate_trusted_file: that canonicalizes, so for a
    // symlinked command (eg. iptables -> xtables-nft-multi) it walks the
    // TARGET's parents. This walk covers the INVOCATION path's parents — the
    // directory holding the symlink must be equally untamperable, or a local
    // user could repoint the name root executes.
    for component in executable.ancestors().skip(1) {
        let metadata = fs::metadata(component)?;
        if !is_trusted(&metadata) {
            bail!(
                "host command {program} parent must be root-owned and not group/world-writable: {}",
                component.display()
            );
        }
    }
    // Preserve the invoked name for trusted multicall binaries such as
    // iptables -> xtables-nft-multi. Canonicalizing the final symlink changes
    // argv[0], so xtables cannot select its iptables frontend.
    Ok(executable)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SparseCopyMode {
    Full,
    ReflinkRequired,
}

#[cfg(any(test, target_os = "linux"))]
impl SparseCopyMode {
    fn cp_args(self) -> [&'static str; 2] {
        match self {
            Self::Full => ["--sparse=always", "--reflink=never"],
            Self::ReflinkRequired => ["--sparse=auto", "--reflink=always"],
        }
    }
}

#[cfg(target_os = "linux")]
fn copy_sparse_with_mode(source: &Path, destination: &Path, mode: SparseCopyMode) -> Result<()> {
    let copy_mode = mode.cp_args();
    let executable = trusted_host_command("cp")?;
    let output = Command::new(executable)
        .args(copy_mode)
        .arg("--")
        .arg(source)
        .arg(destination)
        .output()
        .with_context(|| format!("copying {} to {}", source.display(), destination.display()))?;
    if !output.status.success() {
        bail!(
            "copying {} to {} with {} {} failed with {}: {}",
            source.display(),
            destination.display(),
            copy_mode[0],
            copy_mode[1],
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub(super) fn copy_sparse_full(source: &Path, destination: &Path) -> Result<()> {
    copy_sparse_with_mode(source, destination, SparseCopyMode::Full)
}

#[tracing::instrument(name = "firecracker.copy_snapshot_file", skip_all)]
fn copy_sparse_reflink(source: &Path, destination: &Path) -> Result<()> {
    copy_sparse_with_mode(source, destination, SparseCopyMode::ReflinkRequired)
}

fn binary_version(path: &Path) -> Result<String> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .with_context(|| format!("running {} --version", path.display()))?;
    if !output.status.success() {
        bail!(
            "{} --version failed: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let version_output = String::from_utf8_lossy(&output.stdout);
    version_output
        .split_whitespace()
        .rev()
        .find(|part| part.starts_with('v') && part[1..].contains('.'))
        .map(str::to_string)
        .ok_or_else(|| anyhow!("could not parse version from {}", path.display()))
}

fn workspace_id(sandbox_id: &str, name: &str) -> String {
    stable_id(&format!("{sandbox_id}\n{name}"))
}

fn workspace_disk(config: &FirecrackerConfig, id: &str) -> PathBuf {
    config
        .state_root
        .join("workspaces")
        .join(format!("{id}.ext4"))
}

// A recovery marker is keyed by the sandbox family, so changing the spec or
// dropping provider state cannot turn an expired workspace into a fresh one.
fn workspace_restore_marker(state_root: &Path, family: &str) -> PathBuf {
    state_root
        .join("manifests")
        .join(format!("{family}.restore-required"))
}

struct WorkspaceRestoreRequirement {
    marker: PathBuf,
    workspace: String,
}

impl WorkspaceRestoreRequirement {
    async fn save_async(self) -> Result<()> {
        tokio::task::spawn_blocking(move || self.save()).await?
    }

    fn save(self) -> Result<()> {
        (|| -> Result<()> {
            let directory = self
                .marker
                .parent()
                .context("missing workspace recovery directory")?;
            let mut temporary = tempfile::Builder::new()
                .suffix(".tmp")
                .tempfile_in(directory)?;
            temporary.write_all(self.workspace.as_bytes())?;
            temporary.as_file().sync_all()?;
            temporary.persist(&self.marker)?;
            File::open(directory)?.sync_all()?;
            Ok(())
        })()
        .context("saving external workspace recovery requirement")
    }
}

fn clear_workspace_restore_requirement(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {
            let directory = path
                .parent()
                .context("missing workspace recovery directory")?;
            if let Err(error) = File::open(directory).and_then(|directory| directory.sync_all()) {
                tracing::warn!(%error, path = %path.display(), "could not sync workspace recovery marker removal");
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("clearing Firecracker workspace recovery requirement"),
    }
}

fn machine_id(sandbox_id: &str, spec_hash: &str) -> String {
    format!("fc-{}-{}", stable_id(sandbox_id), &spec_hash[..8])
}

fn one_shot_machine_id(sandbox_id: &str, spec_hash: &str, sequence: u64) -> String {
    format!(
        "fc-{}-{}",
        stable_id(&format!("{sandbox_id}\n{}\n{sequence}", std::process::id())),
        &spec_hash[..8]
    )
}

fn sandbox_lifecycle_key(sandbox_id: &str) -> String {
    format!("fc-{}", stable_id(sandbox_id))
}

fn machine_lifecycle_key(machine_id: &str) -> String {
    machine_id
        .strip_prefix("fc-")
        .and_then(|suffix| suffix.split_once('-'))
        .map_or_else(
            || machine_id.to_string(),
            |(family, _)| format!("fc-{family}"),
        )
}

fn valid_machine_id(machine_id: &str) -> bool {
    machine_id.starts_with("fc-")
        && machine_id.len() <= 64
        && machine_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

// 16 hex characters (64 bits) of SHA-256. Sufficient because the backend caps
// concurrent machines at MAX_RESOURCE_SLOTS (32,768) and sandbox ids are
// generated UUIDv7s, so the random collision probability among live ids is
// about n²/2⁶⁵ ≈ 3×10⁻¹¹ — and short enough that every jailed socket path
// stays inside sun_path with the default state root. See the MAX_MACHINE_ID
// comment before growing this.
fn stable_id(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))[..16].to_string()
}

fn hash_snapshot_string(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_runtime_fingerprint(hasher: &mut Sha256, runtime: &FirecrackerRuntimeFingerprint) {
    hash_snapshot_string(hasher, &runtime.architecture);
    hasher.update(runtime.protocol_version.to_le_bytes());
    hash_snapshot_string(hasher, &runtime.firecracker_version);
    hash_snapshot_string(hasher, &runtime.firecracker_sha256);
    hash_snapshot_string(hasher, &runtime.jailer_sha256);
    hash_snapshot_string(hasher, &runtime.kernel_sha256);
    hash_snapshot_string(hasher, &runtime.initramfs_sha256);
    hasher.update(runtime.vcpu_count.to_le_bytes());
    hasher.update(runtime.memory_mib.to_le_bytes());
    if let Some(capacity) = runtime.growth_capacity {
        hash_snapshot_string(hasher, "growth_capacity");
        hasher.update(capacity.resources.vcpu_count.get().to_le_bytes());
        hasher.update(capacity.resources.memory_mib.get().to_le_bytes());
        hasher.update(capacity.memory_slot_size_mib.to_le_bytes());
        if let Some(cpu_millis) = capacity.resources.cpu_millis {
            hash_snapshot_string(hasher, "cpu_millis");
            hasher.update(cpu_millis.get().to_le_bytes());
        }
    }
    hasher.update([u8::from(runtime.allow_guest_root)]);
    hash_snapshot_string(
        hasher,
        match runtime.network_device_policy {
            FirecrackerNetworkDevicePolicy::EnabledSandboxes => "enabled_sandboxes",
            FirecrackerNetworkDevicePolicy::AllSandboxes => "all_sandboxes",
        },
    );
}

fn network_device_enabled(
    config: &FirecrackerConfig,
    sandbox_policy: &SandboxNetworkPolicy,
) -> bool {
    *sandbox_policy != SandboxNetworkPolicy::Disabled
        || config.network_device_policy == FirecrackerNetworkDevicePolicy::AllSandboxes
}

fn machine_from_record(config: &FirecrackerConfig, record: MachineRecord) -> Machine {
    let vsock_path = jailed_path_on_host(&jail_root(config, &record.machine_id), JAILED_VSOCK);
    Machine { record, vsock_path }
}

impl MachineRecord {
    fn has_external_disks(&self) -> bool {
        !self.external_disks.is_empty()
    }

    fn is_external_disk(&self, role: filesystem::DiskRole) -> bool {
        self.external_disks.contains(&role)
    }

    fn validate_replacement(&self) -> std::result::Result<(), crate::SandboxFailure> {
        if self.has_external_disks() {
            return Err(crate::SandboxFailure::InvalidRequest {
                message: "external disks require filesystem suspend and restore before changing the VM specification".into(),
            });
        }
        Ok(())
    }

    fn live_resource_grant(&self) -> Result<Option<SandboxResourceShape>> {
        if self.runtime.growth_capacity.is_none() {
            return Ok(None);
        }
        Ok(Some(balloon::resources(self)?))
    }

    fn network(&self) -> NetworkConfig {
        network_config(self.slot)
    }
}

fn manifest_path(state_root: &Path, machine_id: &str) -> PathBuf {
    state_root
        .join("manifests")
        .join(format!("{machine_id}.json"))
}

fn lease_path(state_root: &Path, machine_id: &str) -> PathBuf {
    state_root.join("leases").join(machine_id)
}

fn touch_machine_lease(state_root: &Path, machine_id: &str) -> Result<()> {
    if !valid_machine_id(machine_id) {
        bail!("invalid Firecracker machine id: {machine_id}");
    }
    let path = lease_path(state_root, machine_id);
    let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{sequence}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .with_context(|| format!("creating Firecracker lease {}", temporary.display()))?;
    fs::set_permissions(&temporary, Permissions::from_mode(0o600))?;
    file.write_all(machine_id.as_bytes())
        .with_context(|| format!("writing Firecracker lease {}", temporary.display()))?;
    file.sync_all()?;
    // A rename gives readers either the old or new mtime and also replaces a
    // stale lease without opening a path supplied outside the private state root.
    if let Err(error) = fs::rename(&temporary, &path) {
        if let Err(cleanup_error) = fs::remove_file(&temporary) {
            return Err(error).with_context(|| {
                format!(
                    "publishing Firecracker lease {}; also failed to remove temporary lease: {cleanup_error}",
                    path.display()
                )
            });
        }
        return Err(error)
            .with_context(|| format!("publishing Firecracker lease {}", path.display()));
    }
    Ok(())
}

fn expired_machine_ids(state_root: &Path, now: SystemTime) -> Result<Vec<String>> {
    let mut expired = Vec::new();
    for entry in fs::read_dir(state_root.join("manifests"))? {
        let entry = entry?;
        if !entry.file_type()?.is_file()
            || entry
                .path()
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("json")
        {
            continue;
        }
        let path = entry.path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed reading Firecracker manifest during lease scan");
                continue;
            }
        };
        let record = match serde_json::from_slice::<MachineRecord>(&bytes) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "failed decoding Firecracker manifest during lease scan");
                continue;
            }
        };
        if !valid_machine_id(&record.machine_id)
            || manifest_path(state_root, &record.machine_id) != path
        {
            tracing::warn!(path = %path.display(), "ignored mismatched Firecracker manifest during lease scan");
            continue;
        }
        let Some(idle_ttl_seconds) = record.idle_ttl_seconds else {
            continue;
        };
        let last_used = match fs::metadata(lease_path(state_root, &record.machine_id)) {
            Ok(metadata) => metadata.modified()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                entry.metadata()?.modified()?
            }
            Err(error) => return Err(error.into()),
        };
        if last_used
            .checked_add(Duration::from_secs(idle_ttl_seconds))
            .is_some_and(|deadline| deadline <= now)
        {
            expired.push(record.machine_id);
        }
    }
    Ok(expired)
}

fn expired_machine_record(
    state_root: &Path,
    machine_id: &str,
    now: SystemTime,
) -> Result<Option<MachineRecord>> {
    if !valid_machine_id(machine_id) {
        bail!("invalid Firecracker machine id: {machine_id}");
    }
    let manifest = manifest_path(state_root, machine_id);
    let bytes = match fs::read(&manifest) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading Firecracker manifest {}", manifest.display()));
        }
    };
    let record = serde_json::from_slice::<MachineRecord>(&bytes)
        .with_context(|| format!("decoding Firecracker manifest {}", manifest.display()))?;
    if record.machine_id != machine_id {
        bail!("mismatched Firecracker manifest {}", manifest.display());
    }
    let Some(idle_ttl_seconds) = record.idle_ttl_seconds else {
        return Ok(None);
    };
    let last_used = match fs::metadata(lease_path(state_root, machine_id)) {
        Ok(metadata) => metadata.modified()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::metadata(&manifest)?.modified()?
        }
        Err(error) => return Err(error.into()),
    };
    Ok(last_used
        .checked_add(Duration::from_secs(idle_ttl_seconds))
        .is_some_and(|deadline| deadline <= now)
        .then_some(record))
}

#[derive(Debug, PartialEq, Eq)]
struct MachineCapacityState {
    live_machine_ids: Vec<String>,
    dead_machine_ids: Vec<String>,
}

fn machine_capacity_state(
    state_root: &Path,
    mut process_is_running: impl FnMut(&str) -> bool,
) -> Result<MachineCapacityState> {
    let mut live_machine_ids = Vec::new();
    let mut dead_machine_ids = Vec::new();
    for entry in fs::read_dir(state_root.join("manifests"))? {
        let entry = entry?;
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !file_type.is_file()
            || path.extension().and_then(|extension| extension.to_str()) != Some("json")
        {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading Firecracker manifest {}", path.display()));
            }
        };
        let record = serde_json::from_slice::<MachineRecord>(&bytes)
            .with_context(|| format!("decoding Firecracker manifest {}", path.display()))?;
        if !valid_machine_id(&record.machine_id)
            || manifest_path(state_root, &record.machine_id) != path
        {
            bail!("mismatched Firecracker manifest {}", path.display());
        }
        if process_is_running(&record.machine_id) {
            live_machine_ids.push(record.machine_id);
        } else {
            dead_machine_ids.push(record.machine_id);
        }
    }
    Ok(MachineCapacityState {
        live_machine_ids,
        dead_machine_ids,
    })
}

fn ensure_machine_capacity(
    max_machines: NonZeroUsize,
    live_machines: usize,
    target_already_exists: bool,
) -> crate::SandboxResult<()> {
    if target_already_exists || live_machines < max_machines.get() {
        return Ok(());
    }
    Err(crate::SandboxFailure::VmCapacityExhausted {
        limit: max_machines.get(),
        occupied: live_machines,
    }
    .into())
}

fn admit_machine_capacity(
    max_machines: NonZeroUsize,
    live_machine_ids: &[String],
    starting_machine_ids: &mut HashSet<String>,
    machine_id: &str,
) -> crate::SandboxResult<()> {
    if starting_machine_ids.contains(machine_id) {
        return Err(
            anyhow::anyhow!("Firecracker machine {machine_id} is already being admitted").into(),
        );
    }
    let occupied_machine_ids = live_machine_ids
        .iter()
        .chain(starting_machine_ids.iter())
        .collect::<HashSet<_>>();
    ensure_machine_capacity(
        max_machines,
        occupied_machine_ids.len(),
        occupied_machine_ids
            .iter()
            .any(|candidate| candidate.as_str() == machine_id),
    )?;
    let inserted = starting_machine_ids.insert(machine_id.to_string());
    debug_assert!(inserted, "Firecracker admission must create a reservation");
    Ok(())
}

fn write_manifest(state_root: &Path, record: &MachineRecord) -> Result<()> {
    let path = manifest_path(state_root, &record.machine_id);
    let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("{}.{sequence}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .with_context(|| format!("creating Firecracker manifest {}", temporary.display()))?;
    fs::set_permissions(&temporary, Permissions::from_mode(0o600))?;
    file.write_all(&serde_json::to_vec(record)?)
        .with_context(|| format!("writing Firecracker manifest {}", temporary.display()))?;
    file.sync_all()?;
    if let Err(error) = fs::hard_link(&temporary, &path) {
        if let Err(cleanup_error) = fs::remove_file(&temporary) {
            return Err(error).with_context(|| {
                format!(
                    "publishing Firecracker manifest {}; also failed to remove temporary manifest: {cleanup_error}",
                    path.display()
                )
            });
        }
        return Err(error)
            .with_context(|| format!("publishing Firecracker manifest {}", path.display()));
    }
    if let Err(error) = fs::remove_file(&temporary) {
        tracing::warn!(%error, path = %temporary.display(), "failed to remove temporary Firecracker manifest");
    }
    Ok(())
}

fn replace_manifest(state_root: &Path, record: &MachineRecord) -> Result<()> {
    let path = manifest_path(state_root, &record.machine_id);
    ensure!(path.is_file(), "Firecracker allocation is missing");
    let directory = path.parent().context("missing manifest directory")?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut temporary, record)?;
    temporary.as_file().sync_all()?;
    temporary.persist(&path)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn allocate_resource_slot(state_root: &Path, machine_id: &str) -> Result<(u32, File)> {
    let digest = Sha256::digest(machine_id.as_bytes());
    let first =
        u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) % MAX_RESOURCE_SLOTS;
    allocate_resource_slot_from(state_root, machine_id, first)
}

fn allocate_resource_slot_from(
    state_root: &Path,
    machine_id: &str,
    first: u32,
) -> Result<(u32, File)> {
    for offset in 0..MAX_RESOURCE_SLOTS {
        let slot = (first + offset) % MAX_RESOURCE_SLOTS;
        let path = resource_slot_path(state_root, slot);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut claim) => {
                fs::set_permissions(&path, Permissions::from_mode(0o600))?;
                writeln!(claim, "{machine_id}")?;
                claim.sync_all()?;
                return Ok((slot, claim));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("claiming Firecracker resource slot {slot}"));
            }
        }
    }
    bail!("no Firecracker resource slots are available")
}

fn resource_slot_path(state_root: &Path, slot: u32) -> PathBuf {
    state_root.join("slots").join(format!("{slot:08x}"))
}

fn release_resource_slot(state_root: &Path, slot: u32, machine_id: &str) -> Result<()> {
    let path = resource_slot_path(state_root, slot);
    if !path.try_exists()? {
        return Ok(());
    }
    let owner = fs::read_to_string(&path)?;
    if owner.trim() != machine_id {
        bail!(
            "refusing to release Firecracker resource slot {slot}: it belongs to {}",
            owner.trim()
        );
    }
    fs::remove_file(&path).with_context(|| format!("releasing Firecracker resource slot {slot}"))
}

fn network_config(slot: u32) -> NetworkConfig {
    let transit_block = slot * 2;
    let guest_block = transit_block + 1;
    let transit_base = ipv4_add(NETWORK_BASE, transit_block * 4);
    let guest_base = ipv4_add(NETWORK_BASE, guest_block * 4);
    let short = format!("{slot:08x}");
    let mac_high = ((slot >> 8) & 0xff) as u8;
    let mac_low = (slot & 0xff) as u8;
    NetworkConfig {
        namespace: format!("fc-{short}"),
        host_veth: format!("fch{short}"),
        namespace_veth: format!("fcn{short}"),
        nft_table: format!("exo_fc_{short}"),
        transit_host: ipv4_add(transit_base, 1),
        transit_namespace: ipv4_add(transit_base, 2),
        guest_gateway: ipv4_add(guest_base, 1),
        guest_ip: ipv4_add(guest_base, 2),
        guest_cidr: format!("{guest_base}/30"),
        guest_mac: format!("06:00:fc:00:{mac_high:02x}:{mac_low:02x}"),
    }
}

fn ipv4_add(address: Ipv4Addr, offset: u32) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(address) + offset)
}

#[cfg(target_os = "linux")]
#[tracing::instrument(name = "firecracker.network_setup", skip_all)]
fn prepare_network(
    config: &FirecrackerConfig,
    network: &NetworkConfig,
    policy: &crate::EgressPolicy,
    egress_proxy: Option<crate::SandboxEgressProxy>,
    jailer_uid: u32,
) -> Result<()> {
    // Firecracker intentionally delegates TAP routing and firewalling to the host.
    // nftables is the upstream-recommended production firewall, and a namespace per
    // VM keeps identical guest interface names and routes from colliding.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/network-setup.md
    if fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
        bail!("Firecracker networking requires net.ipv4.ip_forward=1 on the host");
    }
    let sysctl = trusted_host_command("sysctl")?;
    let sysctl = sysctl
        .to_str()
        .context("trusted sysctl path is not valid UTF-8")?;
    cleanup_network_blocking(&config.state_root, network);
    run_checked("ip", &["netns", "add", &network.namespace])?;
    run_checked(
        "ip",
        &[
            "link",
            "add",
            &network.host_veth,
            "type",
            "veth",
            "peer",
            "name",
            &network.namespace_veth,
            "netns",
            &network.namespace,
        ],
    )?;
    run_checked(
        "ip",
        &[
            "addr",
            "add",
            &format!("{}/30", network.transit_host),
            "dev",
            &network.host_veth,
        ],
    )?;
    run_checked("ip", &["link", "set", &network.host_veth, "up"])?;
    run_checked(
        "ip",
        &[
            "-n",
            &network.namespace,
            "addr",
            "add",
            &format!("{}/30", network.transit_namespace),
            "dev",
            &network.namespace_veth,
        ],
    )?;
    run_checked(
        "ip",
        &[
            "-n",
            &network.namespace,
            "link",
            "set",
            &network.namespace_veth,
            "up",
        ],
    )?;
    run_checked(
        "ip",
        &[
            "-n",
            &network.namespace,
            "tuntap",
            "add",
            "dev",
            "tap0",
            "mode",
            "tap",
            "user",
            &jailer_uid.to_string(),
        ],
    )?;
    run_checked(
        "ip",
        &[
            "-n",
            &network.namespace,
            "addr",
            "add",
            &format!("{}/30", network.guest_gateway),
            "dev",
            "tap0",
        ],
    )?;
    run_checked(
        "ip",
        &["-n", &network.namespace, "link", "set", "tap0", "up"],
    )?;
    run_checked(
        "ip",
        &[
            "netns",
            "exec",
            &network.namespace,
            sysctl,
            "-q",
            "-w",
            "net.ipv4.ip_forward=1",
        ],
    )?;
    run_checked(
        "ip",
        &[
            "-n",
            &network.namespace,
            "route",
            "add",
            "default",
            "via",
            &network.transit_host.to_string(),
        ],
    )?;
    run_checked(
        "ip",
        &[
            "route",
            "add",
            &network.guest_cidr,
            "via",
            &network.transit_namespace.to_string(),
            "dev",
            &network.host_veth,
        ],
    )?;

    install_network_firewall(config, network, policy, egress_proxy)?;
    // Docker and similar host services commonly leave the compatibility
    // FORWARD chain at DROP. An accept verdict in our nftables base chain does
    // not override a later base-chain drop, so admit only this VM's veth there.
    // The nftables rules above still enforce source validation, destination
    // filtering, return-traffic state, and cross-VM isolation.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/network-setup.md#host-network-setup
    run_checked(
        "iptables",
        &[
            "-w",
            "-I",
            "FORWARD",
            "1",
            "-i",
            &network.host_veth,
            "-j",
            "ACCEPT",
        ],
    )?;
    run_checked(
        "iptables",
        &[
            "-w",
            "-I",
            "FORWARD",
            "1",
            "-o",
            &network.host_veth,
            "-m",
            "conntrack",
            "--ctstate",
            "ESTABLISHED,RELATED",
            "-j",
            "ACCEPT",
        ],
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_network_firewall(
    config: &FirecrackerConfig,
    network: &NetworkConfig,
    policy: &crate::EgressPolicy,
    egress_proxy: Option<crate::SandboxEgressProxy>,
) -> Result<()> {
    let rules = network_firewall_rules(config, network, policy, egress_proxy)?;
    apply_firewall(&config.state_root, network, &rules)
}

#[cfg(target_os = "linux")]
async fn connect_guest_tcp(
    _state_root: &Path,
    network: &NetworkConfig,
    port: u16,
) -> Result<BoxSandboxTcpStream> {
    Ok(Box::pin(
        TcpStream::connect((network.guest_ip, port)).await?,
    ))
}

#[cfg(target_os = "linux")]
fn apply_firewall(_state_root: &Path, _network: &NetworkConfig, rules: &str) -> Result<()> {
    run_checked_input("nft", &["-f", "-"], rules.as_bytes())
}

fn network_firewall_rules(
    config: &FirecrackerConfig,
    network: &NetworkConfig,
    policy: &crate::EgressPolicy,
    egress_proxy: Option<crate::SandboxEgressProxy>,
) -> Result<String> {
    if let Some(proxy) = egress_proxy {
        return proxy_network_firewall_rules(network, policy, proxy);
    }
    let mut rules = String::new();
    let table = &network.nft_table;
    let interface = &network.host_veth;
    writeln!(rules, "add table inet {table}")?;
    writeln!(
        rules,
        "add chain inet {table} input {{ type filter hook input priority filter; policy accept; }}"
    )?;
    writeln!(
        rules,
        "add chain inet {table} forward {{ type filter hook forward priority filter; policy accept; }}"
    )?;
    writeln!(
        rules,
        "add chain inet {table} postrouting {{ type nat hook postrouting priority srcnat; policy accept; }}"
    )?;
    writeln!(
        rules,
        "add rule inet {table} input iifname {interface} ct state established,related counter accept"
    )?;
    writeln!(
        rules,
        "add rule inet {table} input iifname {interface} counter drop"
    )?;
    // Every forward rule below matches with `ip ...` selectors, which only
    // match IPv4. Without this drop, an IPv6 frame from the guest would fall
    // through them all to the final accept; nothing routes IPv6 today, but the
    // IPv4-only egress property should hold by rule, not by topology.
    writeln!(
        rules,
        "add rule inet {table} forward iifname {interface} meta nfproto ipv6 counter drop"
    )?;
    writeln!(
        rules,
        "add rule inet {table} forward iifname {interface} ip saddr != {} counter drop",
        network.guest_cidr
    )?;
    writeln!(
        rules,
        "add rule inet {table} forward iifname {interface} ip daddr {EXO_NETWORK_CIDR} counter reject"
    )?;
    for cidr in &config.allowed_egress_cidrs {
        writeln!(
            rules,
            "add rule inet {table} forward iifname {interface} ip daddr {cidr} counter accept"
        )?;
    }
    writeln!(
        rules,
        "add rule inet {table} forward iifname {interface} ip daddr {{ {} }} counter reject",
        BLOCKED_EGRESS_CIDRS.join(", ")
    )?;
    let final_egress_verdict = if policy.networking == SandboxNetworkPolicy::Unrestricted {
        "accept"
    } else {
        "reject"
    };
    writeln!(
        rules,
        "add rule inet {table} forward iifname {interface} counter {final_egress_verdict}"
    )?;
    writeln!(
        rules,
        "add rule inet {table} forward oifname {interface} ct state established,related counter accept"
    )?;
    writeln!(
        rules,
        "add rule inet {table} forward oifname {interface} counter drop"
    )?;
    writeln!(
        rules,
        "add rule inet {table} postrouting ip saddr {} counter masquerade",
        network.guest_cidr
    )?;
    Ok(rules)
}

pub(super) async fn native_egress_transport(
    state_root: &Path,
    egress: &crate::EgressPolicy,
    listen: Option<crate::EgressListenConfig>,
) -> Result<crate::egress::LocalEgressTransport> {
    let policy = &egress.networking;
    // The port to macOS connects to the proxy from the Mac itself.
    let listen = listen.or_else(|| {
        cfg!(target_os = "macos").then_some(crate::EgressListenConfig {
            bind_address: Ipv4Addr::LOCALHOST,
            advertised_address: Ipv4Addr::LOCALHOST,
            http_port: 0,
            https_port: 0,
            dns_port: 0,
        })
    });
    let transport = crate::egress::LocalEgressTransport::for_policy_with_dns(
        policy,
        listen,
        Some(Arc::new(FirecrackerDns {
            state_root: state_root.to_owned(),
            addresses: StdMutex::new(HashMap::new()),
            limited: std::sync::atomic::AtomicBool::new(matches!(
                policy,
                SandboxNetworkPolicy::Limited { .. }
            )),
        })),
    )
    .await?;
    transport
        .proxy_authorizes_https
        .store(egress.proxy_authorizes_https, Ordering::SeqCst);
    Ok(transport)
}

struct FirecrackerDns {
    state_root: PathBuf,
    limited: std::sync::atomic::AtomicBool,
    addresses: StdMutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>,
}

#[async_trait]
impl crate::egress::NetworkDns for FirecrackerDns {
    async fn update_policy(
        &self,
        source: Ipv4Addr,
        policy: &crate::EgressPolicy,
        endpoints: crate::SandboxEgressProxy,
    ) -> Result<()> {
        let offset = u32::from(source)
            .checked_sub(u32::from(NETWORK_BASE))
            .context("invalid Firecracker DNS source")?;
        ensure!(offset % 8 == 6, "invalid Firecracker DNS source");
        let network = network_config(offset / 8);
        let retained = {
            let allowed = match &policy.networking {
                SandboxNetworkPolicy::Limited { allowed_hosts } => {
                    crate::types::canonical_egress_hosts(allowed_hosts)?
                }
                _ => HashSet::new(),
            };
            let mut addresses = self
                .addresses
                .lock()
                .expect("Firecracker DNS addresses poisoned");
            addresses
                .retain(|host, (expires, _)| allowed.contains(host) && *expires > Instant::now());
            let mut retained = HashMap::new();
            for (expires, addresses) in addresses.values() {
                for address in addresses {
                    retained
                        .entry(*address)
                        .and_modify(|current: &mut Instant| *current = (*current).max(*expires))
                        .or_insert(*expires);
                }
            }
            retained
                .into_iter()
                .map(|(address, expires)| {
                    format!(
                        "{address} timeout {}ms",
                        expires
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .max(1)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut rules = format!(
            "delete table inet {}\n{}",
            network.nft_table,
            proxy_network_firewall_rules(&network, policy, endpoints)?
        );
        if !retained.is_empty() {
            writeln!(
                rules,
                "add element inet {} allowed_hosts {{ {retained} }}",
                network.nft_table
            )?;
        }
        let state_root = self.state_root.clone();
        tokio::task::spawn_blocking(move || apply_firewall(&state_root, &network, &rules))
            .await??;
        self.limited.store(
            matches!(policy.networking, SandboxNetworkPolicy::Limited { .. }),
            Ordering::SeqCst,
        );
        Ok(())
    }
    async fn resolve(&self, source: Ipv4Addr, host: &str) -> Result<Vec<Ipv4Addr>> {
        use crate::egress::UpstreamResolver;
        let resolved = crate::egress::PublicUpstreamResolver
            .resolve(host, 0)
            .await?;
        let mut addresses = resolved
            .addresses
            .into_iter()
            .filter_map(|address| match address.ip() {
                std::net::IpAddr::V4(ip) => Some(ip),
                _ => None,
            })
            .collect::<Vec<_>>();
        addresses.sort_unstable();
        addresses.dedup();
        ensure!(addresses.len() <= 32, "too many DNS addresses");
        if self.limited.load(Ordering::SeqCst) {
            // network_config allocates eight addresses per slot; the guest is
            // offset six. Only the bound VM can query this DNS listener.
            let offset = u32::from(source)
                .checked_sub(u32::from(NETWORK_BASE))
                .context("invalid Firecracker DNS source")?;
            ensure!(offset % 8 == 6, "invalid Firecracker DNS source");
            let network = network_config(offset / 8);
            let entries = addresses
                .iter()
                .map(|address| format!("{address} timeout 1h"))
                .collect::<Vec<_>>()
                .join(", ");
            let rules = format!(
                "add element inet {} allowed_hosts {{ {entries} }}",
                network.nft_table
            );
            let state_root = self.state_root.clone();
            tokio::task::spawn_blocking(move || apply_firewall(&state_root, &network, &rules))
                .await?
                .context("admitting DNS addresses")?;
            self.addresses
                .lock()
                .expect("Firecracker DNS addresses poisoned")
                .insert(
                    crate::types::canonical_egress_host(host)?,
                    (
                        Instant::now() + Duration::from_secs(3600),
                        addresses.clone(),
                    ),
                );
        }
        Ok(addresses)
    }
}

fn proxy_network_firewall_rules(
    network: &NetworkConfig,
    policy: &crate::EgressPolicy,
    proxy: crate::SandboxEgressProxy,
) -> Result<String> {
    let table = &network.nft_table;
    let interface = &network.host_veth;
    let source = network.guest_ip;
    let mut rules = String::new();
    writeln!(rules, "add table inet {table}")?;
    for (chain, kind, priority) in [
        ("prerouting", "nat", "dstnat"),
        ("input", "filter", "filter"),
        ("forward", "filter", "filter"),
        ("postrouting", "nat", "srcnat"),
    ] {
        writeln!(
            rules,
            "add chain inet {table} {chain} {{ type {kind} hook {chain} priority {priority}; policy accept; }}"
        )?;
    }
    // HTTP/HTTPS go through credential inspection; other permitted TCP uses
    // native forwarding. Restricted policies learn public destination IPs from
    // allowed DNS answers before replying to the guest. Expiring entries bound
    // how long a previous DNS answer can authorize new connections.
    // DNS is host-managed; other UDP traffic and IPv6 remain blocked.
    writeln!(
        rules,
        "add set inet {table} allowed_hosts {{ type ipv4_addr; flags timeout; timeout 1h; size 4096; }}"
    )?;
    for (protocol, port, destination) in [
        ("tcp", 80, proxy.http),
        ("tcp", 443, proxy.https),
        ("tcp", 53, proxy.dns),
        ("udp", 53, proxy.dns),
    ] {
        if port != 53 && !policy.allows_tcp_port(port) {
            continue;
        }
        writeln!(
            rules,
            "add rule inet {table} prerouting iifname {interface} ip saddr {source} {protocol} dport {port} counter dnat ip to {destination}"
        )?;
    }
    for chain in ["input", "forward"] {
        writeln!(
            rules,
            "add rule inet {table} {chain} iifname {interface} meta nfproto ipv6 counter drop"
        )?;
        writeln!(
            rules,
            "add rule inet {table} {chain} iifname {interface} ip saddr != {source} counter drop"
        )?;
        for (protocol, destination) in [
            ("tcp", proxy.http),
            ("tcp", proxy.https),
            ("tcp", proxy.dns),
            ("udp", proxy.dns),
        ] {
            writeln!(
                rules,
                "add rule inet {table} {chain} iifname {interface} ct status dnat ip daddr {} {protocol} dport {} counter accept",
                destination.ip(),
                destination.port()
            )?;
        }
        writeln!(
            rules,
            "add rule inet {table} {chain} iifname {interface} ct direction reply ct state established,related counter accept"
        )?;
        if chain == "forward" {
            writeln!(
                rules,
                "add rule inet {table} {chain} iifname {interface} ip daddr {{ {} }} counter reject",
                BLOCKED_EGRESS_CIDRS.join(", ")
            )?;
            let hosts = if policy.networking == SandboxNetworkPolicy::Unrestricted {
                ""
            } else {
                "ip daddr @allowed_hosts "
            };
            match &policy.allowed_tcp_ports {
                None => writeln!(
                    rules,
                    "add rule inet {table} {chain} iifname {interface} {hosts}meta l4proto tcp counter accept"
                )?,
                Some(ports) if !ports.is_empty() => {
                    let ports = ports
                        .iter()
                        .map(u16::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    writeln!(
                        rules,
                        "add rule inet {table} {chain} iifname {interface} {hosts}tcp dport {{ {ports} }} counter accept"
                    )?;
                }
                Some(_) => {}
            }
        }
        writeln!(
            rules,
            "add rule inet {table} {chain} iifname {interface} counter reject"
        )?;
    }
    if policy.networking_enabled() {
        let hosts = if policy.networking == SandboxNetworkPolicy::Unrestricted {
            ""
        } else {
            "ip saddr @allowed_hosts "
        };
        let ports = policy.allowed_tcp_ports.as_ref().map(|ports| {
            ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        });
        if ports.as_ref().is_none_or(|ports| !ports.is_empty()) {
            let ports = ports.map_or_else(
                || "meta l4proto tcp".to_owned(),
                |ports| format!("tcp sport {{ {ports} }}"),
            );
            writeln!(
                rules,
                "add rule inet {table} forward oifname {interface} {hosts}{ports} ct state established,related counter accept"
            )?;
        }
    }
    writeln!(
        rules,
        "add rule inet {table} forward oifname {interface} counter drop"
    )?;
    writeln!(
        rules,
        "add rule inet {table} postrouting ip saddr {source} counter masquerade"
    )?;
    Ok(rules)
}

#[cfg(target_os = "linux")]
fn cleanup_network_blocking(_state_root: &Path, network: &NetworkConfig) {
    remove_all_matching_rules(
        "iptables",
        &[
            "-w",
            "-D",
            "FORWARD",
            "-i",
            &network.host_veth,
            "-j",
            "ACCEPT",
        ],
    );
    remove_all_matching_rules(
        "iptables",
        &[
            "-w",
            "-D",
            "FORWARD",
            "-o",
            &network.host_veth,
            "-m",
            "conntrack",
            "--ctstate",
            "ESTABLISHED,RELATED",
            "-j",
            "ACCEPT",
        ],
    );
    run_ignoring_status("nft", &["destroy", "table", "inet", &network.nft_table]);
    run_ignoring_status("ip", &["route", "del", &network.guest_cidr]);
    run_ignoring_status("ip", &["link", "del", &network.host_veth]);
    run_ignoring_status("ip", &["netns", "del", &network.namespace]);
}

fn run_checked(program: &str, arguments: &[&str]) -> Result<()> {
    let executable = trusted_host_command(program)?;
    let output = Command::new(&executable)
        .args(arguments)
        .output()
        .with_context(|| format!("running {}", executable.display()))?;
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "{} failed with status {}: {}",
        program,
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(target_os = "linux")]
fn run_checked_input(program: &str, arguments: &[&str], input: &[u8]) -> Result<()> {
    let executable = trusted_host_command(program)?;
    let mut child = Command::new(&executable)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {}", executable.display()))?;
    child
        .stdin
        .as_mut()
        .context("opening command stdin")?
        .write_all(input)?;
    child.stdin = None;
    let output = child.wait_with_output()?;
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "{} failed with status {}: {}",
        program,
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(target_os = "linux")]
fn run_ignoring_status(program: &str, arguments: &[&str]) {
    let executable = match trusted_host_command(program) {
        Ok(executable) => executable,
        Err(error) => {
            tracing::debug!(program, %error, "Firecracker cleanup command is not trusted");
            return;
        }
    };
    if let Err(error) = Command::new(executable).args(arguments).output() {
        tracing::debug!(program, %error, "Firecracker cleanup command could not start");
    }
}

#[cfg(target_os = "linux")]
fn remove_all_matching_rules(program: &str, arguments: &[&str]) {
    let executable = match trusted_host_command(program) {
        Ok(executable) => executable,
        Err(error) => {
            tracing::debug!(program, %error, "Firecracker cleanup command is not trusted");
            return;
        }
    };
    for _ in 0..64 {
        match Command::new(&executable).args(arguments).output() {
            Ok(output) if output.status.success() => {}
            _ => return,
        }
    }
    tracing::warn!(
        program,
        "stopped after removing 64 duplicate Firecracker firewall rules"
    );
}

fn jail_dir(config: &FirecrackerConfig, machine_id: &str) -> PathBuf {
    let executable_name = config
        .firecracker_bin
        .file_name()
        .expect("validated Firecracker binary should have a file name");
    config
        .state_root
        .join("jailer")
        .join(executable_name)
        .join(machine_id)
}

fn jail_root(config: &FirecrackerConfig, machine_id: &str) -> PathBuf {
    jail_dir(config, machine_id).join("root")
}

fn firecracker_cgroup_dir(config: &FirecrackerConfig, machine_id: &str) -> PathBuf {
    let executable_name = config
        .firecracker_bin
        .file_name()
        .expect("validated Firecracker binary should have a file name");
    PathBuf::from("/sys/fs/cgroup")
        .join(executable_name)
        .join(machine_id)
}

fn remove_firecracker_cgroup(path: &Path, timeout: Duration) -> Result<()> {
    let started = Instant::now();
    loop {
        match fs::remove_dir(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.raw_os_error() == Some(libc::EBUSY) && started.elapsed() < timeout =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("removing Firecracker cgroup {}", path.display()));
            }
        }
    }
}

#[tracing::instrument(name = "firecracker.prepare_vm", skip_all)]
fn prepare_and_launch_blocking(
    config: &FirecrackerConfig,
    request: &FirecrackerRequest,
    record: &MachineRecord,
    preparation: DiskPreparation,
) -> Result<GuestReadiness> {
    if let Some(template) = record.snapshot_template.as_ref()
        && prepare_snapshot_overlay(config, record, &template.key)?
    {
        return launch_snapshot_clone(config, request, record, &template.key);
    }
    let root = jail_root(config, &record.machine_id);
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, Permissions::from_mode(0o700))?;
    for directory in [root.join("dev"), root.join("sys")] {
        remove_directory_if_present(&directory)?;
    }
    for file in [root.join("firecracker"), root.join("firecracker.pid")] {
        if file.try_exists()? {
            fs::remove_file(&file)
                .with_context(|| format!("removing stale jailer file {}", file.display()))?;
        }
    }
    let ready_listener = prepare_ready_listener(&root)?;
    let rootfs = root.join("rootfs.ext4");
    if !rootfs.try_exists()? {
        fs::hard_link(&request.spec.image, &rootfs).with_context(|| {
            format!(
                "linking immutable Firecracker base image {} into jail {}",
                request.spec.image,
                rootfs.display()
            )
        })?;
    }
    let rootfs_metadata = fs::metadata(&rootfs)
        .with_context(|| format!("reading Firecracker rootfs metadata {}", rootfs.display()))?;
    if rootfs_metadata.mode() & 0o222 != 0 || rootfs_metadata.mode() & 0o004 == 0 {
        bail!(
            "Firecracker cached base image must be immutable and readable in its jail: {}",
            rootfs.display()
        );
    }
    let overlay = root.join("overlay.ext4");
    let local_overlay = !record.is_external_disk(filesystem::DiskRole::Overlay);
    let created_overlay = local_overlay && !overlay.try_exists()?;
    if created_overlay {
        ensure!(
            matches!(preparation, DiskPreparation::Fresh),
            "missing staged overlay disk"
        );
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&overlay)?;
        file.set_len(gib_bytes(config.image_size_gib, "image")?)?;
        run_checked(
            "mkfs.ext4",
            &[
                "-q",
                "-F",
                "-E",
                "lazy_itable_init=1,lazy_journal_init=1",
                &overlay.to_string_lossy(),
            ],
        )?;
    }
    let kernel = root.join("vmlinux");
    replace_hard_link(&config.kernel, &kernel)?;
    let initramfs = root.join("initramfs.cpio");
    replace_hard_link(&config.initramfs, &initramfs)?;
    let host_uid = jailer_uid(config, record)?;
    prepare_api_run_dir(&root, host_uid)?;
    if local_overlay {
        chown(&overlay, Some(host_uid), Some(host_uid))?;
        fs::set_permissions(&overlay, Permissions::from_mode(0o600))?;
    }

    if let Some(workspace_id) = record.workspace_id.as_ref()
        && !record.is_external_disk(filesystem::DiskRole::Workspace)
    {
        let workspace = workspace_disk(config, workspace_id);
        let jailed_workspace = root.join("workspace.ext4");
        if matches!(preparation, DiskPreparation::Fresh) && !workspace.try_exists()? {
            let size = match request.spec.durable_file_systems[0].size_bytes {
                Some(size) => size.get(),
                None => gib_bytes(config.workspace_size_gib, "workspace")?,
            };
            let directory = workspace.parent().context("workspace disk has no parent")?;
            let staged = tempfile::NamedTempFile::new_in(directory)?;
            staged.as_file().set_len(size)?;
            run_checked("mkfs.ext4", &["-q", "-F", &staged.path().to_string_lossy()])?;
            staged.as_file().sync_all()?;
            staged.persist_noclobber(&workspace)?;
        }
        link_durable_disk(&workspace, &jailed_workspace, preparation)?;
        chown(&jailed_workspace, Some(host_uid), Some(host_uid))?;
    }

    prepare_resource_drives(config, request, record, &root, preparation)?;
    let vm_config = firecracker_vm_configuration(config, request, record)?;
    let vm_config_path = root.join("vm-config.json");
    fs::write(&vm_config_path, serde_json::to_vec(&vm_config)?)?;
    chown(&vm_config_path, Some(host_uid), Some(host_uid))?;
    fs::set_permissions(&vm_config_path, Permissions::from_mode(0o400))?;

    // Keep the API available so fork() can pause and snapshot the running VM.
    // The config file still starts the VM atomically without a sequence of API
    // setup requests.
    spawn_jailed_firecracker(config, record, &root, &["--config-file", "vm-config.json"])?;
    Ok(GuestReadiness::Signal(ready_listener))
}

fn validate_local_disks(
    config: &FirecrackerConfig,
    request: &SandboxRequest,
    record: &MachineRecord,
    root: &Path,
    preparation: DiskPreparation,
) -> Result<()> {
    use filesystem::DiskRole;

    for role in DiskRole::ordered(record.workspace_id.is_some(), record.resource_paths.len()) {
        if record.is_external_disk(role) {
            continue;
        }
        let jailed = root.join(role.file_name(false));
        let validate = || {
            let disk = fs::symlink_metadata(&jailed)?;
            ensure!(disk.is_file(), "jailed disk is not a regular file");
            if matches!(preparation, DiskPreparation::Staged) {
                // A restore has staged its own files. The durable links are
                // installed when that restore commits.
                return Ok(());
            }
            let source = match role {
                DiskRole::Overlay => return Ok(()),
                DiskRole::Workspace => workspace_disk(
                    config,
                    record
                        .workspace_id
                        .as_deref()
                        .context("missing workspace ID")?,
                ),
                DiskRole::Resource(index) => {
                    let mount = request
                        .spec
                        .mounts
                        .get(index)
                        .context("missing resource mount")?;
                    resource_disk(config, request.scope, &mount.host_path)?
                }
            };
            let host = fs::symlink_metadata(&source)
                .with_context(|| format!("checking durable disk {}", source.display()))?;
            ensure!(
                host.is_file() && (host.dev(), host.ino()) == (disk.dev(), disk.ino()),
                "durable disk {} does not match the jailed disk",
                source.display()
            );
            Ok(())
        };
        validate().with_context(|| {
            format!(
                "invalid local disk {}; restore the VM from a checkpoint",
                jailed.display()
            )
        })?;
    }
    Ok(())
}

fn link_durable_disk(source: &Path, target: &Path, preparation: DiskPreparation) -> Result<()> {
    match preparation {
        DiskPreparation::Fresh => replace_hard_link(source, target),
        DiskPreparation::Staged | DiskPreparation::Restart => {
            ensure!(
                target.is_file(),
                "missing staged disk: {}",
                target.display()
            );
            Ok(())
        }
    }
}

fn prepare_resource_drives(
    config: &FirecrackerConfig,
    request: &FirecrackerRequest,
    record: &MachineRecord,
    root: &Path,
    preparation: DiskPreparation,
) -> Result<()> {
    let host_uid = jailer_uid(config, record)?;
    for (index, mount) in request.spec.mounts.iter().enumerate() {
        let role = filesystem::DiskRole::Resource(index);
        if record.is_external_disk(role) {
            continue;
        }
        let source = resource_disk(config, request.scope, &mount.host_path)?;
        let target = root.join(role.file_name(false));
        let _lock = match preparation {
            DiskPreparation::Fresh => {
                let lock = capture_store::exclusive_lock(&source.with_extension("lock"))?;
                if target.try_exists()? {
                    fs::remove_file(&target)?;
                }
                ensure!(
                    fs::metadata(&source)?.nlink() == 1,
                    "resource disk is already attached to another sandbox"
                );
                Some(lock)
            }
            DiskPreparation::Staged | DiskPreparation::Restart => None,
        };
        link_durable_disk(&source, &target, preparation)?;
        chown(&target, Some(host_uid), Some(host_uid))?;
        fs::set_permissions(&target, Permissions::from_mode(0o600))?;
    }
    let slots = resource_slot_count(config, record, request.spec.mounts.len());
    for index in request.spec.mounts.len()..slots {
        let path = root.join(filesystem::DiskRole::Resource(index).file_name(false));
        if !path.try_exists()? {
            let file = File::create(&path)?;
            file.set_len(1024 * 1024)?;
            chown(&path, Some(host_uid), Some(host_uid))?;
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn resource_slot_count(config: &FirecrackerConfig, record: &MachineRecord, mounts: usize) -> usize {
    if record.has_external_disks() {
        mounts
    } else {
        mounts.max(usize::from(config.template_resource_slots))
    }
}

fn resource_disk(
    config: &FirecrackerConfig,
    scope: crate::ResourceScope,
    directory: &Path,
) -> Result<PathBuf> {
    let crate::ResourceScope::Thread {
        agent_id,
        thread_id,
    } = scope
    else {
        bail!("Firecracker resources require a thread-owned sandbox");
    };
    let resource_root = config
        .state_root
        .join("resources/threads")
        .join(agent_id.to_string())
        .join(thread_id.to_string())
        .canonicalize()?;
    let directory = directory.canonicalize()?;
    ensure!(
        directory.parent() == Some(resource_root.as_path()),
        "Firecracker resources must belong to this thread"
    );
    let disk = directory.join("volume.ext4");
    ensure!(
        fs::symlink_metadata(&disk)?.is_file(),
        "Firecracker resource disk must be a regular file"
    );
    Ok(disk)
}

#[cfg(target_os = "linux")]
#[tracing::instrument(name = "firecracker.launch_vmm", skip_all)]
fn spawn_jailed_firecracker(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    jail_root: &Path,
    firecracker_arguments: &[&str],
) -> Result<()> {
    let host_uid = jailer_uid(config, record)?;
    let resources = balloon::resources(record)?;
    let memory_max = config.memory_footprint_mib(resources.memory_mib.get()) * 1024 * 1024;
    let cpu_max = balloon::cpu_quota(resources.cpu_millis());
    // Always use the matching jailer: it creates the mount/PID namespaces and
    // cgroup, then drops to a unique unprivileged UID before execing Firecracker.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md#jailer-operation
    let mut command = Command::new(&config.jailer_bin);
    #[cfg(target_os = "linux")]
    if record.runtime.growth_capacity.is_some() {
        // Clear inherited daemon-thread pinning; cgroups constrain the VMM to its allocation.
        let mut cpus = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        for cpu in balloon::online_cpu_ids()? {
            ensure!(
                cpu < libc::CPU_SETSIZE as usize,
                "host CPU ID exceeds affinity mask"
            );
            unsafe { libc::CPU_SET(cpu, &mut cpus) };
        }
        // SAFETY: only an async-signal-safe syscall runs after fork; the mask is prepared above.
        unsafe {
            command.pre_exec(move || {
                if libc::sched_setaffinity(0, std::mem::size_of_val(&cpus), &cpus) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
        .arg("--id")
        .arg(&record.machine_id)
        .arg("--exec-file")
        .arg(&config.firecracker_bin)
        .arg("--uid")
        .arg(host_uid.to_string())
        .arg("--gid")
        .arg(host_uid.to_string())
        .arg("--chroot-base-dir")
        .arg(config.state_root.join("jailer"));
    if record.network_enabled {
        command
            .arg("--netns")
            .arg(PathBuf::from("/var/run/netns").join(&record.network().namespace));
    }
    command
        .arg("--new-pid-ns")
        .arg("--cgroup-version")
        .arg("2")
        .arg("--cgroup")
        .arg(format!("memory.max={memory_max}"))
        .arg("--cgroup")
        .arg("memory.high=max")
        .arg("--cgroup")
        .arg(format!("cpu.max={cpu_max}"));
    if record.runtime.growth_capacity.is_some() {
        command.arg("--cgroup").arg("memory.swap.max=0");
    }
    // The API socket path is injected here, next to the constant that
    // validate_jailed_socket_paths budgets, so no call site can drift from
    // the path the rest of the code waits on.
    let api_socket_arguments = ["--api-sock", JAILED_API_SOCKET];
    // Never route VMM output to a growable file: a compromised guest kernel
    // can reactivate the serial device despite 8250.nr_uarts=0. /dev/null also
    // avoids tying the VMM to a pipe reader in this controller process, which
    // is what lets the next controller adopt it after this process exits.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md#8250-serial-device
    command
        .arg("--resource-limit")
        .arg("no-file=4096")
        .arg("--")
        .args(api_socket_arguments)
        .args(firecracker_arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let log_path = jail_root.join("firecracker.stderr");
    File::create(&log_path)?;
    fs::set_permissions(&log_path, Permissions::from_mode(0o600))?;
    // Deliberately do not pass --no-seccomp or a custom filter. Release builds'
    // embedded default filters are Firecracker's recommended production setting.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/seccomp.md#default-filters-recommended
    let mut child = command
        .spawn()
        .context("launching Firecracker through jailer")?;
    let machine_id = record.machine_id.clone();
    std::thread::spawn(move || match child.wait() {
        Ok(status) if !status.success() => {
            tracing::warn!(machine_id, %status, "Firecracker process exited unsuccessfully");
        }
        Err(error) => {
            tracing::warn!(machine_id, %error, "failed waiting for Firecracker process");
        }
        _ => {}
    });
    Ok(())
}

fn firecracker_vm_configuration(
    config: &FirecrackerConfig,
    request: &FirecrackerRequest,
    record: &MachineRecord,
) -> Result<FirecrackerVmConfiguration> {
    use base64::Engine;
    let network = record.network();
    // Disable the guest serial driver; VMM output is additionally discarded in
    // spawn_jailed_firecracker because upstream documents that a guest can
    // reactivate the serial device.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/prod-host-setup.md#8250-serial-device
    let mut boot_args =
        String::from("reboot=k panic=1 pci=off rdinit=/init 8250.nr_uarts=0 quiet loglevel=1");
    if record.runtime.allow_guest_root {
        boot_args.push_str(" exo_allow_guest_root=1");
    }
    if record.runtime.growth_capacity.is_some() {
        boot_args.push_str(&format!(
            " maxcpus={} memory_hotplug.memmap_on_memory=1 memhp_default_state=online",
            record.runtime.vcpu_count
        ));
    }
    if record.network_enabled {
        boot_args.push_str(&format!(
            " exo_guest_ip={} exo_gateway={} exo_prefix=30 exo_dns={}",
            network.guest_ip, network.guest_gateway, config.dns_server
        ));
    }
    boot_args.push_str(" exo_workdir=");
    boot_args.push_str(&request.spec.default_workdir);
    if record.workspace_id.is_some() {
        boot_args.push_str(" exo_workspace=");
        boot_args.push_str(&request.spec.durable_file_systems[0].mount_path);
    }
    let mut drives = vec![FirecrackerDrive {
        drive_id: "rootfs".into(),
        path_on_host: "rootfs.ext4".into(),
        is_root_device: false,
        is_read_only: true,
        cache_type: "Unsafe",
        io_engine: "Sync",
    }];
    let mut resource_mounts = Vec::new();
    let resource_slots = resource_slot_count(config, record, request.spec.mounts.len());
    // Writeback turns guest virtio-blk FLUSH into fsync on the backing disk.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/api_requests/block-caching.md#writeback-mode
    for role in filesystem::DiskRole::ordered(record.workspace_id.is_some(), resource_slots) {
        let (drive_id, read_only) = match role {
            filesystem::DiskRole::Overlay => ("overlay".into(), false),
            filesystem::DiskRole::Workspace => ("workspace".into(), false),
            filesystem::DiskRole::Resource(index) => {
                let mut read_only = false;
                if let Some(mount) = request.spec.mounts.get(index) {
                    read_only = mount.access == crate::SandboxMountAccess::ReadOnly;
                    resource_mounts.push(exo_firecracker_protocol::GuestResourceMount {
                        device: format!("/dev/vd{}", char::from(b'a' + drives.len() as u8)),
                        path: mount.guest_path.clone(),
                        read_only,
                    });
                }
                (format!("resource_{index}"), read_only)
            }
        };
        drives.push(FirecrackerDrive {
            drive_id,
            path_on_host: role.file_name(record.is_external_disk(role)).to_string(),
            is_root_device: false,
            is_read_only: read_only,
            cache_type: "Writeback",
            io_engine: "Sync",
        });
    }
    if !resource_mounts.is_empty() {
        boot_args.push_str(" exo_resource_mounts=");
        boot_args.push_str(
            &base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&resource_mounts)?),
        );
    }
    ensure!(
        boot_args.len() < 4096,
        "Firecracker resource mount configuration exceeds the kernel command line limit"
    );
    // The control channel is vsock rather than TCP: networking-disabled sandboxes
    // still support exec, and the guest agent is never reachable through egress.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md#setting-up-the-virtio-vsock-device
    let network_interfaces = if record.network_enabled {
        let bucket = FirecrackerRateLimiter {
            bandwidth: FirecrackerTokenBucket {
                size: config.network_bytes_per_second,
                refill_time: 1000,
            },
        };
        vec![FirecrackerNetworkInterface {
            iface_id: "eth0",
            guest_mac: network.guest_mac,
            host_dev_name: "tap0",
            rx_rate_limiter: bucket.clone(),
            tx_rate_limiter: bucket,
        }]
    } else {
        Vec::new()
    };
    Ok(FirecrackerVmConfiguration {
        balloon: balloon::configuration(record)?,
        memory_hotplug: balloon::hotplug_configuration(&record.runtime),
        boot_source: FirecrackerBootSource {
            kernel_image_path: "vmlinux",
            initrd_path: "initramfs.cpio",
            boot_args,
        },
        drives,
        machine_config: FirecrackerMachineConfiguration {
            vcpu_count: balloon::ceiling(&record.runtime)
                .context("invalid Firecracker CPU capacity")?
                .vcpu_count
                .get(),
            mem_size_mib: record.runtime.boot_memory_mib(),
            smt: false,
            // Swap-free growth uses resident-page diff snapshots, allowing huge
            // KVM mappings that dirty logging would split into 4 KiB pages.
            track_dirty_pages: record.runtime.growth_capacity.is_none(),
            huge_pages: record.runtime.growth_capacity.map(|_| "Transparent"),
        },
        network_interfaces,
        vsock: FirecrackerVsock {
            guest_cid: record.slot + 3,
            uds_path: JAILED_VSOCK,
        },
        // virtio-rng is upstream's recommended extra entropy source for
        // snapshot clones, alongside the VMGenID reseed: guests whose kernel
        // has CONFIG_HW_RANDOM_VIRTIO feed it into their CSPRNG, and the fork
        // path restores this device from the source's snapshot. Rate-limited
        // so a guest cannot spin the host's CSPRNG at line speed.
        // https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/random-for-clones.md
        entropy: FirecrackerEntropy {
            rate_limiter: FirecrackerRateLimiter {
                bandwidth: FirecrackerTokenBucket {
                    size: 64 * 1024,
                    refill_time: 1000,
                },
            },
        },
    })
}

fn validate_snapshot_key(key: &str) -> Result<()> {
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid Firecracker snapshot template key");
    }
    Ok(())
}

fn snapshot_template_dir(config: &FirecrackerConfig, key: &str) -> Result<PathBuf> {
    validate_snapshot_key(key)?;
    Ok(config.state_root.join("snapshots").join(key))
}

fn open_snapshot_template_lease(config: &FirecrackerConfig, key: &str) -> Result<File> {
    let path = snapshot_template_dir(config, key)?.join(SNAPSHOT_LEASE_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => {
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
            file
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening Firecracker snapshot lease {}", path.display()))?,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("creating Firecracker snapshot lease {}", path.display())
            });
        }
    };
    if !file.metadata()?.is_file() {
        bail!(
            "Firecracker snapshot lease is not a file: {}",
            path.display()
        );
    }
    flock(&file, FlockOperation::LockShared)
        .with_context(|| format!("locking Firecracker snapshot lease {}", path.display()))?;
    if snapshot_is_deleted_or_expired(&snapshot_template_dir(config, key)?)? {
        bail!("Firecracker snapshot is deleted or expired");
    }
    Ok(file)
}

fn snapshot_is_deleted_or_expired(directory: &Path) -> Result<bool> {
    if directory.join(SNAPSHOT_DELETE_FILE).try_exists()? {
        return Ok(true);
    }
    let created = fs::metadata(directory.join(SNAPSHOT_LEASE_FILE))?.modified()?;
    Ok(created.elapsed().unwrap_or(Duration::ZERO) >= SNAPSHOT_MAX_AGE)
}

fn referenced_snapshot_template_keys(state_root: &Path) -> Result<HashSet<String>> {
    let mut referenced = HashSet::new();
    for entry in fs::read_dir(state_root.join("manifests"))? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file()
            || path.extension().and_then(|extension| extension.to_str()) != Some("json")
        {
            continue;
        }
        let record: MachineRecord = serde_json::from_slice(
            &fs::read(&path)
                .with_context(|| format!("reading Firecracker manifest {}", path.display()))?,
        )
        .with_context(|| format!("decoding Firecracker manifest {}", path.display()))?;
        if !valid_machine_id(&record.machine_id)
            || manifest_path(state_root, &record.machine_id) != path
        {
            bail!("mismatched Firecracker manifest {}", path.display());
        }
        if let Some(template) = record.snapshot_template {
            validate_snapshot_key(&template.key)?;
            referenced.insert(template.key);
        }
    }
    Ok(referenced)
}

fn is_fork_snapshot_template(directory: &Path) -> bool {
    fs::symlink_metadata(directory.join(SNAPSHOT_FORK_TEMPLATE_FILE))
        .is_ok_and(|metadata| metadata.is_file())
}

fn reap_orphaned_fork_snapshot_templates_blocking(
    config: &FirecrackerConfig,
) -> Result<Vec<String>> {
    let referenced = referenced_snapshot_template_keys(&config.state_root)?;
    let mut removed = Vec::new();
    for entry in fs::read_dir(config.state_root.join("snapshots"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_snapshot_key(&key).is_err()
            || referenced.contains(&key)
            || !(is_fork_snapshot_template(&entry.path())
                || snapshot_is_deleted_or_expired(&entry.path())?)
        {
            continue;
        }

        // Restores hold a shared lock, while reclamation proceeds only after a
        // non-blocking exclusive lock. A restore that races this reference scan
        // either acquires its shared lease before removal or observes that the
        // template disappeared and fails without starting a VM.
        let lease_path = entry.path().join(SNAPSHOT_LEASE_FILE);
        let lease = File::open(&lease_path).with_context(|| {
            format!(
                "opening Firecracker snapshot lease {}",
                lease_path.display()
            )
        })?;
        if !lease.metadata()?.is_file() {
            continue;
        }
        match flock(&lease, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "locking Firecracker snapshot lease {}",
                        lease_path.display()
                    )
                });
            }
        }
        if !referenced_snapshot_template_keys(&config.state_root)?.contains(&key) {
            remove_directory_if_present(&entry.path())?;
            removed.push(key);
        }
    }
    Ok(removed)
}

fn snapshot_cow_path(config: &FirecrackerConfig, machine_id: &str) -> PathBuf {
    config
        .state_root
        .join("cows")
        .join(format!("{machine_id}.img"))
}

fn replace_hard_link(source: &Path, destination: &Path) -> Result<()> {
    if destination.try_exists()? {
        fs::remove_file(destination)
            .with_context(|| format!("removing stale jail file {}", destination.display()))?;
    }
    fs::hard_link(source, destination).with_context(|| {
        format!(
            "linking Firecracker asset {} into {}",
            source.display(),
            destination.display()
        )
    })
}

#[tracing::instrument(name = "firecracker.prepare_snapshot_files", skip_all)]
fn prepare_snapshot_jail_files(
    config: &FirecrackerConfig,
    request: &FirecrackerRequest,
    record: &MachineRecord,
) -> Result<PathBuf> {
    let root = jail_root(config, &record.machine_id);
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, Permissions::from_mode(0o700))?;
    replace_hard_link(Path::new(&request.spec.image), &root.join("rootfs.ext4"))?;
    replace_hard_link(&config.kernel, &root.join("vmlinux"))?;
    replace_hard_link(&config.initramfs, &root.join("initramfs.cpio"))?;
    for path in [
        root.join("rootfs.ext4"),
        root.join("vmlinux"),
        root.join("initramfs.cpio"),
    ] {
        fs::set_permissions(path, Permissions::from_mode(0o444))?;
    }
    Ok(root)
}

fn prepare_api_run_dir(root: &Path, uid: u32) -> Result<()> {
    let run = root.join("run");
    fs::create_dir_all(&run)?;
    for socket in [JAILED_API_SOCKET, JAILED_VSOCK] {
        let path = jailed_path_on_host(root, socket);
        if path.try_exists()? {
            fs::remove_file(&path)
                .with_context(|| format!("removing stale Firecracker socket {}", path.display()))?;
        }
    }
    chown(&run, Some(uid), Some(uid))?;
    fs::set_permissions(run, Permissions::from_mode(0o700))
        .context("setting Firecracker API run directory permissions")
}

fn wait_for_firecracker_api(
    config: &FirecrackerConfig,
    root: &Path,
    machine_id: &str,
) -> Result<PathBuf> {
    let socket = jailed_path_on_host(root, JAILED_API_SOCKET);
    let pid_path = root.join("firecracker.pid");
    let started = Instant::now();
    let mut observed_process = false;
    let timeout = Duration::from_millis(config.timeouts.pid_file_startup_timeout_ms);
    while started.elapsed() < timeout {
        if socket.try_exists()? {
            match StdUnixStream::connect(&socket) {
                Ok(_) => return Ok(socket),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("checking Firecracker API readiness at {}", socket.display())
                    });
                }
            }
        }
        if process_running(&pid_path) {
            observed_process = true;
        } else if observed_process {
            bail!("Firecracker {machine_id} exited before its API became ready");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let stderr = tail_file(&root.join("firecracker.stderr"))?;
    bail!("Firecracker {machine_id} API did not become ready: {stderr}")
}

fn firecracker_api_patch<T: Serialize>(socket: &Path, path: &str, body: &T) -> Result<()> {
    firecracker_api_request(socket, "PATCH", path, body, FIRECRACKER_API_TIMEOUT)
}

#[tracing::instrument(name = "firecracker.api", skip_all, fields(method, path))]
fn firecracker_api_request<T: Serialize>(
    socket: &Path,
    method: &str,
    path: &str,
    body: &T,
    timeout: Duration,
) -> Result<()> {
    firecracker_api_response(socket, method, path, &serde_json::to_vec(body)?, timeout).map(|_| ())
}

struct FirecrackerApiStream {
    stream: StdUnixStream,
    deadline: Instant,
}

impl FirecrackerApiStream {
    fn connect(path: &Path, timeout: Duration) -> std::io::Result<Self> {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
        let deadline = Instant::now() + timeout;
        let address = SocketAddrUnix::new(path)?;
        loop {
            #[cfg(target_os = "linux")]
            let fd = rustix::net::socket_with(
                AddressFamily::UNIX,
                SocketType::STREAM,
                rustix::net::SocketFlags::CLOEXEC | rustix::net::SocketFlags::NONBLOCK,
                None,
            )?;
            #[cfg(not(target_os = "linux"))]
            let fd = {
                let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
                rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                fd
            };
            let stream = Self {
                stream: StdUnixStream::from(fd),
                deadline,
            };
            stream.stream.set_nonblocking(true)?;
            match rustix::net::connect(&stream.stream, &address) {
                Ok(()) => {}
                Err(rustix::io::Errno::AGAIN) => {
                    std::thread::sleep(stream.remaining()?.min(Duration::from_millis(1)));
                    continue;
                }
                Err(rustix::io::Errno::INPROGRESS | rustix::io::Errno::ALREADY) => {
                    stream.wait(rustix::event::PollFlags::OUT)?;
                    rustix::net::sockopt::socket_error(&stream.stream)??;
                }
                Err(error) => return Err(error.into()),
            }
            return Ok(stream);
        }
    }

    fn wait(&self, events: rustix::event::PollFlags) -> std::io::Result<()> {
        loop {
            let timeout = rustix::event::Timespec::try_from(self.remaining()?)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
            let mut sockets = [rustix::event::PollFd::new(&self.stream, events)];
            match rustix::event::poll(&mut sockets, Some(&timeout)) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Firecracker API wait timed out",
                    ));
                }
                Ok(_) => return Ok(()),
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn retry_io(
        &mut self,
        events: rustix::event::PollFlags,
        mut operation: impl FnMut(&mut StdUnixStream) -> std::io::Result<usize>,
    ) -> std::io::Result<usize> {
        loop {
            self.remaining()?;
            match operation(&mut self.stream) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    self.wait(events)?
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Firecracker API deadline expired",
                )
            })
    }
}

impl Read for FirecrackerApiStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.retry_io(rustix::event::PollFlags::IN, |stream| stream.read(buffer))
    }
}

impl Write for FirecrackerApiStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.retry_io(rustix::event::PollFlags::OUT, |stream| stream.write(buffer))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn firecracker_api_response(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut stream = FirecrackerApiStream::connect(socket, timeout)
        .with_context(|| format!("connecting to Firecracker API {}", socket.display()))?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()?;
    // Read::take bounds every byte read from the VMM, status line and headers
    // included; see FIRECRACKER_API_MAX_RESPONSE_BYTES.
    let mut reader = StdBufReader::new(stream.take(FIRECRACKER_API_MAX_RESPONSE_BYTES));
    let mut status_line = String::new();
    if reader.read_line(&mut status_line)? == 0 {
        bail!("Firecracker API returned an empty response");
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .context("Firecracker API response did not include a status")?
        .parse::<u16>()
        .context("Firecracker API returned an invalid status")?;
    let mut content_length = 0_usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            bail!("Firecracker API response ended before its headers");
        }
        if header == "\r\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value
                .trim()
                .parse()
                .context("Firecracker API returned an invalid Content-Length")?;
        }
    }
    // Cap before allocating: the length is a VMM-supplied number and must not
    // size an allocation on its own.
    if content_length > FIRECRACKER_API_MAX_RESPONSE_BYTES as usize {
        bail!("Firecracker API response is too large: {content_length} bytes");
    }
    let mut response_body = vec![0_u8; content_length];
    reader.read_exact(&mut response_body)?;
    if (200..300).contains(&status) {
        return Ok(response_body);
    }
    bail!(
        "Firecracker API {method} {path} failed with status {status}: {}",
        String::from_utf8_lossy(&response_body)
    )
}

fn validate_snapshot_template(
    config: &FirecrackerConfig,
    directory: &Path,
    memory_mib: u32,
) -> Result<bool> {
    let complete = directory.join("complete");
    if !complete.try_exists()? {
        return Ok(false);
    }
    let expected = [
        (directory.join("state"), None),
        (
            directory.join("memory"),
            Some(u64::from(memory_mib) * 1024 * 1024),
        ),
        (
            directory.join("overlay.ext4"),
            Some(gib_bytes(config.image_size_gib, "image")?),
        ),
    ];
    for (path, expected_length) in expected {
        let metadata = fs::metadata(&path)
            .with_context(|| format!("reading Firecracker snapshot asset {}", path.display()))?;
        if !metadata.is_file()
            || expected_length.is_some_and(|length| metadata.len() != length)
            || metadata.uid() != trusted_uid()
            || metadata.mode() & 0o222 != 0
            || metadata.mode() & 0o004 == 0
        {
            bail!(
                "Firecracker snapshot asset must be immutable and root-owned: {}",
                path.display()
            );
        }
    }
    Ok(true)
}

fn gib_bytes(size_gib: u64, label: &str) -> Result<u64> {
    size_gib
        .checked_mul(1024 * 1024 * 1024)
        .with_context(|| format!("Firecracker {label} size overflows bytes"))
}

fn snapshot_template_ready(config: &FirecrackerConfig, key: &str, memory_mib: u32) -> Result<bool> {
    let directory = snapshot_template_dir(config, key)?;
    if !directory.try_exists()? {
        return Ok(false);
    }
    validate_snapshot_template(config, &directory, memory_mib)
}

fn fork_snapshot_template_key(source: &MachineRecord, target_machine_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(SNAPSHOT_FORMAT_VERSION.to_le_bytes());
    hash_snapshot_string(&mut hasher, "point-in-time-fork");
    hash_snapshot_string(&mut hasher, &source.machine_id);
    hash_snapshot_string(&mut hasher, &source.spec_hash);
    hash_runtime_fingerprint(&mut hasher, &source.runtime);
    hash_snapshot_string(&mut hasher, target_machine_id);
    format!("{:x}", hasher.finalize())
}

fn explicit_snapshot_template_key(source: &MachineRecord, snapshot_id: Uuid) -> String {
    let mut hasher = Sha256::new();
    hasher.update(SNAPSHOT_FORMAT_VERSION.to_le_bytes());
    hash_snapshot_string(&mut hasher, "explicit-snapshot");
    hash_snapshot_string(&mut hasher, &source.machine_id);
    hash_snapshot_string(&mut hasher, &source.spec_hash);
    hash_runtime_fingerprint(&mut hasher, &source.runtime);
    hasher.update(snapshot_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn remove_directory_if_present(path: &Path) -> Result<()> {
    if path.try_exists()? {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

fn snapshot_budget_lock(config: &FirecrackerConfig) -> Result<SnapshotLease> {
    capture_store::exclusive_lock(&config.state_root.join("snapshot-budget.lock"))
}

fn retained_snapshot_bytes(config: &FirecrackerConfig) -> Result<u64> {
    let mut inodes = filesystem::shared_base_image_inodes(config)?;
    let mut retained = snapshot_directory_bytes(&config.state_root.join("snapshots"), &mut inodes)?;
    retained = retained
        .checked_add(snapshot_directory_bytes(
            &config.state_root.join("filesystem-snapshots"),
            &mut inodes,
        )?)
        .context("snapshot size overflow")?;
    let machines = match fs::read_dir(jail_dir(config, "")) {
        Ok(machines) => Some(machines),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("reading Firecracker snapshot memory bases"),
    };
    for machine in machines.into_iter().flatten() {
        let memory = match fs::metadata(machine?.path().join("snapshot-memory")) {
            Ok(memory) => memory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("reading Firecracker snapshot memory base"),
        };
        if inodes.insert((memory.dev(), memory.ino())) {
            retained = retained
                .checked_add(memory.blocks() * 512)
                .context("snapshot size overflow")?;
        }
    }
    Ok(retained)
}

fn enforce_snapshot_budget(config: &FirecrackerConfig) -> crate::SandboxResult<()> {
    let accounted_bytes = retained_snapshot_bytes(config)?;
    if accounted_bytes > config.snapshot_budget_bytes {
        return Err(SnapshotBudgetExhausted {
            limit_bytes: config.snapshot_budget_bytes,
            accounted_bytes,
        }
        .into());
    }
    Ok(())
}

fn pause_snapshot_source(
    config: &FirecrackerConfig,
    root: &Path,
    machine_id: &str,
) -> Result<Option<PathBuf>> {
    match observe_machine_process(&root.join("firecracker.pid"))? {
        Some(true) => {
            let api = root.join("run/firecracker.socket");
            firecracker_api_patch(&api, "/vm", &FirecrackerVmState { state: "Paused" })
                .context("pausing Firecracker snapshot source")?;
            Ok(Some(api))
        }
        Some(false) => {
            ensure_firecracker_cgroup_empty(&firecracker_cgroup_dir(config, machine_id))?;
            Ok(None)
        }
        None => Ok(None),
    }
}

fn resume_snapshot_source<T>(
    api: &Path,
    result: crate::SandboxResult<T>,
) -> crate::SandboxResult<T> {
    match (
        result,
        firecracker_api_patch(api, "/vm", &FirecrackerVmState { state: "Resumed" }),
    ) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => {
            Err(crate::SandboxError::from(error).context("resuming Firecracker snapshot source"))
        }
        (Err(error), Err(resume)) => {
            Err(error.context(format!("source resume also failed: {resume:#}")))
        }
    }
}

fn seal_snapshot_files(directory: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        let path = directory.join(name);
        chown(&path, Some(0), Some(0))?;
        fs::set_permissions(&path, Permissions::from_mode(0o444))?;
        File::open(path)?.sync_all()?;
    }
    let lease = directory.join(SNAPSHOT_LEASE_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lease)?;
    fs::set_permissions(lease, Permissions::from_mode(0o600))?;
    file.sync_all()?;
    Ok(())
}

#[tracing::instrument(name = "firecracker.capture_template", skip_all)]
fn capture_snapshot_template(
    config: &FirecrackerConfig,
    source: &MachineRecord,
    template_key: &str,
    lifecycle: SnapshotTemplateLifecycle,
) -> crate::SandboxResult<File> {
    let capture_pending = jail_dir(config, &source.machine_id).join("snapshot-pending");
    let memory_base = jail_dir(config, &source.machine_id).join("snapshot-memory");
    if capture_pending.try_exists()? {
        return Err(anyhow::anyhow!(
            "a previous Firecracker capture did not complete; restart the sandbox before snapshotting again"
        ).into());
    }
    // Firecracker's port to macOS finds memory that is swapped out.
    #[cfg(target_os = "linux")]
    if fs::read_to_string("/proc/swaps")?
        .lines()
        .skip(1)
        .any(|line| !line.trim().is_empty())
    {
        return Err(anyhow::anyhow!(
            "sparse Firecracker snapshots require host swap to be disabled"
        )
        .into());
    }
    let capture_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.state_root.join("snapshot-capture.lock"))?;
    flock(&capture_lock, FlockOperation::LockExclusive).map_err(anyhow::Error::from)?;
    reap_orphaned_fork_snapshot_templates_blocking(config)?;
    let root = jail_root(config, &source.machine_id);
    let disk_bytes = fs::metadata(root.join("overlay.ext4"))?.len();
    let memory_mib = source.runtime.mapped_memory_mib();
    // Untouched hotplug slots remain sparse. A partially plugged slot is fully
    // accessible to the guest, so include its unused tail in the dirty budget.
    let boot = source.runtime.boot_memory_mib();
    let slot = source
        .runtime
        .growth_capacity
        .map_or(128, |capacity| capacity.memory_slot_size_mib);
    let hotplugged = source.runtime.physical_memory_mib(balloon::grant(source)?) - boot;
    let dirty_memory_mib = boot + hotplugged.div_ceil(slot) * slot;
    let capture_bytes = u64::from(dirty_memory_mib)
        .checked_mul(1024 * 1024)
        .and_then(|bytes| bytes.checked_add(SNAPSHOT_STATE_RESERVE_BYTES))
        .and_then(|bytes| bytes.checked_mul(2))
        .and_then(|bytes| bytes.checked_add(disk_bytes))
        .context("computing Firecracker snapshot capture size")?;
    {
        let _budget = snapshot_budget_lock(config)?;
        enforce_snapshot_budget(config)?;
    }
    let filesystem = rustix::fs::statvfs(&config.state_root).map_err(anyhow::Error::from)?;
    let available = filesystem.f_bavail.saturating_mul(filesystem.f_frsize);
    let reserve =
        (filesystem.f_blocks.saturating_mul(filesystem.f_frsize) / 10).max(1024 * 1024 * 1024);
    let available_bytes = available.saturating_sub(reserve);
    if capture_bytes > available_bytes {
        return Err(crate::SandboxFailure::DiskSpaceExhausted {
            required_bytes: capture_bytes,
            available_bytes,
        }
        .into());
    }
    let destination = snapshot_template_dir(config, template_key)?;
    if destination.try_exists()? {
        remove_directory_if_present(&destination)?;
    }

    let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = config.state_root.join("snapshots").join(format!(
        ".{template_key}.capture.{}.{}",
        std::process::id(),
        sequence
    ));
    fs::create_dir(&temporary)?;
    fs::set_permissions(&temporary, Permissions::from_mode(0o700))?;

    let root = jail_root(config, &source.machine_id);
    let output_name = format!("snapshot-{}", &template_key[..12]);
    let output = root.join(&output_name);
    remove_directory_if_present(&output)?;
    fs::create_dir(&output)?;
    let uid = jailer_uid(config, source)?;
    chown(&output, Some(uid), Some(uid))?;
    fs::set_permissions(&output, Permissions::from_mode(0o700))?;

    let api = wait_for_firecracker_api(config, &root, &source.machine_id)?;
    let snapshot_path = format!("{output_name}/state");
    let memory_path = format!("{output_name}/memory");
    let capture = || {
        let base = if memory_base.try_exists()? {
            Some(memory_base.clone())
        } else {
            source
                .snapshot_template
                .as_ref()
                .map(|base| snapshot_template_dir(config, &base.key).map(|dir| dir.join("memory")))
                .transpose()?
        };
        if let Some(base) = base {
            let memory = temporary.join("memory-seed");
            copy_sparse_reflink(&base, &memory)?;
            chown(&memory, Some(uid), Some(uid))?;
            fs::set_permissions(&memory, Permissions::from_mode(0o600))?;
            let output_dir = rustix::fs::open(
                &output,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )
            .map_err(anyhow::Error::from)?;
            rustix::fs::linkat(
                rustix::fs::CWD,
                &memory,
                &output_dir,
                "memory",
                rustix::fs::AtFlags::empty(),
            )
            .map_err(anyhow::Error::from)?;
            fs::remove_file(&memory)?;
        }
        // A fresh VM's first sparse snapshot is complete on its own. Subsequent
        // captures apply dirty pages over a private reflink of the latest memory.
        // https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md#full-and-diff-snapshots
        // https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/snapshot-support.md#memory-backend
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&capture_pending)?
            .sync_all()?;
        tracing::info_span!("firecracker.snapshot_memory").in_scope(|| {
            firecracker_api_request(
                &api,
                "PUT",
                "/snapshot/create",
                &FirecrackerSnapshotCreate {
                    snapshot_type: "Diff",
                    snapshot_path: &snapshot_path,
                    mem_file_path: &memory_path,
                },
                FIRECRACKER_SNAPSHOT_CREATE_TIMEOUT,
            )
            .context("creating Firecracker snapshot")
        })?;
        let memory = fs::metadata(output.join("memory"))?;
        tracing::info!(
            memory_bytes = memory.len(),
            allocated_bytes = memory.blocks() * 512,
            "captured Firecracker snapshot memory"
        );
        // Only the disk copy must happen inside the pause window: the overlay
        // has to match the memory image byte-for-byte, and the source starts
        // writing to it again the moment it resumes.
        copy_sparse_reflink(&root.join("overlay.ext4"), &temporary.join("overlay.ext4"))?;
        Ok::<(), crate::SandboxError>(())
    };
    let result = pause_snapshot_source(config, &root, &source.machine_id)
        .map_err(crate::SandboxError::from)
        .and_then(|paused| {
            let result = capture();
            match paused {
                Some(api) => resume_snapshot_source(&api, result),
                None => result,
            }
        });
    let result = result.and_then(|()| {
        // Copy -- never hard-link -- the snapshot out of the source VM's jail.
        // The state and memory files were created by the jailed VMM under its
        // unprivileged uid, so a compromised VMM can hold an open fd to them; a
        // hard link would leave the published template writable through that fd
        // even after the chown/chmod below, and Firecracker treats snapshots as
        // trusted VMM input when a clone loads them. The copy runs after the
        // source resumed, so it costs no pause time, and reflink makes it
        // metadata-only on XFS/btrfs.
        for name in ["state", "memory"] {
            copy_sparse_reflink(&output.join(name), &temporary.join(name))?;
        }
        seal_snapshot_files(&temporary, &["state", "memory", "overlay.ext4"])?;
        if lifecycle == SnapshotTemplateLifecycle::Machine {
            let marker = temporary.join(SNAPSHOT_FORK_TEMPLATE_FILE);
            File::create(&marker)?.sync_all()?;
            fs::set_permissions(&marker, Permissions::from_mode(0o444))?;
        }
        let complete = temporary.join("complete");
        File::create(&complete)?.sync_all()?;
        fs::set_permissions(&complete, Permissions::from_mode(0o444))?;
        Ok(())
    });
    let output_cleanup = remove_directory_if_present(&output);
    let result = match (result, output_cleanup) {
        (Err(error), Err(cleanup_error)) => Err(error.context(format!(
            "creating Firecracker snapshot; jail cleanup also failed: {cleanup_error:#}"
        ))),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(crate::SandboxError::from(error)
            .context("cleaning up Firecracker snapshot jail output")),
        (Ok(()), Ok(())) => Ok(()),
    };
    let result = result.and_then(|()| {
        capture_store::publish(
            &temporary,
            &destination,
            &config.state_root.join("snapshot-budget.lock"),
            || enforce_snapshot_budget(config),
        )
    });
    if let Err(error) = result {
        if let Err(cleanup_error) = remove_directory_if_present(&temporary) {
            return Err(error.context(format!(
                "cleaning up failed Firecracker snapshot also failed: {cleanup_error:#}"
            )));
        }
        return Err(error);
    }
    validate_snapshot_template(config, &destination, memory_mib)?;
    replace_hard_link(&destination.join("memory"), &memory_base)?;
    fs::remove_file(&capture_pending)?;
    Ok(open_snapshot_template_lease(config, template_key)?)
}

#[tracing::instrument(name = "firecracker.prepare_snapshot_overlay", skip_all)]
fn prepare_snapshot_overlay(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    template_key: &str,
) -> Result<bool> {
    let cow = snapshot_cow_path(config, &record.machine_id);
    let created = !cow.try_exists()?;
    if created {
        let origin = snapshot_template_dir(config, template_key)?.join("overlay.ext4");
        copy_sparse_reflink(&origin, &cow)?;
        fs::set_permissions(&cow, Permissions::from_mode(0o600))?;
    }
    let root = jail_root(config, &record.machine_id);
    fs::create_dir_all(&root)?;
    fs::set_permissions(&root, Permissions::from_mode(0o700))?;
    let overlay = root.join("overlay.ext4");
    replace_hard_link(&cow, &overlay)?;
    let uid = jailer_uid(config, record)?;
    chown(&overlay, Some(uid), Some(uid))?;
    fs::set_permissions(&overlay, Permissions::from_mode(0o600))?;
    Ok(created)
}

fn launch_snapshot_clone(
    config: &FirecrackerConfig,
    request: &FirecrackerRequest,
    record: &MachineRecord,
    template_key: &str,
) -> Result<GuestReadiness> {
    let root = prepare_snapshot_jail_files(config, request, record)?;
    prepare_resource_drives(config, request, record, &root, DiskPreparation::Fresh)?;
    let host_uid = jailer_uid(config, record)?;
    prepare_api_run_dir(&root, host_uid)?;
    let snapshot = root.join("snapshot");
    fs::create_dir_all(&snapshot)?;
    let template = snapshot_template_dir(config, template_key)?;
    replace_hard_link(&template.join("state"), &snapshot.join("state"))?;
    replace_hard_link(&template.join("memory"), &snapshot.join("memory"))?;
    for path in [snapshot.join("state"), snapshot.join("memory")] {
        fs::set_permissions(path, Permissions::from_mode(0o444))?;
    }
    // Only root could remove the files again.
    #[cfg(target_os = "linux")]
    fs::set_permissions(&snapshot, Permissions::from_mode(0o555))?;
    spawn_jailed_firecracker(config, record, &root, &[])?;
    let api = wait_for_firecracker_api(config, &root, &record.machine_id)?;
    // Firecracker updates VMGenID before resuming vCPUs, so supported Linux
    // kernels reseed their CSPRNG before cloned workloads consume randomness.
    // No user process or secret is admitted before this restore completes.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/snapshotting/random-for-clones.md#linux-kernels-with-vmgenid-support
    firecracker_api_request(
        &api,
        "PUT",
        "/snapshot/load",
        &FirecrackerSnapshotLoad {
            snapshot_path: "snapshot/state",
            mem_backend: FirecrackerMemoryBackend {
                backend_path: "snapshot/memory",
                backend_type: "File",
            },
            track_dirty_pages: record.runtime.growth_capacity.is_none(),
            resume_vm: false,
        },
        FIRECRACKER_API_TIMEOUT,
    )?;
    // prepare_and_launch runs this sequence in spawn_blocking. Keep the VM paused
    // until every resource drive points at this sandbox's disk, then resume it.
    for index in 0..request.spec.mounts.len() {
        firecracker_api_request(
            &api,
            "PATCH",
            &format!("/drives/resource_{index}"),
            &FirecrackerDriveUpdate {
                drive_id: format!("resource_{index}"),
                path_on_host: format!("resource-{index}.ext4"),
            },
            FIRECRACKER_API_TIMEOUT,
        )?;
    }
    firecracker_api_request(
        &api,
        "PATCH",
        "/vm",
        &FirecrackerVmState { state: "Resumed" },
        FIRECRACKER_API_TIMEOUT,
    )?;
    Ok(GuestReadiness::Probe)
}

fn prepare_ready_listener(root: &Path) -> Result<StdUnixListener> {
    let run = root.join("run");
    fs::create_dir_all(&run)?;
    fs::set_permissions(&run, Permissions::from_mode(0o755))?;
    let path = jailed_path_on_host(root, &format!("{JAILED_VSOCK}_{GUEST_READY_HOST_PORT}"));
    if path.try_exists()? {
        fs::remove_file(&path)?;
    }
    let listener = StdUnixListener::bind(&path)
        .with_context(|| format!("binding Firecracker guest-ready socket {}", path.display()))?;
    fs::set_permissions(&path, Permissions::from_mode(0o666))?;
    Ok(listener)
}

fn jailer_uid(config: &FirecrackerConfig, record: &MachineRecord) -> Result<u32> {
    config
        .jailer_uid_base
        .checked_add(record.slot)
        .context("Firecracker jailer UID overflow")
}

#[cfg(target_os = "linux")]
fn process_running(pid_path: &Path) -> bool {
    let Ok(pid) = fs::read_to_string(pid_path) else {
        return false;
    };
    let Ok(pid) = pid.trim().parse::<u32>() else {
        return false;
    };
    PathBuf::from(format!("/proc/{pid}")).exists()
}

#[cfg(target_os = "linux")]
fn observe_machine_process(pid_path: &Path) -> Result<Option<bool>> {
    let pid = match fs::read_to_string(pid_path) {
        Ok(pid) => pid,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
        Err(error) => return Err(error).context("reading Firecracker pid"),
    };
    let pid = Pid::from_raw(pid.trim().parse().context("invalid Firecracker pid")?)
        .context("invalid Firecracker pid")?;
    let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(pidfd) => pidfd,
        Err(rustix::io::Errno::SRCH) => return Ok(Some(false)),
        Err(error) => return Err(error).context("opening Firecracker pidfd"),
    };
    Ok(Some(!wait_for_pidfd(&pidfd, Duration::ZERO)?))
}

#[cfg(target_os = "linux")]
fn stop_machine_process_blocking(
    machine_id: &str,
    pid_path: &Path,
    cgroup: &Path,
    timeout: Duration,
) -> Result<()> {
    let started = Instant::now();
    let remaining = || timeout.saturating_sub(started.elapsed());
    let pid = match fs::read_to_string(pid_path) {
        Ok(pid) => pid,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ensure_firecracker_cgroup_empty(cgroup);
        }
        Err(error) => return Err(error).context("reading Firecracker pid"),
    };
    let pid = pid
        .trim()
        .parse::<u32>()
        .context("invalid Firecracker pid")?;
    let rustix_pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .context("invalid Firecracker pid")?;
    let pidfd = match pidfd_open(rustix_pid, PidfdFlags::empty()) {
        Ok(pidfd) => pidfd,
        Err(rustix::io::Errno::SRCH) => {
            return wait_for_firecracker_cgroup_empty(cgroup, remaining);
        }
        Err(error) => return Err(error).context("opening Firecracker pidfd"),
    };
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    if wait_for_pidfd(&pidfd, Duration::ZERO)? {
        return wait_for_firecracker_cgroup_empty(cgroup, remaining);
    }
    let cmdline = fs::read(proc_dir.join("cmdline"))?;
    let arguments = cmdline
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>();
    let is_firecracker = arguments
        .first()
        .and_then(|argument| Path::new(argument.as_ref()).file_name())
        .is_some_and(|name| name == "firecracker");
    let id_argument = format!("--id={machine_id}");
    let has_machine_id = arguments.iter().any(|argument| argument == &id_argument)
        || arguments
            .windows(2)
            .any(|arguments| arguments[0] == "--id" && arguments[1] == machine_id);
    let process_cgroups = fs::read_to_string(proc_dir.join("cgroup"))?;
    let in_machine_cgroup = process_cgroups.lines().any(|line| {
        line.rsplit_once(':')
            .is_some_and(|(_, path)| path.split('/').any(|component| component == machine_id))
    });
    if !is_firecracker || !has_machine_id || !in_machine_cgroup {
        bail!("refusing to stop pid {pid}: it does not match Firecracker machine {machine_id}");
    }
    if !signal_pidfd(&pidfd, Signal::KILL)? || wait_for_pidfd(&pidfd, remaining())? {
        return wait_for_firecracker_cgroup_empty(cgroup, remaining);
    }
    bail!("Firecracker process {pid} remained after SIGKILL")
}

fn ensure_firecracker_cgroup_empty(cgroup: &Path) -> Result<()> {
    wait_for_firecracker_cgroup_empty(cgroup, || Duration::ZERO)
}

fn wait_for_firecracker_cgroup_empty(
    cgroup: &Path,
    remaining: impl Fn() -> Duration,
) -> Result<()> {
    let events = cgroup.join("cgroup.events");
    loop {
        let state = match fs::read_to_string(&events) {
            Ok(state) => state,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && !cgroup.try_exists()? =>
            {
                return Ok(());
            }
            Err(error) => return Err(error).context("checking Firecracker cgroup"),
        };
        if state.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        let time_left = remaining();
        ensure!(
            !time_left.is_zero() && state.lines().any(|line| line == "populated 1"),
            "cannot establish Firecracker exit: populated cgroup {}",
            cgroup.display()
        );
        std::thread::sleep(time_left.min(Duration::from_millis(1)));
    }
}

#[cfg(target_os = "linux")]
fn signal_pidfd(pidfd: &std::os::fd::OwnedFd, signal: Signal) -> Result<bool> {
    match pidfd_send_signal(pidfd, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(error).context("signaling Firecracker process"),
    }
}

#[cfg(target_os = "linux")]
fn wait_for_pidfd(pidfd: &std::os::fd::OwnedFd, timeout: Duration) -> Result<bool> {
    let timeout = Timespec::try_from(timeout).context("Firecracker stop timeout is too large")?;
    let mut pollfd = [PollFd::new(pidfd, PollFlags::IN)];
    Ok(poll(&mut pollfd, Some(&timeout))? > 0)
}

fn tail_file(path: &Path) -> Result<String> {
    if !path.exists() {
        return Ok(String::new());
    }
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(8_000);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Clone)]
struct GuestClient {
    shared: Arc<Shared>,
    vsock_path: PathBuf,
}

impl GuestClient {
    fn new(shared: Arc<Shared>, vsock_path: PathBuf) -> Self {
        Self { shared, vsock_path }
    }

    async fn ping(&self) -> Result<()> {
        self.ping_with_timeout(Duration::from_secs(2)).await
    }

    async fn with_liveness_probe<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T>>,
    ) -> crate::SandboxResult<T> {
        let check_guest = || async {
            self.ping()
                .await
                .map_err(|source| crate::SandboxError::Failure {
                    failure: crate::SandboxFailure::GuestUnresponsive,
                    source: source.context(crate::SandboxFailure::GuestUnresponsive),
                })
        };
        tokio::pin!(operation);
        let result = tokio::select! {
            biased;
            result = &mut operation => result,
            probe = async {
                tokio::time::sleep(Duration::from_millis(
                    self.shared.config.timeouts.guest_liveness_probe_delay_ms,
                ))
                .await;
                check_guest().await
            } => {
                probe?;
                operation.await
            }
        };
        if result.is_err() {
            check_guest().await?;
        }
        Ok(result?)
    }

    async fn ensure_online_cpus(&self, vcpu_count: u8, deadline: Instant) -> Result<()> {
        let response: GuestResponse = self
            .invoke_with_timeout(
                &GuestRequest::EnsureOnlineCpus { vcpu_count },
                balloon::api_timeout(deadline)?,
            )
            .await?;
        guest_response_result(&response, "onlining Firecracker guest CPUs")?;
        ensure!(
            response
                .online_vcpu_count
                .is_some_and(|online| online >= vcpu_count),
            "Firecracker guest did not confirm {vcpu_count} online CPUs"
        );
        Ok(())
    }

    async fn sync_clock(&self) -> Result<()> {
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .context("host clock is before the Unix epoch")?;
        let response: GuestResponse = self
            .invoke(&GuestRequest::SyncClock {
                unix_seconds: time.as_secs(),
                nanoseconds: time.subsec_nanos(),
            })
            .await?;
        guest_response_result(&response, "synchronizing Firecracker guest wall clock")
    }

    async fn ping_with_timeout(&self, timeout: Duration) -> Result<()> {
        let response: GuestResponse = self
            .invoke_with_timeout(&GuestRequest::Ping, timeout)
            .await?;
        guest_response_result(&response, "Firecracker guest healthcheck failed")?;
        let identity = response
            .identity
            .context("Firecracker guest healthcheck did not include its implementation identity")?;
        if identity.implementation_version.is_empty() {
            bail!("Firecracker guest healthcheck returned an empty implementation version");
        }
        if identity.build_id.is_empty() {
            bail!("Firecracker guest healthcheck returned an empty build id");
        }
        tracing::debug!(
            guest_version = identity.implementation_version,
            guest_build_id = identity.build_id,
            protocol_version = PROTOCOL_VERSION,
            "validated Firecracker guest protocol"
        );
        Ok(())
    }

    async fn invoke<Response>(&self, request: &GuestRequest) -> Result<Response>
    where
        Response: DeserializeOwned,
    {
        self.invoke_with_timeout(
            request,
            Duration::from_millis(self.shared.config.timeouts.guest_request_timeout_ms),
        )
        .await
    }

    async fn invoke_with_timeout<Response>(
        &self,
        request: &GuestRequest,
        timeout: Duration,
    ) -> Result<Response>
    where
        Response: DeserializeOwned,
    {
        let payload = serde_json::to_vec(&Message::new(request))?;
        if payload.len() > MAX_REQUEST_BYTES {
            bail!(
                "Firecracker guest request is too large: {} bytes",
                payload.len()
            );
        }
        let response = tokio::time::timeout(timeout, vsock_request(&self.vsock_path, &payload))
            .await
            .context("Firecracker guest request timed out")??;
        let message: Message<Response> = serde_json::from_slice(&response).with_context(|| {
            format!(
                "decoding Firecracker guest response: {}",
                String::from_utf8_lossy(&response)
            )
        })?;
        if message.protocol_version != PROTOCOL_VERSION {
            bail!(
                "unsupported Firecracker guest protocol version {}; expected {}",
                message.protocol_version,
                PROTOCOL_VERSION
            );
        }
        Ok(message.payload)
    }

    async fn exec(
        &self,
        spec: &SandboxSpec,
        command: &SandboxCommand,
    ) -> Result<SandboxCommandOutput> {
        if command.argv.is_empty() {
            bail!("sandbox command requires at least one argv entry");
        }
        let cwd = command
            .cwd
            .clone()
            .unwrap_or_else(|| spec.default_workdir.clone());
        let request_timeout = command
            .timeout
            .and_then(|timeout| timeout.checked_add(Duration::from_secs(5)))
            .unwrap_or_else(|| {
                Duration::from_millis(self.shared.config.timeouts.guest_request_timeout_ms)
            });
        let response: GuestResponse = self
            .invoke_with_timeout(
                &GuestRequest::Exec {
                    argv: command.argv.clone(),
                    env: command.env.clone(),
                    cwd: cwd.clone(),
                    timeout_ms: command
                        .timeout
                        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
                },
                request_timeout,
            )
            .await?;
        let mut stderr = response.stderr.unwrap_or_default();
        if let Some(error) = response.error {
            if !stderr.is_empty() {
                stderr.push('\n');
            }
            stderr.push_str(&error);
        }
        Ok(SandboxCommandOutput {
            ok: response.ok,
            exit_code: response.exit_code,
            stdout: response.stdout.unwrap_or_default(),
            stderr,
            command: command
                .display_argv
                .clone()
                .unwrap_or_else(|| command.argv.clone()),
            cwd: response.cwd.unwrap_or(cwd),
        })
    }

    async fn start_process(
        &self,
        spec: &SandboxSpec,
        command: &SandboxCommand,
        cleanup_machine_id: Option<String>,
    ) -> Result<SandboxProcessParts> {
        if command.argv.is_empty() {
            bail!("sandbox command requires at least one argv entry");
        }
        let cwd = command
            .cwd
            .clone()
            .unwrap_or_else(|| spec.default_workdir.clone());
        let response: GuestResponse = self
            .invoke(&GuestRequest::StartProcess {
                argv: command.argv.clone(),
                env: command.env.clone(),
                cwd: cwd.clone(),
            })
            .await?;
        if let Some(error) = response.error {
            bail!("Firecracker start_process failed: {error}");
        }
        let process_id = response
            .process_id
            .context("Firecracker start_process response did not include process_id")?;
        let bridge = Arc::new(FirecrackerProcessBridgeClient {
            guest: self.clone(),
            process_id: process_id.clone(),
        });
        let SandboxProcessParts {
            control: _control,
            stdout,
            stderr,
            stdin,
            wait,
        } = process_bridge::process_parts(bridge);
        let cleanup = Arc::new(ProcessCleanup {
            guest: self.clone(),
            process_id,
            machine_id: cleanup_machine_id,
            terminated: tokio::sync::Mutex::new(false),
        });
        Ok(SandboxProcessParts {
            control: Some(cleanup.clone()),
            stdout,
            stderr,
            stdin,
            wait: Box::pin(ProcessWait {
                wait,
                cleanup: Some(cleanup),
            }),
        })
    }

    async fn start_terminal(
        &self,
        spec: &SandboxSpec,
        command: &SandboxCommand,
        size: SandboxTerminalSize,
        cleanup_machine_id: Option<String>,
    ) -> Result<SandboxTerminalParts> {
        if command.argv.is_empty() {
            bail!("sandbox terminal command requires at least one argv entry");
        }
        let cwd = command
            .cwd
            .clone()
            .unwrap_or_else(|| spec.default_workdir.clone());
        let response: GuestResponse = self
            .invoke(&GuestRequest::StartTerminal {
                argv: command.argv.clone(),
                env: command.env.clone(),
                cwd,
                size: GuestTerminalSize {
                    rows: size.rows,
                    cols: size.cols,
                },
            })
            .await?;
        if let Some(error) = response.error {
            bail!("Firecracker start_terminal failed: {error}");
        }
        let process_id = response
            .process_id
            .context("Firecracker start_terminal response did not include process_id")?;
        let bridge = Arc::new(FirecrackerProcessBridgeClient {
            guest: self.clone(),
            process_id: process_id.clone(),
        });
        let SandboxTerminalParts {
            output,
            input,
            wait,
            control,
        } = process_bridge::terminal_parts(bridge);
        let cleanup = Arc::new(ProcessCleanup {
            guest: self.clone(),
            process_id,
            machine_id: cleanup_machine_id,
            terminated: tokio::sync::Mutex::new(false),
        });
        Ok(SandboxTerminalParts {
            output,
            input,
            wait: Box::pin(ProcessWait {
                wait,
                cleanup: Some(cleanup),
            }),
            control,
        })
    }

    async fn kill_process(&self, process_id: &str) -> Result<()> {
        let response: GuestResponse = self
            .invoke(&GuestRequest::KillProcess {
                process_id: process_id.to_string(),
            })
            .await?;
        guest_response_result(&response, "Firecracker kill_process failed")
    }

    async fn sync_filesystem(&self, path: &str) -> Result<()> {
        let response: GuestResponse = self
            .invoke(&GuestRequest::SyncFilesystem {
                path: path.to_string(),
            })
            .await?;
        guest_response_result(&response, "Firecracker guest filesystem sync failed")
    }

    async fn mount_resources(
        &self,
        mounts: Vec<exo_firecracker_protocol::GuestResourceMount>,
    ) -> Result<()> {
        let response: GuestResponse = self
            .invoke(&GuestRequest::MountResources { mounts })
            .await?;
        guest_response_result(&response, "Firecracker resource mounting failed")
    }

    async fn configure_network(
        &self,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
        prefix: u8,
    ) -> Result<()> {
        let response: GuestResponse = self
            .invoke(&GuestRequest::ConfigureNetwork {
                address,
                gateway,
                prefix,
            })
            .await?;
        guest_response_result(
            &response,
            "Firecracker fork clone network reconfiguration failed",
        )
    }
}

async fn vsock_request(path: &Path, payload: &[u8]) -> Result<Vec<u8>> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connecting to Firecracker vsock {}", path.display()))?;
    let mut stream = AsyncBufReader::new(stream);
    // Firecracker's host-initiated protocol requires CONNECT <guest-port> before
    // the Unix stream is forwarded to the guest AF_VSOCK listener.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/vsock.md#host-initiated-connections
    stream
        .get_mut()
        .write_all(format!("CONNECT {GUEST_AGENT_PORT}\n").as_bytes())
        .await?;
    stream.get_mut().flush().await?;
    let mut acknowledgement = Vec::new();
    // Bound the read itself, not just the post-read length check: the peer is
    // the VMM, and an endless ack line without a newline would otherwise grow
    // this buffer without limit. A truncated 129-byte read fails the checks.
    let mut limited = stream.take(129);
    limited.read_until(b'\n', &mut acknowledgement).await?;
    let stream = limited.into_inner();
    if acknowledgement.len() > 128
        || !acknowledgement.starts_with(b"OK ")
        || !acknowledgement.ends_with(b"\n")
    {
        bail!(
            "invalid Firecracker vsock acknowledgement: {:?}",
            String::from_utf8_lossy(&acknowledgement)
        );
    }
    let mut stream = stream.into_inner();
    let request_length = u32::try_from(payload.len()).context("guest request length overflow")?;
    stream.write_all(&request_length.to_be_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await?;
    let response_length =
        decode_frame_length(stream.read_u32().await?.to_be_bytes(), MAX_RESPONSE_BYTES).map_err(
            |length| anyhow!("Firecracker guest response is too large: {} bytes", length),
        )?;
    let mut response = vec![0; response_length];
    stream.read_exact(&mut response).await?;
    Ok(response)
}

fn guest_response_result(response: &GuestResponse, context: &str) -> Result<()> {
    if response.ok {
        return Ok(());
    }
    bail!(
        "{context}: {}",
        response.error.as_deref().unwrap_or("unknown error")
    )
}

struct FirecrackerProcessBridgeClient {
    guest: GuestClient,
    process_id: String,
}

#[async_trait]
impl process_bridge::Client for FirecrackerProcessBridgeClient {
    async fn request(&self, request: process_bridge::Request) -> Result<process_bridge::Response> {
        self.guest
            .invoke(&GuestRequest::ProcessBridge {
                process_id: self.process_id.clone(),
                request,
            })
            .await
    }
}

struct ProcessCleanup {
    guest: GuestClient,
    process_id: String,
    machine_id: Option<String>,
    terminated: tokio::sync::Mutex<bool>,
}

impl ProcessCleanup {
    fn request(self: Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            if let Err(error) = crate::SandboxProcessControl::terminate(self.as_ref()).await {
                tracing::warn!(%error, process_id = %self.process_id, "failed to clean up Firecracker process");
            }
        });
    }
}

#[async_trait]
impl crate::SandboxProcessControl for ProcessCleanup {
    async fn terminate(&self) -> Result<()> {
        let mut terminated = self.terminated.lock().await;
        if *terminated {
            return Ok(());
        }
        let process_result = self.guest.kill_process(&self.process_id).await;
        if let Some(machine_id) = &self.machine_id {
            let _lifecycle_guard = self
                .guest
                .shared
                .lifecycle_locks
                .lock_machine(machine_id)
                .await;
            self.guest.shared.cleanup_machine(machine_id, true).await?;
        } else {
            process_result?;
        }
        *terminated = true;
        Ok(())
    }
}

struct ProcessWait {
    wait: Pin<Box<dyn Future<Output = Result<i32>> + Send>>,
    cleanup: Option<Arc<ProcessCleanup>>,
}

impl Future for ProcessWait {
    type Output = Result<i32>;

    fn poll(mut self: Pin<&mut Self>, context: &mut TaskContext<'_>) -> Poll<Self::Output> {
        match self.wait.as_mut().poll(context) {
            Poll::Ready(result) => {
                if let Some(cleanup) = self.cleanup.take() {
                    cleanup.request();
                }
                Poll::Ready(result)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for ProcessWait {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup.request();
        }
    }
}

#[tracing::instrument(name = "firecracker.guest_ready", skip_all)]
async fn wait_for_guest(
    shared: &Shared,
    machine_id: &str,
    listener: StdUnixListener,
) -> Result<()> {
    let pid_path = shared.pid_path(machine_id);
    let stderr_path = jail_root(&shared.config, machine_id).join("firecracker.stderr");
    let timeouts = shared.config.timeouts;
    tokio::task::spawn_blocking(move || {
        wait_for_guest_blocking(&pid_path, &stderr_path, listener, timeouts)
    })
    .await
    .context("joining Firecracker guest-ready wait")?
}

#[tracing::instrument(name = "firecracker.restored_guest_ready", skip_all)]
async fn wait_for_restored_guest(shared: &Arc<Shared>, machine: &Machine) -> Result<()> {
    let started = Instant::now();
    let pid_path = shared.pid_path(&machine.record.machine_id);
    let stderr_path =
        jail_root(&shared.config, &machine.record.machine_id).join("firecracker.stderr");
    let guest = GuestClient::new(Arc::clone(shared), machine.vsock_path.clone());
    let mut observed_process = false;
    let guest_timeout = Duration::from_millis(shared.config.timeouts.guest_ready_timeout_ms);
    let pid_timeout = Duration::from_millis(shared.config.timeouts.pid_file_startup_timeout_ms);
    while started.elapsed() < guest_timeout {
        if process_running(&pid_path) {
            observed_process = true;
        } else if observed_process {
            bail!(
                "restored Firecracker process exited before the guest agent became ready: {}",
                tail_file(&stderr_path)?
            );
        } else if started.elapsed() >= pid_timeout {
            bail!(
                "restored Firecracker process did not become observable: {}",
                tail_file(&stderr_path)?
            );
        }
        if guest
            .ping_with_timeout(Duration::from_millis(100))
            .await
            .is_ok()
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    bail!(
        "restored Firecracker guest agent did not become ready: {}",
        tail_file(&stderr_path)?
    )
}

fn wait_for_guest_blocking(
    pid_path: &Path,
    stderr_path: &Path,
    listener: StdUnixListener,
    timeouts: FirecrackerTimeouts,
) -> Result<()> {
    let started = Instant::now();
    // With --new-pid-ns the jailer clones Firecracker and only then writes the
    // child's host PID, so Command::spawn returning can precede firecracker.pid.
    // https://github.com/firecracker-microvm/firecracker/blob/main/docs/jailer.md#jailer-usage
    let mut observed_process = false;
    listener.set_nonblocking(true)?;
    let guest_timeout = Duration::from_millis(timeouts.guest_ready_timeout_ms);
    let pid_timeout = Duration::from_millis(timeouts.pid_file_startup_timeout_ms);
    while started.elapsed() < guest_timeout {
        if process_running(pid_path) {
            observed_process = true;
        } else if observed_process {
            bail!("Firecracker process exited while waiting for the guest agent");
        } else if started.elapsed() >= pid_timeout {
            bail!(
                "Firecracker process did not become observable after launch; {}",
                tail_file(stderr_path)?
            );
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                // On macOS, the listener's mode applies to its connections.
                stream.set_nonblocking(false)?;
                match stream.set_read_timeout(Some(Duration::from_secs(1))) {
                    // macOS refuses this once the guest has sent everything and closed its end.
                    Err(error)
                        if cfg!(target_os = "macos")
                            && error.kind() == std::io::ErrorKind::InvalidInput => {}
                    result => result?,
                }
                let mut marker = [0_u8; 1];
                stream.read_exact(&mut marker)?;
                if marker != [1] {
                    bail!("invalid Firecracker guest-ready marker");
                }
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error).context("accepting Firecracker guest-ready signal"),
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    bail!(
        "Firecracker guest agent did not become ready; {}",
        tail_file(stderr_path)?
    )
}

async fn touch_machine(
    shared: &Shared,
    machines: &Mutex<HashMap<SandboxId, WarmMachineEntry>>,
    sandbox_id: &str,
    machine_id: &str,
) -> Result<()> {
    let touched = {
        let mut machines = machines.lock().await;
        if let Some(entry) = machines.get_mut(sandbox_id)
            && entry.machine_id == machine_id
        {
            entry.last_used_at = Instant::now();
            true
        } else {
            false
        }
    };
    if touched {
        let path = lease_path(&shared.config.state_root, machine_id);
        tokio::task::spawn_blocking(move || -> Result<()> {
            match File::open(path) {
                Ok(file) => file.set_modified(SystemTime::now())?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            Ok(())
        })
        .await??;
    }
    Ok(())
}

#[cfg(test)]
#[path = "firecracker_tests.rs"]
mod tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "firecracker_live_memory_tests.rs"]
mod live_memory_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "firecracker_live_cpu_tests.rs"]
mod live_cpu_tests;
