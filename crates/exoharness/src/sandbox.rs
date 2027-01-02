use crate::{DurableFileSystem, ResourceScope, SandboxAttachment, SandboxId, SandboxResult};
pub use crate::{EgressPolicy, SandboxNetworkPolicy};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, hash_map::DefaultHasher};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
#[cfg(feature = "basic-backend")]
mod native;
#[cfg(feature = "aws-agentcore")]
pub(crate) use native::validate_durable_file_systems;
#[cfg(feature = "basic-backend")]
pub use native::*;
#[cfg(feature = "basic-backend")]
pub(crate) use native::{WARM_SANDBOX_KEY_LABEL, WARM_SANDBOX_SPEC_HASH_LABEL};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxLifecycleConfig {
    pub idle_ttl: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxMountAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SandboxMount {
    pub host_path: PathBuf,
    pub guest_path: String,
    pub access: SandboxMountAccess,
    pub internal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EgressListenConfig {
    pub bind_address: std::net::Ipv4Addr,
    pub advertised_address: std::net::Ipv4Addr,
    #[serde(default)]
    pub http_port: u16,
    #[serde(default)]
    pub https_port: u16,
    #[serde(default)]
    pub dns_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SandboxEgressProxy {
    pub http: std::net::SocketAddrV4,
    pub https: std::net::SocketAddrV4,
    pub dns: std::net::SocketAddrV4,
}

impl SandboxEgressProxy {
    pub fn validate(&self) -> Result<()> {
        for endpoint in [self.http, self.https, self.dns] {
            if endpoint.port() == 0
                || endpoint.ip().is_unspecified()
                // On macOS, Firecracker connects for the guest, from the host itself.
                || (endpoint.ip().is_loopback() && cfg!(not(target_os = "macos")))
                || endpoint.ip().is_multicast()
                || endpoint.ip().is_broadcast()
            {
                bail!("egress proxy requires concrete, host-reachable IPv4 endpoints");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<crate::SandboxResourceShape>,
    pub mounts: Vec<SandboxMount>,
    pub durable_file_systems: Vec<DurableFileSystem>,
    pub default_workdir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tcp_ports: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRequest {
    pub sandbox_id: SandboxId,
    #[serde(default)]
    pub scope: ResourceScope,
    pub spec: SandboxSpec,
    pub policy: EgressPolicy,
    pub lifecycle: SandboxLifecycleConfig,
    pub provider_state: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxCommand {
    pub argv: Vec<String>,
    pub env: HashMap<String, String>,
    pub display_argv: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxCommandOutput {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub command: Vec<String>,
    pub cwd: String,
}

/// Opaque blob produced by `ManagedSandboxHandle::snapshot` and consumed by
/// `ManagedSandboxBackend::acquire_from_snapshot`. The `format` identifier is
/// the contract: a snapshot produced by one backend can only be restored by a
/// backend that declares support for that format.
#[derive(Debug, Clone)]
pub struct SnapshotPayload {
    pub format: SnapshotFormat,
    pub bytes: Bytes,
}

/// Open identifier for the on-disk format of a snapshot payload.
///
/// Portable formats use shared names that any backend can declare support for.
/// Backend-private references use namespaced names. Format evolution is
/// represented by a new, versioned identifier rather than a core enum variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SnapshotFormat(Cow<'static, str>);

#[allow(non_upper_case_globals)]
impl SnapshotFormat {
    /// `docker save` output: a tar of OCI image layers + manifest.
    pub const DockerImageTar: Self = Self::from_static("docker-image-tar");
    /// Portable content-addressed workspace chunks plus a manifest.
    pub const WorkspaceChunksV1: Self = Self::from_static("workspace-chunks-v1");
    /// Reference to a named snapshot in Daytona's registry.
    pub const DaytonaRef: Self = Self::from_static("daytona-ref");
    /// Reference to an E2B snapshot template id.
    pub const E2bRef: Self = Self::from_static("e2b-ref");
    /// Reference to a Sprites checkpoint id.
    pub const SpritesRef: Self = Self::from_static("sprites-ref");
    /// Reference to a `.smolmachine` pack on the local disk.
    pub const SmolvmMachinePack: Self = Self::from_static("smolvm-machine-pack");
    pub const SmolvmFilesystemRef: Self = Self::from_static("smolvm-filesystem-ref-v1");
    /// Reference to an immutable bundle in a Firecracker host's private root.
    pub const FirecrackerHostRef: Self = Self::from_static("firecracker-host-ref");
    pub const FirecrackerFilesystemRef: Self = Self::from_static("firecracker-filesystem-ref-v1");
    pub const FirecrackerLazyFilesystemRef: Self =
        Self::from_static("firecracker-lazy-filesystem-ref-v1");

    pub const fn from_static(format: &'static str) -> Self {
        Self(Cow::Borrowed(format))
    }

    pub fn new(format: impl Into<Cow<'static, str>>) -> Self {
        Self(format.into())
    }

    pub fn as_str(&self) -> &str {
        self.0.as_ref()
    }

    fn from_serialized(format: String) -> Self {
        match format.as_str() {
            "docker-image-tar" | "DockerImageTar" | "docker_image_tar" => Self::DockerImageTar,
            "workspace-chunks-v1" => Self::WorkspaceChunksV1,
            "daytona-ref" | "DaytonaSnapshot" | "daytona_snapshot" => Self::DaytonaRef,
            "e2b-ref" | "E2bSnapshot" | "e2b_snapshot" => Self::E2bRef,
            "sprites-ref" | "SpritesSnapshot" | "sprites_snapshot" => Self::SpritesRef,
            "smolvm-machine-pack" | "SmolMachinePack" | "smol_machine_pack" => {
                Self::SmolvmMachinePack
            }
            "firecracker-host-ref" | "FirecrackerSnapshot" | "firecracker_snapshot" => {
                Self::FirecrackerHostRef
            }
            _ => Self(Cow::Owned(format)),
        }
    }
}

impl<'de> Deserialize<'de> for SnapshotFormat {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::from_serialized)
    }
}

impl fmt::Display for SnapshotFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SnapshotFormat {
    type Err = std::convert::Infallible;

    fn from_str(format: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self(Cow::Owned(format.to_string())))
    }
}

/// The result of a live resource update. Grants include guest/kernel overhead;
/// reserve backend host overhead separately. They do not promise free application
/// memory or a particular guest CPU topology.
#[derive(Debug)]
#[must_use = "inspect incomplete updates and retain their reservation until reconciliation"]
pub enum SandboxResourceUpdate {
    /// All requested limits are applied and memory ballooning has converged.
    Applied { grant: crate::SandboxResourceShape },
    /// Some limits may have changed. Retain this guest reservation plus backend
    /// overhead and retry the target; this does not confirm usable capacity.
    Incomplete {
        reservation: crate::SandboxResourceShape,
        error: crate::SandboxError,
    },
}

#[async_trait]
pub trait ManagedSandboxHandle: Send + Sync {
    fn id(&self) -> &str;

    fn provider_state(&self) -> Option<Value> {
        None
    }

    /// The image the sandbox is actually running when the backend substituted
    /// the requested one (e.g. a snapshot restore boots from a freshly loaded
    /// tag). Callers persist this so every process resolves the same warm
    /// sandbox after a restore.
    fn effective_image(&self) -> Option<String> {
        None
    }

    async fn command_environment(&self) -> Result<HashMap<String, String>> {
        Ok(HashMap::new())
    }

    async fn is_running(&self) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Keep this sandbox available during a turn. Backends whose lifecycle
    /// already covers turn activity do not need a separate guard.
    async fn activity(&self) -> Result<crate::SandboxActivity> {
        Ok(crate::SandboxActivity::noop())
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput>;

    /// Execute a readiness command and report `GuestUnresponsive` when the
    /// backend can confirm that the guest agent is unavailable. The command
    /// keeps its normal timeout while the guest is responsive.
    async fn exec_with_guest_liveness(
        &self,
        command: &SandboxCommand,
    ) -> crate::SandboxResult<SandboxCommandOutput> {
        Ok(self.exec(command).await?)
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<crate::SandboxProcessParts>;

    async fn start_terminal(
        &self,
        _command: &SandboxCommand,
        _size: crate::SandboxTerminalSize,
    ) -> Result<crate::SandboxTerminalParts> {
        bail!("sandbox backend does not support terminal sessions")
    }

    fn supports_tcp(&self) -> bool {
        false
    }

    async fn connect_tcp(&self, _port: u16) -> Result<Option<BoxSandboxTcpStream>> {
        Ok(None)
    }

    /// Reach a WebSocket server listening on `port` inside the sandbox at
    /// `path` and complete the client handshake. The default handshakes over
    /// the `connect_tcp` stream; backends that can only proxy HTTP to guest
    /// ports perform the upgrade themselves.
    #[cfg(all(not(target_arch = "wasm32"), feature = "basic-backend"))]
    async fn connect_websocket(
        &self,
        port: u16,
        path: &str,
    ) -> Result<Option<BoxSandboxWebSocket>> {
        let Some(stream) = self.connect_tcp(port).await? else {
            return Ok(None);
        };
        Ok(Some(websocket_over(stream, port, path).await?))
    }

    /// The largest resource shape this running sandbox can reach without restart.
    /// None means live expansion is unsupported or was not enabled at boot.
    fn live_resource_ceiling(&self) -> Option<crate::SandboxResourceShape> {
        None
    }

    /// The committed resource grant, if the backend supports querying it.
    /// This waits for pending growth and includes grants retained after a failed
    /// expansion; it does not report the ceiling or actual resident memory.
    async fn live_resource_grant(&self) -> Result<Option<crate::SandboxResourceShape>> {
        Ok(None)
    }

    /// Increase to an absolute target after reserving host capacity,
    /// including configured backend overhead. A backend can reject unsupported targets. Applied confirms the limits are installed
    /// and ballooning has converged. Incomplete reports the reservation to retain
    /// until live_resource_grant reconciles it, or the sandbox is terminated.
    /// Growth may continue after cancellation. Retrying the same target is safe.
    async fn expand_resources(
        &self,
        _resources: crate::SandboxResourceShape,
    ) -> SandboxResult<SandboxResourceUpdate> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "sandbox handle does not support live resource expansion".into(),
        }
        .into())
    }

    async fn stop(&self) -> Result<()>;

    /// Relinquish lifecycle ownership without stopping the sandbox and return
    /// the descriptor required to attach to it elsewhere.
    async fn detach(&self) -> Result<SandboxAttachment>;

    /// Capture the requested state and leave the source usable. Reject unsupported
    /// kinds or writable mounts before capture; never silently omit filesystem state.
    async fn snapshot(&self, kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload>;

    async fn snapshot_template(
        &self,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "sandbox handle does not support template capture".into(),
        }
        .into())
    }

    async fn delete_snapshot(&self, _payload: SnapshotPayload) -> Result<()> {
        bail!("sandbox handle does not support snapshot deletion")
    }
}

pub trait SandboxTcpStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}

impl<T> SandboxTcpStream for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}

pub type BoxSandboxTcpStream = Pin<Box<dyn SandboxTcpStream>>;

/// A WebSocket to a port inside the sandbox with the client handshake done.
#[cfg(all(not(target_arch = "wasm32"), feature = "basic-backend"))]
pub trait SandboxWebSocket:
    futures::Stream<
        Item = std::result::Result<
            tokio_tungstenite::tungstenite::Message,
            tokio_tungstenite::tungstenite::Error,
        >,
    > + futures::Sink<
        tokio_tungstenite::tungstenite::Message,
        Error = tokio_tungstenite::tungstenite::Error,
    > + Send
    + Unpin
{
}

#[cfg(all(not(target_arch = "wasm32"), feature = "basic-backend"))]
impl<T> SandboxWebSocket for T where
    T: futures::Stream<
            Item = std::result::Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Send
        + Unpin
{
}

#[cfg(all(not(target_arch = "wasm32"), feature = "basic-backend"))]
pub type BoxSandboxWebSocket = Pin<Box<dyn SandboxWebSocket>>;

/// Complete a WebSocket client handshake over a stream to `port` at `path`.
#[cfg(all(not(target_arch = "wasm32"), feature = "basic-backend"))]
pub(crate) async fn websocket_over(
    stream: BoxSandboxTcpStream,
    port: u16,
    path: &str,
) -> Result<BoxSandboxWebSocket> {
    let (socket, _) =
        tokio_tungstenite::client_async(format!("ws://127.0.0.1:{port}{path}"), stream).await?;
    Ok(Box::pin(socket))
}

/// Facts about a backend that generic callers need before acquiring from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxBackendCapabilities {
    /// Requests may carry durable file systems.
    pub durable_file_systems: bool,
    /// The working directory the backend provides when a request names none.
    pub default_workdir: Option<String>,
    /// Sandboxes always have outbound networking regardless of the egress
    /// policy the request asks for.
    pub networking_always_enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SandboxImageConfiguration {
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub env: Option<Vec<String>>,
    pub working_dir: Option<String>,
    pub healthcheck: Option<SandboxImageHealthcheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SandboxImageHealthcheck {
    pub test: Vec<String>,
    pub interval: Option<u64>,
    pub timeout: Option<u64>,
    pub start_period: Option<u64>,
    pub retries: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedSandboxImage {
    pub image: String,
    pub configuration: SandboxImageConfiguration,
}

#[async_trait]
pub trait ManagedSandboxBackend: Send + Sync {
    /// Host capacity to reserve for a requested guest grant, including provider
    /// overhead. Query this before acquisition, restore or increasing a live
    /// grant. For restore, pass the snapshot to include its saved grant without
    /// changing the request's original resource shape.
    fn host_resource_reservation(
        &self,
        _resources: crate::SandboxResourceShape,
        _snapshot: Option<&SnapshotPayload>,
    ) -> Result<crate::SandboxResourceShape> {
        bail!("sandbox backend does not report host resource reservations")
    }

    #[cfg(feature = "basic-backend")]
    fn with_external_proxy(
        &self,
        _proxy: crate::egress::ExternalProxyConfig,
    ) -> Result<Arc<dyn ManagedSandboxBackend>> {
        bail!("sandbox backend does not support external proxies")
    }

    async fn materialize_resources(
        &self,
        _request: crate::resources::MaterializeResourcesRequest,
    ) -> Result<Vec<crate::FileSystemMount>> {
        bail!("sandbox backend does not support filesystem resources")
    }

    async fn remove_thread_resources(
        &self,
        _agent: crate::AgentId,
        _thread: crate::ThreadId,
    ) -> Result<()> {
        bail!("sandbox backend does not support filesystem resources")
    }

    fn is_local(&self) -> bool;

    fn capabilities(&self) -> SandboxBackendCapabilities;

    /// Whether stopping leaves provider-owned disks that deletion must reclaim.
    fn retains_disk_when_stopped(&self) -> bool {
        false
    }

    /// Whether stopping an uncached sandbox needs persisted provider state.
    /// Backends addressing resources directly by sandbox ID can skip loading it.
    fn stop_requires_provider_state(&self) -> bool {
        true
    }

    /// Formats this backend can consume in `acquire_from_snapshot`.
    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat];

    /// Convert a backend-private snapshot reference into a portable payload
    /// (e.g. [`SnapshotFormat::DockerImageTar`]) that other backends can
    /// restore, so a sandbox can migrate between providers. Only
    /// reference-style payloads need exporting: tarball and chunk payloads
    /// are already portable, and backends that cannot export simply keep the
    /// default, which fails the restore with the unsupported-format error.
    async fn export_portable_snapshot(&self, _payload: SnapshotPayload) -> Result<SnapshotPayload> {
        bail!("sandbox backend cannot export snapshots to a portable format")
    }

    async fn resolve_image(&self, _image: &str) -> Result<ResolvedSandboxImage> {
        bail!("sandbox backend does not expose image configuration")
    }

    /// Enforce `request.policy` before returning a usable handle. Attach,
    /// restore, and fork must provide the same guarantee or reject the policy.
    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>>;

    /// Connect to a published port. Backends whose acquisition changes lifecycle
    /// ownership should inspect the existing sandbox without restarting it.
    async fn connect_tcp(
        &self,
        request: SandboxRequest,
        port: u16,
    ) -> Result<Option<BoxSandboxTcpStream>> {
        self.acquire(request).await?.connect_tcp(port).await
    }

    /// Stop a persisted sandbox when no in-process handle is available. Backends
    /// with stable resource IDs can override this to avoid starting it first.
    async fn stop(&self, request: SandboxRequest) -> Result<()> {
        self.acquire(request).await?.stop().await
    }

    /// Reconnect to an existing sandbox without provisioning or resuming it.
    /// `request` is available when the caller retained the acquisition context,
    /// and `previous` when it still holds a handle; remote backends may resolve
    /// `sandbox_id` without either. Return `None` when the sandbox is not running
    /// or reconnection is unsupported. Reuse `previous` when its connection is
    /// unchanged so any process bookkeeping remains intact.
    async fn resolve_existing(
        &self,
        _sandbox_id: &str,
        _request: Option<&SandboxRequest>,
        _previous: Option<&Arc<dyn ManagedSandboxHandle>>,
    ) -> Result<Option<Arc<dyn ManagedSandboxHandle>>> {
        Ok(None)
    }

    /// Stop the sandbox identified by `sandbox_id`, even if `previous` is stale.
    /// Backends with independently changing allocations should override this to
    /// target the current allocation without acquiring or resuming a sandbox.
    async fn stop_existing(
        &self,
        _sandbox_id: &str,
        previous: &Arc<dyn ManagedSandboxHandle>,
    ) -> Result<()> {
        previous.stop().await
    }

    /// Terminate an existing sandbox. Backends that can resolve IDs independently
    /// may override this to work without the original acquisition request.
    async fn terminate_existing(
        &self,
        _sandbox_id: &str,
        request: Option<&SandboxRequest>,
    ) -> Result<()> {
        self.terminate(
            request
                .context("sandbox termination requires its acquisition request")?
                .clone(),
        )
        .await
    }

    /// Whether an operation failure requires reconnecting before the next operation.
    /// Ordinary command failures and missing process IDs must not invalidate a handle.
    /// Callers must not replay an operation whose outcome is ambiguous.
    fn invalidates_handle(&self, _error: &anyhow::Error) -> bool {
        false
    }

    async fn attach(
        &self,
        request: SandboxRequest,
        attachment: SandboxAttachment,
    ) -> Result<Arc<dyn ManagedSandboxHandle>>;

    /// Acquire a sandbox initialised from a previously-captured snapshot.
    /// The request is honoured for mounts, network, lifecycle, etc., but the
    /// container's filesystem is sourced from the payload instead of
    /// `request.spec.image`. Returns an error if this backend can't restore
    /// the supplied `payload.format`.
    async fn acquire_from_snapshot(
        &self,
        request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>>;

    /// Capture the requested state and release execution resources. Restore it
    /// with acquire_from_snapshot; unsupported kinds must leave the source intact.
    /// The returned snapshot has its own lifetime and is deleted with delete_snapshot.
    /// Used by the hosted sandbox service to checkpoint before releasing a VM.
    async fn suspend(
        &self,
        request: SandboxRequest,
        kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload>;

    /// Permanently destroy the sandbox addressed by `request` and any retained
    /// backend state. Unlike stopping a handle, termination must be idempotent.
    async fn terminate(&self, _request: SandboxRequest) -> Result<()> {
        bail!("sandbox backend does not support explicit termination")
    }

    async fn delete_snapshot(&self, _payload: SnapshotPayload) -> Result<()> {
        bail!("sandbox backend does not support snapshot deletion")
    }

    /// Copy the current state of `source` to `target`.
    async fn fork_sandbox(
        &self,
        _source: SandboxRequest,
        _target: SandboxRequest,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("sandbox backend does not support forking")
    }
}

pub const DEFAULT_SANDBOX_IMAGE: &str = crate::sandbox_provider::DEFAULT_DOCKER_IMAGE;
pub const SANDBOX_HOME_DIR: &str = "/home/exo";
pub const SANDBOX_MAIN_MOUNT_DIR: &str = "/home/exo/workspace";

pub(crate) fn sandbox_spec_hash(spec: &SandboxSpec) -> String {
    let mut hasher = DefaultHasher::new();
    spec.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}
