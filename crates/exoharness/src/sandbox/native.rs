use super::*;
use std::collections::{HashMap, hash_map::DefaultHasher};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{DurableFileSystem, SandboxAttachment, SandboxId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerCliFlavor {
    AppleContainer,
    Docker,
}

impl ContainerCliFlavor {
    fn default_binary(self) -> &'static str {
        match self {
            Self::AppleContainer => "container",
            Self::Docker => "docker",
        }
    }

    fn requires_system_start(self) -> bool {
        matches!(self, Self::AppleContainer)
    }
}

pub(crate) const DEFAULT_ENABLED_NETWORK_NAME: &str = "exo-default";
const WARM_SANDBOX_KEEPALIVE_ARGV: &[&str] = &["sleep", "infinity"];
const WARM_SANDBOX_HEALTHCHECK_TIMEOUT: Duration = Duration::from_secs(3);
const WARM_SANDBOX_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const APPLE_CONTAINER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
const ORPHANED_WARM_SANDBOX_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_NETWORK_CREATE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_NETWORK_CREATE_RETRY_DELAY: Duration = Duration::from_millis(200);
pub(crate) const WARM_SANDBOX_KEY_LABEL: &str = "exo.sandbox.key";
pub(crate) const WARM_SANDBOX_SPEC_HASH_LABEL: &str = "exo.sandbox.spec-hash";
const WARM_SANDBOX_NETWORK_LABEL: &str = "exo.sandbox.networking";
pub(crate) const WARM_SANDBOX_OWNER_PID_LABEL: &str = "exo.sandbox.owner-pid";
const APPLE_ABSOLUTE_TIME_UNIX_OFFSET_SECONDS: f64 = 978_307_200.0;
const DURABLE_FILE_SYSTEM_ROOT_ENV: &str = "EXO_DURABLE_FILE_SYSTEM_ROOT";

#[derive(Debug, Clone)]
struct WarmSandboxEntry {
    name: String,
    request: SandboxRequest,
    last_used_at: Instant,
    owned: bool,
}

#[derive(Debug, Deserialize)]
struct ContainerListItem {
    status: Option<AppleContainerListStatus>,
    #[serde(rename = "startedDate")]
    started_date: Option<f64>,
    configuration: ContainerListConfiguration,
}

impl ContainerListItem {
    fn state(&self) -> Option<&str> {
        self.status.as_ref().map(AppleContainerListStatus::state)
    }

    fn apple_absolute_started_date(&self) -> Result<Option<f64>> {
        if self.started_date.is_some() {
            return Ok(self.started_date);
        }
        let Some(started_date) = self
            .status
            .as_ref()
            .and_then(AppleContainerListStatus::started_date)
        else {
            return Ok(None);
        };
        let unix_timestamp = DateTime::parse_from_rfc3339(started_date)
            .with_context(|| format!("invalid Apple container startedDate {started_date:?}"))?
            .timestamp_millis() as f64
            / 1_000.0;
        Ok(Some(
            unix_timestamp - APPLE_ABSOLUTE_TIME_UNIX_OFFSET_SECONDS,
        ))
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AppleContainerListStatus {
    Legacy(String),
    Current {
        state: String,
        #[serde(rename = "startedDate")]
        started_date: Option<String>,
    },
}

impl AppleContainerListStatus {
    fn state(&self) -> &str {
        match self {
            Self::Legacy(state) | Self::Current { state, .. } => state,
        }
    }

    fn started_date(&self) -> Option<&str> {
        match self {
            Self::Legacy(_) => None,
            Self::Current { started_date, .. } => started_date.as_deref(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ContainerListConfiguration {
    id: String,
    #[serde(default)]
    labels: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct DockerInspectItem {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "State")]
    state: DockerInspectState,
    #[serde(rename = "Config")]
    config: DockerInspectConfiguration,
}

#[derive(Debug, Deserialize)]
struct DockerInspectState {
    #[serde(rename = "Status")]
    status: Option<String>,
    #[serde(rename = "StartedAt")]
    started_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DockerInspectConfiguration {
    #[serde(rename = "Labels", default)]
    labels: HashMap<String, String>,
}

/// One entry of `docker ps ... --format '{{json .}}'` output.
#[derive(Debug, Deserialize)]
struct DockerPsListItem {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Names", default)]
    names: DockerPsNames,
}

/// `Names` is emitted as a plain string by current docker CLI versions but as
/// an array by older ones, so accept both shapes.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(untagged)]
enum DockerPsNames {
    #[default]
    None,
    Single(String),
    Many(Vec<String>),
}

impl DockerPsNames {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Single(name) => vec![name],
            Self::Many(names) => names,
        }
    }
}

fn parse_docker_ps_items(stdout: &[u8]) -> Result<Vec<DockerPsListItem>> {
    // With `--format '{{json .}}'` docker emits one JSON object per line.
    let text = String::from_utf8_lossy(stdout);
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .with_context(|| format!("failed to parse docker ps output line: {line}"))
        })
        .collect()
}

async fn inspect_running_docker_container(
    container_bin: &Path,
    container_id: &str,
) -> Result<String> {
    let container_id = container_id.trim();
    if container_id.is_empty() {
        bail!("Docker container id must not be empty");
    }
    let output = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        ["inspect", container_id],
    )
    .await
    .with_context(|| missing_container_cli_message(ContainerCliFlavor::Docker, container_bin))?;
    if !output.status.success() {
        bail!(
            "failed to inspect Docker container {container_id}: {}",
            render_command_error(&output.stderr)
        );
    }
    let mut containers = serde_json::from_slice::<Vec<DockerInspectItem>>(&output.stdout)?;
    let container = containers
        .pop()
        .ok_or_else(|| anyhow!("Docker inspect returned no container for {container_id}"))?;
    if container.state.status.as_deref() != Some("running") {
        bail!("Docker container {container_id} is not running");
    }
    Ok(container.id)
}

#[derive(Debug)]
pub struct CliContainerSandboxBackend {
    cli: ContainerCliFlavor,
    container_bin: PathBuf,
    durable_file_system_root: Option<PathBuf>,
    system_started: Mutex<bool>,
    network_created: Mutex<bool>,
    warm_sandboxes: Arc<Mutex<HashMap<SandboxId, WarmSandboxEntry>>>,
}

static DOCKER_CONSUMABLE_SNAPSHOT_FORMATS: [SnapshotFormat; 1] = [SnapshotFormat::DockerImageTar];

impl CliContainerSandboxBackend {
    pub fn apple_container() -> Self {
        Self::new(ContainerCliFlavor::AppleContainer)
    }

    pub fn docker() -> Self {
        Self::new(ContainerCliFlavor::Docker)
    }

    pub fn with_durable_file_system_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.durable_file_system_root = Some(root.into());
        self
    }

    fn new(cli: ContainerCliFlavor) -> Self {
        Self {
            cli,
            container_bin: PathBuf::from(cli.default_binary()),
            durable_file_system_root: None,
            system_started: Mutex::new(false),
            network_created: Mutex::new(false),
            warm_sandboxes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn ensure_system_started(&self) -> Result<()> {
        let mut started = self.system_started.lock().await;
        if *started {
            return Ok(());
        }

        if self.cli.requires_system_start() {
            let output = Command::new(&self.container_bin)
                .arg("system")
                .arg("start")
                .kill_on_drop(true)
                .output()
                .await
                .with_context(|| missing_container_cli_message(self.cli, &self.container_bin))?;
            if !output.status.success() {
                return Err(anyhow!(
                    "failed to start container system: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
        }

        if let Err(error) = reap_orphaned_warm_sandboxes(&self.container_bin, self.cli).await {
            tracing::warn!(%error, "failed to reap orphaned warm sandboxes");
        }
        *started = true;
        Ok(())
    }

    async fn ensure_default_network_created(&self) -> Result<()> {
        let mut created = self.network_created.lock().await;
        if *created {
            return Ok(());
        }

        let deadline = Instant::now() + DEFAULT_NETWORK_CREATE_TIMEOUT;
        loop {
            let output = Command::new(&self.container_bin)
                .arg("network")
                .arg("create")
                .arg(DEFAULT_ENABLED_NETWORK_NAME)
                .kill_on_drop(true)
                .output()
                .await?;
            if output.status.success() {
                *created = true;
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if stderr.contains("already exists") {
                *created = true;
                return Ok(());
            }
            if stderr.contains("pending operation") && Instant::now() < deadline {
                tokio::time::sleep(DEFAULT_NETWORK_CREATE_RETRY_DELAY).await;
                continue;
            }

            return Err(anyhow!(
                "failed to create default container network {DEFAULT_ENABLED_NETWORK_NAME}: {stderr}"
            ));
        }
    }

    async fn prepare_request(&self, request: SandboxRequest) -> Result<SandboxRequest> {
        validate_durable_file_system_mounts(
            &request.spec.mounts,
            &request.spec.durable_file_systems,
        )?;
        self.ensure_system_started().await?;
        if matches!(
            request.policy.networking,
            SandboxNetworkPolicy::Unrestricted
        ) {
            self.ensure_default_network_created().await?;
        }

        let mut mounts = request
            .spec
            .mounts
            .into_iter()
            .map(|mount| {
                let host_path = std::fs::canonicalize(&mount.host_path)?;
                if !host_path.is_dir() {
                    bail!(
                        "sandbox mount root is not a directory: {}",
                        host_path.display()
                    );
                }
                Ok(SandboxMount { host_path, ..mount })
            })
            .collect::<Result<Vec<_>>>()?;
        mounts.extend(materialize_durable_file_systems(
            request.sandbox_id.as_str(),
            &request.spec.durable_file_systems,
            self.durable_file_system_root.as_deref(),
        )?);

        Ok(SandboxRequest {
            policy: request.policy,
            sandbox_id: request.sandbox_id,
            scope: request.scope,
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: if request.spec.image.trim().is_empty() {
                    DEFAULT_SANDBOX_IMAGE.to_string()
                } else {
                    request.spec.image
                },
                resources: request.spec.resources,
                mounts,
                durable_file_systems: request.spec.durable_file_systems,
                default_workdir: request.spec.default_workdir,
            },
            lifecycle: request.lifecycle,
            provider_state: request.provider_state,
        })
    }

    async fn reap_expired_warm_sandboxes(&self) {
        let now = Instant::now();
        let expired = {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            let expired_keys = warm_sandboxes
                .iter()
                .filter_map(|(key, entry)| {
                    let ttl = entry.request.lifecycle.idle_ttl?;
                    (entry.owned && entry.last_used_at + ttl <= now).then(|| key.clone())
                })
                .collect::<Vec<_>>();

            expired_keys
                .into_iter()
                .filter_map(|key| warm_sandboxes.remove(&key))
                .collect::<Vec<_>>()
        };

        for entry in expired {
            schedule_cleanup_named_container(self.container_bin.clone(), self.cli, entry.name);
        }
    }
}

impl Drop for CliContainerSandboxBackend {
    fn drop(&mut self) {
        // Warm sandboxes intentionally outlive a single CLI/REPL process so a
        // restarted agent can reattach to the same environment. Stale containers
        // are cleaned by the orphan reaper on later backend startup.
    }
}

#[async_trait]
impl ManagedSandboxBackend for CliContainerSandboxBackend {
    fn is_local(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxBackendCapabilities {
        SandboxBackendCapabilities {
            durable_file_systems: true,
            default_workdir: Some(SANDBOX_MAIN_MOUNT_DIR.to_string()),
            networking_always_enabled: false,
        }
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        match self.cli {
            ContainerCliFlavor::Docker => &DOCKER_CONSUMABLE_SNAPSHOT_FORMATS,
            ContainerCliFlavor::AppleContainer => &[],
        }
    }

    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        request.policy.validate_basic("container sandbox")?;
        let request = self.prepare_request(request).await?;

        if request.lifecycle.idle_ttl.is_none() {
            return Ok(Arc::new(OneShotSandboxHandle {
                id: format!("oneshot:{}", request.sandbox_id.as_str()),
                container_bin: self.container_bin.clone(),
                request,
            }));
        }

        self.reap_expired_warm_sandboxes().await;

        let replaced = {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            match warm_sandboxes.get(request.sandbox_id.as_str()) {
                Some(entry)
                    if entry.request.spec == request.spec
                        && entry.request.policy == request.policy =>
                {
                    return Ok(Arc::new(WarmSandboxHandle {
                        id: format!("warm:{}", request.sandbox_id.as_str()),
                        cli: self.cli,
                        container_bin: self.container_bin.clone(),
                        request,
                        warm_sandboxes: Arc::clone(&self.warm_sandboxes),
                    }));
                }
                Some(_) => warm_sandboxes.remove(request.sandbox_id.as_str()),
                None => None,
            }
        };
        if let Some(entry) = replaced
            && entry.owned
        {
            schedule_cleanup_named_container(self.container_bin.clone(), self.cli, entry.name);
        }

        let (name, owned) =
            match find_running_warm_sandbox(&self.container_bin, self.cli, &request).await? {
                Some(name) => (name, false),
                None => (
                    create_unique_warm_sandbox(&self.container_bin, &request).await?,
                    true,
                ),
            };

        {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            warm_sandboxes.insert(
                request.sandbox_id.clone(),
                WarmSandboxEntry {
                    name: name.clone(),
                    request: request.clone(),
                    last_used_at: Instant::now(),
                    owned,
                },
            );
        }

        Ok(Arc::new(WarmSandboxHandle {
            id: format!("warm:{}", request.sandbox_id.as_str()),
            cli: self.cli,
            container_bin: self.container_bin.clone(),
            request,
            warm_sandboxes: Arc::clone(&self.warm_sandboxes),
        }))
    }

    async fn attach(
        &self,
        request: SandboxRequest,
        attachment: SandboxAttachment,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        request.policy.validate_basic("container sandbox")?;
        ensure!(
            request.policy.networking == SandboxNetworkPolicy::Unrestricted,
            "Docker attachments cannot enforce policy.networking.disabled"
        );
        if self.cli != ContainerCliFlavor::Docker {
            bail!("Docker container attachments require the Docker sandbox provider");
        }
        let SandboxAttachment::DockerContainer { container_id } = attachment;
        let container_id =
            inspect_running_docker_container(&self.container_bin, &container_id).await?;
        Ok(Arc::new(BorrowedDockerSandboxHandle {
            id: format!("borrowed-docker:{container_id}"),
            container_bin: self.container_bin.clone(),
            container_id,
            spec: request.spec,
        }))
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "container sandbox backend does not support suspension".into(),
        }
        .into())
    }

    async fn acquire_from_snapshot(
        &self,
        request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.restore_snapshot(request, payload)
            .await
            .map_err(crate::SandboxError::from)
    }

    async fn terminate(&self, request: SandboxRequest) -> Result<()> {
        if let Some(entry) = self
            .warm_sandboxes
            .lock()
            .await
            .remove(request.sandbox_id.as_str())
        {
            cleanup_named_container(&self.container_bin, self.cli, &entry.name).await?;
        }
        for container in find_sandbox_containers_for_id(
            &self.container_bin,
            self.cli,
            request.sandbox_id.as_str(),
        )
        .await?
        {
            cleanup_named_container(&self.container_bin, self.cli, &container).await?;
        }
        Ok(())
    }
}

impl CliContainerSandboxBackend {
    async fn restore_snapshot(
        &self,
        request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        request.policy.validate_basic("container sandbox")?;
        if request.lifecycle.idle_ttl.is_none() {
            bail!("restore-from-snapshot requires a warm sandbox lifecycle (idle_ttl must be set)");
        }
        if self.cli == ContainerCliFlavor::AppleContainer {
            bail!("restore-from-snapshot is not yet implemented for the apple-container backend");
        }

        let image_tag = docker_load_image(&self.container_bin, &payload.bytes).await?;

        // Build a fresh request that points at the loaded image. Mounts,
        // network policy, lifecycle, and key are all preserved from the
        // original request so the restored sandbox is otherwise identical.
        let mut request = self.prepare_request(request).await?;
        request.spec.image = image_tag;

        // Evict any pre-existing warm container for this key — we want a
        // fresh container booted from the restored image, not a reuse of
        // whatever was running before.
        let replaced = {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            warm_sandboxes.remove(request.sandbox_id.as_str())
        };
        if let Some(entry) = replaced {
            schedule_cleanup_named_container(self.container_bin.clone(), self.cli, entry.name);
        }

        let name = create_unique_warm_sandbox(&self.container_bin, &request).await?;
        {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            warm_sandboxes.insert(
                request.sandbox_id.clone(),
                WarmSandboxEntry {
                    name: name.clone(),
                    request: request.clone(),
                    last_used_at: Instant::now(),
                    owned: true,
                },
            );
        }

        Ok(Arc::new(WarmSandboxHandle {
            id: format!("warm:{}", request.sandbox_id.as_str()),
            cli: self.cli,
            container_bin: self.container_bin.clone(),
            request,
            warm_sandboxes: Arc::clone(&self.warm_sandboxes),
        }))
    }
}

struct BorrowedDockerSandboxHandle {
    id: String,
    container_bin: PathBuf,
    container_id: String,
    spec: SandboxSpec,
}

#[async_trait]
impl ManagedSandboxHandle for BorrowedDockerSandboxHandle {
    fn id(&self) -> &str {
        &self.id
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput> {
        inspect_running_docker_container(&self.container_bin, &self.container_id).await?;
        exec_warm(&self.container_bin, &self.container_id, &self.spec, command).await
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<crate::SandboxProcessParts> {
        inspect_running_docker_container(&self.container_bin, &self.container_id).await?;
        start_warm_process(&self.container_bin, &self.container_id, &self.spec, command).await
    }

    fn supports_tcp(&self) -> bool {
        true
    }

    async fn connect_tcp(&self, port: u16) -> Result<Option<BoxSandboxTcpStream>> {
        inspect_running_docker_container(&self.container_bin, &self.container_id).await?;
        docker_exec_tunnel(&self.container_bin, &self.container_id, port)
            .await
            .map(Some)
    }

    async fn stop(&self) -> Result<()> {
        bail!("borrowed Docker containers must be detached, not stopped")
    }

    async fn detach(&self) -> Result<SandboxAttachment> {
        Ok(SandboxAttachment::DockerContainer {
            container_id: self.container_id.clone(),
        })
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "borrowed Docker containers cannot be snapshotted".into(),
        }
        .into())
    }
}

struct OneShotSandboxHandle {
    id: String,
    container_bin: PathBuf,
    request: SandboxRequest,
}

#[async_trait]
impl ManagedSandboxHandle for OneShotSandboxHandle {
    fn id(&self) -> &str {
        &self.id
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput> {
        exec_one_shot(
            &self.container_bin,
            &self.request,
            network_name_for_policy(&self.request.policy.networking),
            command,
        )
        .await
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<crate::SandboxProcessParts> {
        start_one_shot_process(
            &self.container_bin,
            &self.request,
            network_name_for_policy(&self.request.policy.networking),
            command,
        )
        .await
    }

    async fn stop(&self) -> Result<()> {
        Ok(())
    }

    async fn detach(&self) -> Result<SandboxAttachment> {
        bail!("one-shot sandboxes cannot be detached")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "snapshot is not supported for one-shot sandboxes (set a positive idle_ttl to enable warm sandbox + snapshotting)".into(),
        }
        .into())
    }
}

struct WarmSandboxHandle {
    id: String,
    cli: ContainerCliFlavor,
    container_bin: PathBuf,
    request: SandboxRequest,
    warm_sandboxes: Arc<Mutex<HashMap<SandboxId, WarmSandboxEntry>>>,
}

impl WarmSandboxHandle {
    async fn ready(&self) -> Result<String> {
        let name = ensure_warm_sandbox_ready(
            &self.container_bin,
            self.cli,
            &self.request,
            &self.warm_sandboxes,
        )
        .await?;
        touch_warm_sandbox(&self.warm_sandboxes, self.request.sandbox_id.as_str()).await;
        Ok(name)
    }
}

#[async_trait]
impl ManagedSandboxHandle for WarmSandboxHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn effective_image(&self) -> Option<String> {
        Some(self.request.spec.image.clone())
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput> {
        let name = self.ready().await?;
        let output = exec_warm(&self.container_bin, &name, &self.request.spec, command).await;
        touch_warm_sandbox(&self.warm_sandboxes, self.request.sandbox_id.as_str()).await;
        output
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<crate::SandboxProcessParts> {
        let name = self.ready().await?;
        start_warm_process(&self.container_bin, &name, &self.request.spec, command).await
    }

    fn supports_tcp(&self) -> bool {
        self.cli == ContainerCliFlavor::Docker
    }

    async fn connect_tcp(&self, port: u16) -> Result<Option<BoxSandboxTcpStream>> {
        if self.cli != ContainerCliFlavor::Docker {
            return Ok(None);
        }
        let name = self.ready().await?;
        docker_exec_tunnel(&self.container_bin, &name, port)
            .await
            .map(Some)
    }

    async fn stop(&self) -> Result<()> {
        let removed = {
            let mut warm_sandboxes = self.warm_sandboxes.lock().await;
            warm_sandboxes.remove(self.request.sandbox_id.as_str())
        };

        if let Some(entry) = removed
            && entry.owned
        {
            cleanup_named_container(&self.container_bin, self.cli, &entry.name).await
        } else {
            Ok(())
        }
    }

    async fn detach(&self) -> Result<SandboxAttachment> {
        if self.cli != ContainerCliFlavor::Docker {
            bail!("detaching an Exo-created sandbox is only supported by Docker");
        }
        let name = ensure_warm_sandbox_ready(
            &self.container_bin,
            self.cli,
            &self.request,
            &self.warm_sandboxes,
        )
        .await?;
        let container_id = inspect_running_docker_container(&self.container_bin, &name).await?;
        let mut warm_sandboxes = self.warm_sandboxes.lock().await;
        let entry = warm_sandboxes
            .get_mut(self.request.sandbox_id.as_str())
            .ok_or_else(|| anyhow!("warm sandbox disappeared while detaching"))?;
        entry.owned = false;
        Ok(SandboxAttachment::DockerContainer { container_id })
    }

    async fn snapshot(&self, kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        self.capture_snapshot(kind)
            .await
            .map_err(crate::SandboxError::from)
    }
}

impl WarmSandboxHandle {
    async fn capture_snapshot(&self, kind: crate::SnapshotKind) -> Result<SnapshotPayload> {
        ensure!(
            kind == crate::SnapshotKind::Filesystem,
            "container backend does not support full execution snapshots"
        );
        ensure!(
            self.request
                .spec
                .durable_file_systems
                .iter()
                .all(|filesystem| { filesystem.mode == crate::FileSystemMountMode::ReadOnly })
                && self
                    .request
                    .spec
                    .mounts
                    .iter()
                    .all(|mount| mount.access == SandboxMountAccess::ReadOnly),
            "Docker filesystem snapshots cannot capture writable mounted volumes"
        );
        match self.cli {
            ContainerCliFlavor::Docker => {
                let name = ensure_warm_sandbox_ready(
                    &self.container_bin,
                    self.cli,
                    &self.request,
                    &self.warm_sandboxes,
                )
                .await?;
                touch_warm_sandbox(&self.warm_sandboxes, self.request.sandbox_id.as_str()).await;
                docker_snapshot_container(&self.container_bin, &name).await
            }
            // The Apple `container` CLI exposes `container image save` and a
            // `container commit`-style flow on its roadmap but neither is in
            // the released versions we target today. When it lands, the path
            // will mirror docker_snapshot_container: produce a single tarball
            // and tag it with a new SnapshotFormat. Until then, fail explicitly so callers
            // know to choose Docker for snapshot-using flows.
            ContainerCliFlavor::AppleContainer => bail!(
                "snapshot is not yet implemented for the apple-container backend; \
                 use --sandbox docker for snapshot-using flows"
            ),
        }
    }
}

#[derive(Debug, Default)]
pub struct LocalProcessSandboxBackend;

impl LocalProcessSandboxBackend {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ManagedSandboxBackend for LocalProcessSandboxBackend {
    fn is_local(&self) -> bool {
        true
    }

    fn capabilities(&self) -> SandboxBackendCapabilities {
        SandboxBackendCapabilities {
            durable_file_systems: false,
            default_workdir: None,
            networking_always_enabled: true,
        }
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        &[]
    }

    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        (|| -> Result<()> {
            request.policy.validate_basic("local process")?;
            ensure!(
                request.policy.networking == SandboxNetworkPolicy::Unrestricted,
                "local process does not support policy.networking.disabled"
            );
            if !request.spec.durable_file_systems.is_empty() {
                bail!("local-process sandbox backend does not support durable file systems");
            }
            Ok(())
        })()?;
        Ok(Arc::new(LocalProcessSandboxHandle {
            id: format!("local:{}", request.sandbox_id.as_str()),
            request,
        }))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("local-process sandbox backend does not support attachments")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "local-process sandbox backend does not support suspension".into(),
        }
        .into())
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Err(crate::SandboxFailure::InvalidRequest {
            message: "restore-from-snapshot is not supported by the local-process sandbox backend"
                .into(),
        }
        .into())
    }

    async fn terminate(&self, _request: SandboxRequest) -> Result<()> {
        // Nothing to destroy, as this is local.
        Ok(())
    }
}

struct LocalProcessSandboxHandle {
    id: String,
    request: SandboxRequest,
}

#[async_trait]
impl ManagedSandboxHandle for LocalProcessSandboxHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn supports_tcp(&self) -> bool {
        true
    }

    async fn connect_tcp(&self, port: u16) -> Result<Option<BoxSandboxTcpStream>> {
        let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .with_context(|| format!("connecting to local process port {port}"))?;
        Ok(Some(Box::pin(stream)))
    }

    async fn exec(&self, command: &SandboxCommand) -> Result<SandboxCommandOutput> {
        if command.argv.is_empty() {
            bail!("sandbox command requires at least one argv entry");
        }
        let cwd = command
            .cwd
            .clone()
            .unwrap_or_else(|| self.request.spec.default_workdir.clone());
        let mut process = Command::new(&command.argv[0]);
        process.args(&command.argv[1..]);
        process.envs(&command.env);
        if let Some(workdir) = resolve_local_workdir(&self.request.spec, &cwd) {
            process.current_dir(workdir);
        }
        process.kill_on_drop(true);
        run_command(process, command, cwd).await
    }

    async fn start_process(&self, command: &SandboxCommand) -> Result<crate::SandboxProcessParts> {
        if command.argv.is_empty() {
            bail!("sandbox command requires at least one argv entry");
        }
        let cwd = command
            .cwd
            .clone()
            .unwrap_or_else(|| self.request.spec.default_workdir.clone());
        let mut process = Command::new(&command.argv[0]);
        process.args(&command.argv[1..]);
        process.envs(&command.env);
        if let Some(workdir) = resolve_local_workdir(&self.request.spec, &cwd) {
            process.current_dir(workdir);
        }
        process.kill_on_drop(true);
        spawn_sandbox_process(process, command, ProcessTermination::Local).await
    }

    async fn stop(&self) -> Result<()> {
        Ok(())
    }

    async fn detach(&self) -> Result<SandboxAttachment> {
        bail!("local-process sandboxes cannot be detached")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        // The local-process backend runs commands directly on the host; there
        // is no container filesystem to capture. A meaningful implementation
        // would tar up the writable mounts, but the semantics differ enough
        // from container snapshots (no isolated filesystem, no rollback of
        // host-side state) that we don't pretend to support it.
        Err(anyhow!("snapshot is not supported by the local-process sandbox backend").into())
    }
}

fn resolve_local_workdir(spec: &SandboxSpec, cwd: &str) -> Option<PathBuf> {
    let cwd_path = PathBuf::from(cwd);
    if cwd_path.is_absolute() {
        if let Some(mount) = spec.mounts.iter().find(|mount| mount.guest_path == cwd) {
            return Some(mount.host_path.clone());
        }
        return cwd_path.exists().then_some(cwd_path);
    }

    spec.mounts
        .iter()
        .find(|mount| mount.guest_path == cwd)
        .map(|mount| mount.host_path.clone())
}

fn materialize_durable_file_systems(
    sandbox_id: &str,
    file_systems: &[DurableFileSystem],
    configured_root: Option<&Path>,
) -> Result<Vec<SandboxMount>> {
    if file_systems.is_empty() {
        return Ok(Vec::new());
    }
    let root = durable_file_system_root(configured_root)?;
    file_systems
        .iter()
        .map(|file_system| {
            let host_path = root.join(stable_fnv1a_hex(&format!(
                "{}\n{}",
                sandbox_id, file_system.name
            )));
            std::fs::create_dir_all(&host_path).with_context(|| {
                format!(
                    "creating durable file system {} at {}",
                    file_system.name,
                    host_path.display()
                )
            })?;
            let host_path = std::fs::canonicalize(&host_path).with_context(|| {
                format!(
                    "canonicalizing durable file system {} at {}",
                    file_system.name,
                    host_path.display()
                )
            })?;
            Ok(SandboxMount {
                host_path,
                guest_path: file_system.mount_path.clone(),
                access: match file_system.mode {
                    crate::FileSystemMountMode::ReadOnly => SandboxMountAccess::ReadOnly,
                    crate::FileSystemMountMode::ReadWrite => SandboxMountAccess::ReadWrite,
                },
                internal: true,
            })
        })
        .collect()
}

fn validate_durable_file_system_mounts(
    mounts: &[SandboxMount],
    file_systems: &[DurableFileSystem],
) -> Result<()> {
    validate_durable_file_systems(file_systems)?;
    for mount in mounts {
        for file_system in file_systems {
            if mount.guest_path == file_system.mount_path {
                bail!(
                    "sandbox mount path is used by both a host mount and durable file system: {}",
                    file_system.mount_path
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_durable_file_systems(file_systems: &[DurableFileSystem]) -> Result<()> {
    for (index, file_system) in file_systems.iter().enumerate() {
        if file_system.size_bytes.is_some() {
            bail!("durable file system size overrides require Firecracker");
        }
        if file_system.name.trim().is_empty() {
            bail!("durable file system name must not be empty");
        }
        if file_system.name.contains('/') || file_system.name.contains('\0') {
            bail!(
                "durable file system name must not contain path separators or NUL bytes: {}",
                file_system.name
            );
        }
        if !file_system.mount_path.starts_with('/') {
            bail!(
                "durable file system mount path must be absolute: {}",
                file_system.mount_path
            );
        }
        if file_system.mount_path.trim() == "/" {
            bail!("durable file system mount path must not be /");
        }
        for prior in &file_systems[..index] {
            if prior.name == file_system.name {
                bail!("duplicate durable file system name: {}", file_system.name);
            }
            if prior.mount_path == file_system.mount_path {
                bail!(
                    "duplicate durable file system mount path: {}",
                    file_system.mount_path
                );
            }
        }
    }
    Ok(())
}

fn durable_file_system_root(configured_root: Option<&Path>) -> Result<PathBuf> {
    if let Some(value) = std::env::var_os(DURABLE_FILE_SYSTEM_ROOT_ENV) {
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Ok(path);
        }
    }
    if let Some(root) = configured_root {
        return Ok(root.to_path_buf());
    }
    bail!("durable file system root must be configured on the sandbox backend")
}

pub(crate) fn stable_fnv1a_hex(input: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

async fn touch_warm_sandbox(
    warm_sandboxes: &Arc<Mutex<HashMap<SandboxId, WarmSandboxEntry>>>,
    sandbox_id: &str,
) {
    let mut warm_sandboxes = warm_sandboxes.lock().await;
    if let Some(entry) = warm_sandboxes.get_mut(sandbox_id) {
        entry.last_used_at = Instant::now();
    }
}

async fn create_named_warm_sandbox(
    container_bin: &Path,
    request: &SandboxRequest,
    name: &str,
) -> Result<()> {
    let mut process = Command::new(container_bin);
    process
        .arg("run")
        .arg("--detach")
        .arg("--name")
        .arg(name)
        .arg("--label")
        .arg(format!(
            "{WARM_SANDBOX_KEY_LABEL}={}",
            request.sandbox_id.as_str()
        ))
        .arg("--label")
        .arg(format!(
            "{WARM_SANDBOX_SPEC_HASH_LABEL}={}",
            sandbox_spec_hash(&request.spec)
        ))
        .arg("--label")
        .arg(format!(
            "{WARM_SANDBOX_NETWORK_LABEL}={}",
            request.policy.networking_enabled()
        ))
        .arg("--label")
        .arg(format!(
            "{WARM_SANDBOX_OWNER_PID_LABEL}={}",
            std::process::id()
        ))
        .arg("--workdir")
        .arg(&request.spec.default_workdir);

    configure_network_args(
        &mut process,
        &request.policy.networking,
        Some(DEFAULT_ENABLED_NETWORK_NAME),
    );
    configure_resource_args(&mut process, request.spec.resources);
    configure_mount_args(&mut process, &request.spec.mounts);

    process.arg(&request.spec.image);
    process.args(WARM_SANDBOX_KEEPALIVE_ARGV);
    process.kill_on_drop(true);

    let output = process.output().await?;
    if !output.status.success() {
        let stderr = render_command_error(&output.stderr);
        return Err(anyhow!("failed to start warm sandbox {}: {}", name, stderr));
    }

    Ok(())
}

async fn create_unique_warm_sandbox(
    container_bin: &Path,
    request: &SandboxRequest,
) -> Result<String> {
    for _ in 0..4 {
        let name = new_warm_container_name(request.sandbox_id.as_str());
        match create_named_warm_sandbox(container_bin, request, &name).await {
            Ok(()) => return Ok(name),
            Err(err) if is_already_exists_error(&err.to_string()) => continue,
            Err(err) => return Err(err),
        }
    }

    Err(anyhow!(
        "failed to allocate a unique warm sandbox name for {}",
        request.sandbox_id.as_str()
    ))
}

async fn find_running_warm_sandbox(
    container_bin: &Path,
    cli: ContainerCliFlavor,
    request: &SandboxRequest,
) -> Result<Option<String>> {
    match cli {
        ContainerCliFlavor::AppleContainer => {
            find_running_apple_container_warm_sandbox(container_bin, request).await
        }
        ContainerCliFlavor::Docker => {
            find_running_docker_warm_sandbox(container_bin, request).await
        }
    }
}

/// Every container labelled for `sandbox_id`, running or not, so termination also
/// clears records left behind by an earlier process.
async fn find_sandbox_containers_for_id(
    container_bin: &Path,
    cli: ContainerCliFlavor,
    sandbox_id: &str,
) -> Result<Vec<String>> {
    match cli {
        ContainerCliFlavor::AppleContainer => {
            let output = run_container_admin_command(
                container_bin,
                WARM_SANDBOX_CLEANUP_TIMEOUT,
                ["list", "--format", "json"],
            )
            .await?;
            if !output.status.success() {
                return Err(anyhow!(
                    "failed to list sandboxes: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let containers: Vec<ContainerListItem> = serde_json::from_slice(&output.stdout)?;
            Ok(containers
                .into_iter()
                .filter(|container| {
                    container
                        .configuration
                        .labels
                        .get(WARM_SANDBOX_KEY_LABEL)
                        .is_some_and(|value| value == &sandbox_id.to_string())
                })
                .map(|container| container.configuration.id)
                .collect())
        }
        ContainerCliFlavor::Docker => {
            let id_filter = format!("label={WARM_SANDBOX_KEY_LABEL}={sandbox_id}");
            let output = run_container_admin_command(
                container_bin,
                WARM_SANDBOX_CLEANUP_TIMEOUT,
                [
                    "ps",
                    "-a",
                    "--no-trunc",
                    "--filter",
                    id_filter.as_str(),
                    "--format",
                    "{{json .}}",
                ],
            )
            .await?;
            if !output.status.success() {
                return Err(anyhow!(
                    "failed to list sandboxes: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Ok(parse_docker_ps_items(&output.stdout)?
                .into_iter()
                .map(|item| item.id)
                .collect())
        }
    }
}

async fn find_running_apple_container_warm_sandbox(
    container_bin: &Path,
    request: &SandboxRequest,
) -> Result<Option<String>> {
    let output = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        ["list", "--format", "json"],
    )
    .await?;
    if !output.status.success() {
        return Err(anyhow!(
            "failed to list warm sandboxes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let spec_hash = sandbox_spec_hash(&request.spec);
    let containers: Vec<ContainerListItem> = serde_json::from_slice(&output.stdout)?;
    Ok(containers.into_iter().find_map(|container| {
        if !container.state().is_some_and(is_running_container_status) {
            return None;
        }
        let labels = &container.configuration.labels;
        let key_matches = labels
            .get(WARM_SANDBOX_KEY_LABEL)
            .is_some_and(|value| value == request.sandbox_id.as_str());
        let spec_matches = labels
            .get(WARM_SANDBOX_SPEC_HASH_LABEL)
            .is_some_and(|value| value == &spec_hash);
        let network_matches = labels
            .get(WARM_SANDBOX_NETWORK_LABEL)
            .is_some_and(|value| value == &request.policy.networking_enabled().to_string());
        (key_matches && spec_matches && network_matches).then_some(container.configuration.id)
    }))
}

async fn find_running_docker_warm_sandbox(
    container_bin: &Path,
    request: &SandboxRequest,
) -> Result<Option<String>> {
    let spec_hash = sandbox_spec_hash(&request.spec);
    let key_filter = format!(
        "label={WARM_SANDBOX_KEY_LABEL}={}",
        request.sandbox_id.as_str()
    );
    let spec_filter = format!("label={WARM_SANDBOX_SPEC_HASH_LABEL}={spec_hash}");
    let network_filter = format!(
        "label={WARM_SANDBOX_NETWORK_LABEL}={}",
        request.policy.networking_enabled()
    );
    let output = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        [
            "ps",
            "--filter",
            key_filter.as_str(),
            "--filter",
            spec_filter.as_str(),
            "--filter",
            network_filter.as_str(),
            "--filter",
            "status=running",
            "--format",
            "{{json .}}",
        ],
    )
    .await?;
    if !output.status.success() {
        return Err(anyhow!(
            "failed to list warm sandboxes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(parse_docker_ps_items(&output.stdout)?
        .into_iter()
        .find_map(|item| {
            item.names
                .into_vec()
                .into_iter()
                .find(|name| !name.is_empty())
        }))
}

async fn ensure_warm_sandbox_ready(
    container_bin: &Path,
    cli: ContainerCliFlavor,
    request: &SandboxRequest,
    warm_sandboxes: &Arc<Mutex<HashMap<SandboxId, WarmSandboxEntry>>>,
) -> Result<String> {
    let healthcheck = SandboxCommand {
        argv: vec!["/bin/true".to_string()],
        env: HashMap::new(),
        display_argv: Some(vec!["/bin/true".to_string()]),
        cwd: None,
        timeout: Some(WARM_SANDBOX_HEALTHCHECK_TIMEOUT),
    };

    let mut warm_sandboxes = warm_sandboxes.lock().await;
    let (current_name, current_owned) = match warm_sandboxes.get_mut(request.sandbox_id.as_str()) {
        Some(entry)
            if entry.request.spec == request.spec && entry.request.policy == request.policy =>
        {
            entry.last_used_at = Instant::now();
            (entry.name.clone(), entry.owned)
        }
        Some(_) => {
            let stale = warm_sandboxes
                .remove(request.sandbox_id.as_str())
                .expect("entry disappeared while locked");
            if stale.owned {
                schedule_cleanup_named_container(container_bin.to_path_buf(), cli, stale.name);
            }
            let (name, owned) = match find_running_warm_sandbox(container_bin, cli, request).await?
            {
                Some(name) => (name, false),
                None => (
                    create_unique_warm_sandbox(container_bin, request).await?,
                    true,
                ),
            };
            warm_sandboxes.insert(
                request.sandbox_id.clone(),
                WarmSandboxEntry {
                    name: name.clone(),
                    request: request.clone(),
                    last_used_at: Instant::now(),
                    owned,
                },
            );
            return Ok(name);
        }
        None => {
            let (name, owned) = match find_running_warm_sandbox(container_bin, cli, request).await?
            {
                Some(name) => (name, false),
                None => (
                    create_unique_warm_sandbox(container_bin, request).await?,
                    true,
                ),
            };
            warm_sandboxes.insert(
                request.sandbox_id.clone(),
                WarmSandboxEntry {
                    name: name.clone(),
                    request: request.clone(),
                    last_used_at: Instant::now(),
                    owned,
                },
            );
            return Ok(name);
        }
    };

    let healthy = matches!(
        exec_warm(container_bin, &current_name, &request.spec, &healthcheck).await,
        Ok(output) if output.ok
    );
    if healthy {
        return Ok(current_name);
    }

    let (replacement_name, owned) =
        match find_running_warm_sandbox(container_bin, cli, request).await? {
            Some(name) => (name, false),
            None => (
                create_unique_warm_sandbox(container_bin, request).await?,
                true,
            ),
        };
    warm_sandboxes.insert(
        request.sandbox_id.clone(),
        WarmSandboxEntry {
            name: replacement_name.clone(),
            request: request.clone(),
            last_used_at: Instant::now(),
            owned,
        },
    );
    drop(warm_sandboxes);
    if current_owned {
        schedule_cleanup_named_container(container_bin.to_path_buf(), cli, current_name);
    }
    Ok(replacement_name)
}

async fn exec_one_shot(
    container_bin: &Path,
    request: &SandboxRequest,
    network_name: Option<&'static str>,
    command: &SandboxCommand,
) -> Result<SandboxCommandOutput> {
    let spec = &request.spec;
    if command.argv.is_empty() {
        bail!("sandbox command requires at least one argv entry");
    }

    let cwd = command
        .cwd
        .clone()
        .unwrap_or_else(|| spec.default_workdir.clone());

    let mut process = Command::new(container_bin);
    process.arg("run").arg("--rm").arg("--workdir").arg(&cwd);
    configure_network_args(&mut process, &request.policy.networking, network_name);
    configure_resource_args(&mut process, spec.resources);
    configure_mount_args(&mut process, &spec.mounts);
    configure_env_args(&mut process, &command.env);
    process.arg(&spec.image);
    process.args(&command.argv);
    process.kill_on_drop(true);

    run_command(process, command, cwd).await
}

async fn start_one_shot_process(
    container_bin: &Path,
    request: &SandboxRequest,
    network_name: Option<&'static str>,
    command: &SandboxCommand,
) -> Result<crate::SandboxProcessParts> {
    let spec = &request.spec;
    if command.argv.is_empty() {
        bail!("sandbox command requires at least one argv entry");
    }

    let cwd = command
        .cwd
        .clone()
        .unwrap_or_else(|| spec.default_workdir.clone());

    let mut process = Command::new(container_bin);
    process
        .arg("run")
        .arg("--rm")
        .arg("--interactive")
        .arg("--workdir")
        .arg(&cwd);
    configure_network_args(&mut process, &request.policy.networking, network_name);
    configure_resource_args(&mut process, spec.resources);
    configure_mount_args(&mut process, &spec.mounts);
    configure_env_args(&mut process, &command.env);
    process.arg(&spec.image);
    process.args(&command.argv);
    process.kill_on_drop(true);

    spawn_sandbox_process(process, command, ProcessTermination::Unsupported).await
}

async fn exec_warm(
    container_bin: &Path,
    name: &str,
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

    let mut process = Command::new(container_bin);
    process.arg("exec");
    if !cwd.is_empty() {
        process.arg("--workdir").arg(&cwd);
    }
    configure_env_args(&mut process, &command.env);
    process.arg(name);
    process.args(&command.argv);
    process.kill_on_drop(true);

    run_command(process, command, cwd).await
}

async fn start_warm_process(
    container_bin: &Path,
    name: &str,
    spec: &SandboxSpec,
    command: &SandboxCommand,
) -> Result<crate::SandboxProcessParts> {
    if command.argv.is_empty() {
        bail!("sandbox command requires at least one argv entry");
    }

    let cwd = command
        .cwd
        .clone()
        .unwrap_or_else(|| spec.default_workdir.clone());

    let mut process = Command::new(container_bin);
    process.arg("exec").arg("--interactive");
    if !cwd.is_empty() {
        process.arg("--workdir").arg(&cwd);
    }
    configure_env_args(&mut process, &command.env);
    process.arg(name);
    process.args(&command.argv);
    process.kill_on_drop(true);

    spawn_sandbox_process(process, command, ProcessTermination::Unsupported).await
}

// Relays a guest TCP port over the stdio of a `node` process inside the
// container, so the image must provide `node`. Connection failures surface as
// end of stream, which callers handshaking over the stream already retry.
const TCP_TUNNEL_SCRIPT: &str = r#"
const net = require("node:net");
const socket = net.connect({ host: "127.0.0.1", port: Number(process.argv[1]) });
socket.on("connect", () => {
  process.stdin.pipe(socket);
  socket.pipe(process.stdout, { end: false });
});
socket.on("close", () => process.stdout.write("", () => process.exit(0)));
socket.on("error", (error) => {
  process.stderr.write(`${error.message}\n`);
  process.exit(1);
});
"#;

async fn docker_exec_tunnel(
    container_bin: &Path,
    container: &str,
    port: u16,
) -> Result<BoxSandboxTcpStream> {
    let mut command = Command::new(container_bin);
    command.args([
        "exec",
        "--interactive",
        container,
        "node",
        "-e",
        TCP_TUNNEL_SCRIPT,
        &port.to_string(),
    ]);
    spawn_tunnel(command).await
}

async fn spawn_tunnel(mut command: Command) -> Result<BoxSandboxTcpStream> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn().context("starting sandbox TCP tunnel")?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("sandbox TCP tunnel did not expose stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("sandbox TCP tunnel did not expose stdout"))?;
    Ok(Box::pin(ChildTunnel {
        _child: child,
        stdout,
        stdin,
    }))
}

struct ChildTunnel {
    _child: Child,
    stdout: ChildStdout,
    stdin: ChildStdin,
}

impl AsyncRead for ChildTunnel {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildTunnel {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

pub(crate) async fn run_command(
    mut process: Command,
    command: &SandboxCommand,
    cwd: String,
) -> Result<SandboxCommandOutput> {
    let output = match command.timeout {
        Some(timeout) => match time::timeout(timeout, process.output()).await {
            Ok(output) => output?,
            Err(_) => {
                return Err(anyhow!(
                    "sandbox command timed out after {}s: {}",
                    timeout.as_secs(),
                    command
                        .display_argv
                        .as_ref()
                        .unwrap_or(&command.argv)
                        .join(" ")
                ));
            }
        },
        None => process.output().await?,
    };

    Ok(SandboxCommandOutput {
        ok: output.status.success(),
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        command: command
            .display_argv
            .clone()
            .unwrap_or_else(|| command.argv.clone()),
        cwd,
    })
}

pub(crate) enum ProcessTermination {
    Local,
    Unsupported,
}

pub(crate) async fn spawn_sandbox_process(
    mut process: Command,
    command: &SandboxCommand,
    termination: ProcessTermination,
) -> Result<crate::SandboxProcessParts> {
    process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if matches!(termination, ProcessTermination::Local) {
        process.process_group(0);
    }
    let mut child = process.spawn().with_context(|| {
        format!(
            "failed to start sandbox command: {}",
            command
                .display_argv
                .as_ref()
                .unwrap_or(&command.argv)
                .join(" ")
        )
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("sandbox process did not expose stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("sandbox process did not expose stderr"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("sandbox process did not expose stdin"))?;

    if matches!(termination, ProcessTermination::Unsupported) {
        return Ok(crate::SandboxProcessParts {
            stdout: Box::pin(stdout.compat()),
            stderr: Box::pin(stderr.compat()),
            stdin: Box::pin(stdin.compat_write()),
            wait: wait_for_child(child),
            control: None,
        });
    }
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let mut child = LocalChild::new(child);
    #[cfg(unix)]
    let process_group = child.process_group.clone();
    let wait = async move {
        let status = tokio::select! {
            biased;
            status = child.wait() => status?,
            () = stopped.cancelled() => {
                if let Err(error) = child.kill() {
                    tracing::warn!(%error, "failed to kill local sandbox process group");
                }
                child.wait().await?
            }
        };
        Ok(process_exit_code(status))
    }
    .map(|result: std::io::Result<i32>| result.map_err(Arc::new))
    .boxed()
    .shared();
    Ok(crate::SandboxProcessParts {
        stdout: Box::pin(stdout.compat()),
        stderr: Box::pin(stderr.compat()),
        stdin: Box::pin(stdin.compat_write()),
        wait: Box::pin({
            let wait = wait.clone();
            async move { wait.await.map_err(anyhow::Error::new) }
        }),
        control: Some(Arc::new(ChildProcessControl {
            stop,
            wait,
            #[cfg(unix)]
            process_group,
            termination: Mutex::new(()),
        })),
    })
}

struct LocalChild {
    child: Child,
    #[cfg(unix)]
    process_group: Option<Arc<LocalProcessGroup>>,
}

impl LocalChild {
    fn new(child: Child) -> Self {
        Self {
            #[cfg(unix)]
            process_group: child.id().map(|pid| {
                Arc::new(LocalProcessGroup {
                    pid,
                    gone: std::sync::Mutex::new(false),
                })
            }),
            child,
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        #[cfg(unix)]
        if let Some(group) = &self.process_group
            && let Err(error) = group.signal(0)
        {
            tracing::warn!(%error, "failed to probe exited local sandbox process group");
        }
        Ok(status)
    }

    fn kill(&mut self) -> std::io::Result<()> {
        #[cfg(unix)]
        if let Some(group) = &self.process_group {
            return group.signal(libc::SIGKILL).map(|_| ());
        }
        self.child.start_kill()
    }
}

impl Drop for LocalChild {
    fn drop(&mut self) {
        if self.child.id().is_none() {
            return;
        }
        if let Err(error) = self.kill() {
            tracing::warn!(%error, "failed to kill local sandbox process group");
        }
    }
}

struct ChildProcessControl {
    stop: CancellationToken,
    wait: Shared<BoxFuture<'static, std::result::Result<i32, Arc<std::io::Error>>>>,
    #[cfg(unix)]
    process_group: Option<Arc<LocalProcessGroup>>,
    termination: Mutex<()>,
}

#[async_trait]
impl crate::SandboxProcessControl for ChildProcessControl {
    async fn terminate(&self) -> Result<()> {
        time::timeout(Duration::from_secs(20), async {
            let _termination = self.termination.lock().await;
            #[cfg(unix)]
            if let Some(group) = &self.process_group
                && let Err(error) = group.signal(libc::SIGKILL)
            {
                tracing::warn!(%error, "failed to kill local sandbox process group");
            }
            self.stop.cancel();
            self.wait.clone().await.map_err(anyhow::Error::new)?;
            #[cfg(unix)]
            if let Some(group) = &self.process_group {
                while group.signal(0)? {
                    time::sleep(Duration::from_millis(10)).await;
                }
            }
            Ok(())
        })
        .await
        .context("waiting for local process group termination")?
    }
}

#[cfg(unix)]
struct LocalProcessGroup {
    pid: u32,
    gone: std::sync::Mutex<bool>,
}

#[cfg(unix)]
impl LocalProcessGroup {
    fn signal(&self, signal: i32) -> std::io::Result<bool> {
        let mut gone = self.gone.lock().unwrap();
        if *gone {
            return Ok(false);
        }
        let exists = signal_process_group(self.pid, signal)?;
        *gone = !exists;
        Ok(exists)
    }
}

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) -> std::io::Result<bool> {
    if unsafe { libc::kill(-(pid as i32), signal) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(false);
    }
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) {
        return Ok(true);
    }
    Err(error)
}

fn process_exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| -status.signal().unwrap_or(1))
    }
    #[cfg(not(unix))]
    status.code().unwrap_or(1)
}

fn wait_for_child(mut child: Child) -> BoxFuture<'static, Result<i32>> {
    Box::pin(async move { Ok(process_exit_code(child.wait().await?)) })
}

fn configure_network_args(
    process: &mut Command,
    policy: &SandboxNetworkPolicy,
    network_name: Option<&str>,
) {
    match policy {
        SandboxNetworkPolicy::Disabled | SandboxNetworkPolicy::Limited { .. } => {
            process.arg("--network").arg("none");
        }
        SandboxNetworkPolicy::Unrestricted => {
            if let Some(network_name) = network_name {
                process.arg("--network").arg(network_name);
            }
        }
    }
}

fn configure_resource_args(process: &mut Command, resources: Option<crate::SandboxResourceShape>) {
    if let Some(resources) = resources {
        process
            .arg("--cpus")
            .arg(resources.vcpu_count.to_string())
            .arg("--memory")
            .arg(format!("{}M", resources.memory_mib));
    }
}

fn configure_mount_args(process: &mut Command, mounts: &[SandboxMount]) {
    for mount in mounts {
        let mut volume = format!("{}:{}", mount.host_path.display(), mount.guest_path);
        if matches!(mount.access, SandboxMountAccess::ReadOnly) {
            volume.push_str(":ro");
        }
        process.arg("--volume").arg(volume);
    }
}

fn configure_env_args(process: &mut Command, env: &HashMap<String, String>) {
    for (key, value) in env {
        process.arg("--env").arg(format!("{key}={value}"));
    }
}

async fn cleanup_named_container(
    container_bin: &Path,
    cli: ContainerCliFlavor,
    name: &str,
) -> Result<()> {
    match cli {
        ContainerCliFlavor::AppleContainer => {
            kill_named_container_if_present(container_bin, name).await?;
            let delete = run_container_admin_command(
                container_bin,
                WARM_SANDBOX_CLEANUP_TIMEOUT,
                ["delete", name],
            )
            .await?;
            if !delete.status.success() {
                let stderr = String::from_utf8_lossy(&delete.stderr).trim().to_string();
                if !is_missing_container_error(&stderr) {
                    return Err(anyhow!(
                        "failed to delete warm sandbox {}: {}",
                        name,
                        stderr
                    ));
                }
            }
        }
        ContainerCliFlavor::Docker => {
            // `docker rm -f` is SIGKILL + remove in one shot. Avoids racing
            // the daemon's default 10s SIGTERM grace against our cleanup
            // timeout, which otherwise leaves Exited containers behind.
            let rm = run_container_admin_command(
                container_bin,
                WARM_SANDBOX_CLEANUP_TIMEOUT,
                ["rm", "-f", name],
            )
            .await?;
            if !rm.status.success() {
                let stderr = String::from_utf8_lossy(&rm.stderr).trim().to_string();
                if !is_missing_container_error(&stderr) {
                    return Err(anyhow!(
                        "failed to delete warm sandbox {}: {}",
                        name,
                        stderr
                    ));
                }
            }
        }
    }

    Ok(())
}

async fn kill_named_container_if_present(container_bin: &Path, name: &str) -> Result<()> {
    // Apple container kill waits for VM teardown; delete only removes its metadata.
    let kill = run_container_admin_command(
        container_bin,
        APPLE_CONTAINER_SHUTDOWN_TIMEOUT,
        ["kill", name],
    )
    .await?;
    if !kill.status.success() {
        let stderr = String::from_utf8_lossy(&kill.stderr).trim().to_string();
        if !is_missing_container_error(&stderr) && !is_container_not_running_error(&stderr) {
            return Err(anyhow!(
                "failed to kill warm sandbox {} ({}): {}",
                name,
                kill.status,
                stderr
            ));
        }
    }
    Ok(())
}

async fn reap_orphaned_warm_sandboxes(container_bin: &Path, cli: ContainerCliFlavor) -> Result<()> {
    match cli {
        ContainerCliFlavor::AppleContainer => {
            reap_orphaned_apple_warm_sandboxes(container_bin).await
        }
        ContainerCliFlavor::Docker => reap_orphaned_docker_warm_sandboxes(container_bin).await,
    }
}

async fn reap_orphaned_apple_warm_sandboxes(container_bin: &Path) -> Result<()> {
    let output = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        ["list", "--format", "json"],
    )
    .await?;
    if !output.status.success() {
        return Err(anyhow!(
            "failed to list warm sandboxes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let now = apple_absolute_time_now()?;
    let containers: Vec<ContainerListItem> = serde_json::from_slice(&output.stdout)?;
    for container in containers {
        if !container
            .configuration
            .labels
            .contains_key(WARM_SANDBOX_KEY_LABEL)
        {
            continue;
        }
        if let Some(owner_pid) = container
            .configuration
            .labels
            .get(WARM_SANDBOX_OWNER_PID_LABEL)
            && owner_pid_is_alive(owner_pid)
        {
            continue;
        }
        if !container.state().is_some_and(is_running_container_status) {
            continue;
        }
        let Some(started_date) = container.apple_absolute_started_date()? else {
            continue;
        };
        if now - started_date < ORPHANED_WARM_SANDBOX_MIN_AGE.as_secs_f64() {
            continue;
        }
        if let Err(error) = cleanup_named_container(
            container_bin,
            ContainerCliFlavor::AppleContainer,
            &container.configuration.id,
        )
        .await
        {
            tracing::warn!(
                container_id = %container.configuration.id,
                %error,
                "failed to clean up orphaned warm sandbox"
            );
        }
    }

    Ok(())
}

async fn reap_orphaned_docker_warm_sandboxes(container_bin: &Path) -> Result<()> {
    let output = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        [
            "ps",
            "-a",
            "--no-trunc",
            "--filter",
            "label=exo.sandbox.key",
            "--format",
            "{{json .}}",
        ],
    )
    .await?;
    if !output.status.success() {
        return Err(anyhow!(
            "failed to list warm sandboxes: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let ids = parse_docker_ps_items(&output.stdout)?
        .into_iter()
        .map(|item| item.id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(());
    }

    let mut inspect_args = Vec::with_capacity(ids.len() + 1);
    inspect_args.push("inspect".to_string());
    inspect_args.extend(ids);
    let inspect = run_container_admin_command(
        container_bin,
        WARM_SANDBOX_CLEANUP_TIMEOUT,
        inspect_args.iter().map(String::as_str),
    )
    .await?;
    if !inspect.status.success() {
        return Err(anyhow!(
            "failed to inspect warm sandboxes: {}",
            String::from_utf8_lossy(&inspect.stderr).trim()
        ));
    }

    let now = Utc::now();
    let min_age = chrono::Duration::from_std(ORPHANED_WARM_SANDBOX_MIN_AGE)
        .expect("orphaned warm sandbox age fits in chrono duration");
    let containers: Vec<DockerInspectItem> = serde_json::from_slice(&inspect.stdout)?;
    for container in containers {
        if !container.config.labels.contains_key(WARM_SANDBOX_KEY_LABEL) {
            continue;
        }
        if let Some(owner_pid) = container.config.labels.get(WARM_SANDBOX_OWNER_PID_LABEL)
            && owner_pid_is_alive(owner_pid)
        {
            continue;
        }
        if container.state.status.as_deref() != Some("running") {
            continue;
        }
        let Some(started_at) = container.state.started_at.as_deref() else {
            continue;
        };
        let started_at = parse_docker_timestamp(started_at)?;
        if now.signed_duration_since(started_at) < min_age {
            continue;
        }
        if let Err(error) =
            cleanup_named_container(container_bin, ContainerCliFlavor::Docker, &container.id).await
        {
            tracing::warn!(
                container_id = %container.id,
                %error,
                "failed to clean up orphaned warm sandbox"
            );
        }
    }

    Ok(())
}

fn apple_absolute_time_now() -> Result<f64> {
    let unix_now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(unix_now.as_secs_f64() - APPLE_ABSOLUTE_TIME_UNIX_OFFSET_SECONDS)
}

fn parse_docker_timestamp(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

pub(crate) fn owner_pid_is_alive(pid: &str) -> bool {
    if pid.parse::<u32>().is_err() {
        return false;
    }
    std::process::Command::new("ps")
        .arg("-p")
        .arg(pid)
        .arg("-o")
        .arg("pid=")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn schedule_cleanup_named_container(container_bin: PathBuf, cli: ContainerCliFlavor, name: String) {
    tokio::spawn(async move {
        if let Err(error) = cleanup_named_container(&container_bin, cli, &name).await {
            tracing::warn!(sandbox = %name, %error, "failed to clean up warm sandbox");
        }
    });
}

fn missing_container_cli_message(cli: ContainerCliFlavor, container_bin: &Path) -> String {
    match cli {
        ContainerCliFlavor::AppleContainer => format!(
            "apple-container sandbox backend requires the `{}` CLI; install Apple container CLI or use `--sandbox local-process`",
            container_bin.display()
        ),
        ContainerCliFlavor::Docker => format!(
            "docker sandbox backend requires the `{}` CLI; install Docker or use `--sandbox local-process`",
            container_bin.display()
        ),
    }
}

async fn run_container_admin_command<I, S>(
    container_bin: &Path,
    timeout: Duration,
    args: I,
) -> Result<std::process::Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect::<Vec<OsString>>();
    let display_args = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let mut command = Command::new(container_bin);
    command.args(&args).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    match time::timeout(timeout, command.output()).await {
        Ok(output) => Ok(output?),
        Err(_) => Err(anyhow!(
            "container {} timed out after {}s",
            display_args,
            timeout.as_secs()
        )),
    }
}

fn is_missing_container_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not found") || lower.contains("no such")
}

fn is_container_not_running_error(stderr: &str) -> bool {
    stderr
        .to_ascii_lowercase()
        .contains("container is not running")
}

fn is_running_container_status(status: &str) -> bool {
    status.eq_ignore_ascii_case("running")
}

fn is_already_exists_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("already exists")
}

fn render_command_error(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).trim().to_string()
}

fn network_name_for_policy(policy: &SandboxNetworkPolicy) -> Option<&'static str> {
    matches!(policy, SandboxNetworkPolicy::Unrestricted).then_some(DEFAULT_ENABLED_NETWORK_NAME)
}

fn new_warm_container_name(sandbox_id: &str) -> String {
    let mut hasher = DefaultHasher::new();
    sandbox_id.hash(&mut hasher);
    let hash = hasher.finish();
    let generation = Uuid::new_v4().simple().to_string();
    format!("exo-{hash:016x}-{}", &generation[..8])
}

/// Capture a docker container's filesystem state as a SnapshotPayload.
///
/// Pipeline:
///   docker commit -p <container>  exo-snap-<uuid>     // image from container fs
///   docker save exo-snap-<uuid>                       // tarball on stdout
///   docker image rm exo-snap-<uuid>                   // local image no longer needed
///
/// `commit -p` pauses the container during commit to ensure a consistent
/// filesystem capture (no half-written files).
async fn docker_snapshot_container(
    container_bin: &Path,
    container_name: &str,
) -> Result<SnapshotPayload> {
    let snap_tag = format!("exo-snap-{}", Uuid::new_v4().simple());

    let commit_output = Command::new(container_bin)
        .arg("commit")
        .arg("-p")
        .arg(container_name)
        .arg(&snap_tag)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("running `docker commit` for {container_name}"))?;
    if !commit_output.status.success() {
        bail!(
            "docker commit {container_name} {snap_tag} failed: {}",
            render_command_error(&commit_output.stderr)
        );
    }

    let save_output = Command::new(container_bin)
        .arg("save")
        .arg(&snap_tag)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("running `docker save {snap_tag}`"))?;
    if !save_output.status.success() {
        // Best-effort cleanup of the tag we just created.
        let _ = Command::new(container_bin)
            .arg("image")
            .arg("rm")
            .arg(&snap_tag)
            .kill_on_drop(true)
            .output()
            .await;
        bail!(
            "docker save {snap_tag} failed: {}",
            render_command_error(&save_output.stderr)
        );
    }
    let bytes = Bytes::from(save_output.stdout);

    // Remove the local image tag now that the bytes are captured — the
    // canonical store of the snapshot is exoharness, not the docker daemon.
    let rm_output = Command::new(container_bin)
        .arg("image")
        .arg("rm")
        .arg(&snap_tag)
        .kill_on_drop(true)
        .output()
        .await;
    if let Ok(output) = &rm_output
        && !output.status.success()
    {
        tracing::warn!(
            image_tag = %snap_tag,
            stderr = %render_command_error(&output.stderr),
            "failed to remove ephemeral snapshot image"
        );
    }

    Ok(SnapshotPayload {
        format: SnapshotFormat::DockerImageTar,
        bytes,
    })
}

/// Load a docker-save tarball back into the local docker daemon and return
/// the image reference docker assigned to it. The reference is what
/// subsequent `docker run` invocations use to start a container from this
/// snapshot's state.
async fn docker_load_image(container_bin: &Path, payload: &Bytes) -> Result<String> {
    use tokio::io::AsyncWriteExt;

    let mut child = Command::new(container_bin)
        .arg("load")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning `docker load`")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("docker load: failed to acquire stdin"))?;
    stdin
        .write_all(payload)
        .await
        .context("writing snapshot bytes to `docker load` stdin")?;
    stdin.shutdown().await.ok();
    drop(stdin);

    let output = child
        .wait_with_output()
        .await
        .context("waiting on `docker load`")?;
    if !output.status.success() {
        bail!(
            "docker load failed: {}",
            render_command_error(&output.stderr)
        );
    }

    // docker load prints lines like:
    //   Loaded image: <ref>
    //   Loaded image ID: sha256:<digest>
    // Prefer the named-tag line; fall back to image-ID.
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Loaded image: ") {
            return Ok(rest.trim().to_string());
        }
    }
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Loaded image ID: ") {
            return Ok(rest.trim().to_string());
        }
    }
    bail!("docker load completed but no image reference found in output: {stdout}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[cfg(unix)]
    struct GroupCleanup(i32);

    #[cfg(unix)]
    impl Drop for GroupCleanup {
        fn drop(&mut self) {
            if let Err(error) = signal_process_group(self.0 as u32, libc::SIGKILL) {
                tracing::warn!(%error, "failed to clean up test process group");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn normal_local_exit_retires_process_group() {
        time::timeout(Duration::from_secs(3), async {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 0"]).process_group(0);
            let mut child = LocalChild::new(command.spawn().unwrap());
            let group = Arc::clone(child.process_group.as_ref().unwrap());
            assert!(child.wait().await.unwrap().success());
            assert!(*group.gone.lock().unwrap());
            assert!(!group.signal(i32::MAX).unwrap());
        })
        .await
        .expect("normal local exit timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn zombie_only_local_group_is_retried_until_reaped() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let result = time::timeout(Duration::from_secs(3), async {
            loop {
                if unsafe { libc::kill(-(pid as i32), 0) } != 0 {
                    assert_eq!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EPERM)
                    );
                    break;
                }
                time::sleep(Duration::from_millis(1)).await;
            }
            assert!(signal_process_group(pid, 0).unwrap());
            assert!(signal_process_group(pid, libc::SIGKILL).unwrap());
        })
        .await;
        assert!(child.wait().unwrap().success());
        result.expect("child did not become a zombie");
        assert!(!signal_process_group(pid, 0).unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn collect_local_output_keeps_background_drain_grace() {
        use futures::{AsyncBufReadExt, io::BufReader};
        for limit in [None, Some(Duration::from_secs(4))] {
            let command = SandboxCommand {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '%s\\n' \"$$\"; sleep 600 & echo hi".into(),
                ],
                env: HashMap::new(),
                display_argv: None,
                cwd: None,
                timeout: None,
            };
            let mut child = Command::new(&command.argv[0]);
            child.args(&command.argv[1..]);
            let mut parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
                .await
                .unwrap();
            let mut stdout = BufReader::new(parts.stdout);
            let mut leader = String::new();
            stdout.read_line(&mut leader).await.unwrap();
            let _cleanup = GroupCleanup(leader.trim().parse().unwrap());
            parts.stdout = Box::pin(stdout);
            let started = Instant::now();
            let output = time::timeout(
                Duration::from_secs(3),
                crate::collect_process_output(parts, b"", limit, 1024),
            )
            .await
            .expect("collection ignored the output drain grace")
            .unwrap();
            assert_eq!(output.exit_code, 0);
            assert_eq!(output.stdout, b"hi\n");
            assert!(started.elapsed() < Duration::from_secs(3));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_local_stdout_preserves_sigpipe() {
        use futures::{AsyncBufReadExt, io::BufReader};
        let command = SandboxCommand {
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf '%s\\n' \"$$\"; exec yes".into(),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: None,
            timeout: None,
        };
        let mut child = Command::new(&command.argv[0]);
        child.args(&command.argv[1..]);
        let parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
            .await
            .unwrap();
        let mut stdout = BufReader::new(parts.stdout);
        let mut leader = String::new();
        stdout.read_line(&mut leader).await.unwrap();
        let _cleanup = GroupCleanup(leader.trim().parse().unwrap());
        drop(stdout);
        let exit = time::timeout(Duration::from_secs(3), parts.wait)
            .await
            .expect("yes survived dropping its stdout")
            .unwrap();
        assert_ne!(exit, 0);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn terminate_local_descendant_after_leader_exit() {
        use futures::{AsyncBufReadExt, AsyncReadExt, io::BufReader};
        tokio::time::timeout(Duration::from_secs(5), async {
            for stderr in [false, true] {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                drop(listener);
                let redirect = if stderr { "1>/dev/null" } else { "2>/dev/null" };
                let command = SandboxCommand {
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        format!(
                            "printf '%s\\n' \"$$\"; python3 -c 'import socket,sys,time; s=socket.socket(); s.bind((\"127.0.0.1\",{port})); s.listen(); print(\"ready\",file=sys.stderr if {stderr} else sys.stdout,flush=True); time.sleep(600)' {redirect} &",
                            stderr = if stderr { "True" } else { "False" },
                        ),
                    ],
                    env: HashMap::new(),
                    display_argv: None,
                    cwd: None,
                    timeout: None,
                };
                let mut child = Command::new(&command.argv[0]);
                child.args(&command.argv[1..]);
                let mut parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
                    .await
                    .unwrap();
                let mut stdout = BufReader::new(parts.stdout);
                let mut leader = String::new();
                stdout.read_line(&mut leader).await.unwrap();
                let leader = leader.trim().parse().unwrap();
                let _cleanup = GroupCleanup(leader);
                let mut ready = [0; 6];
                if stderr {
                    parts.stderr.read_exact(&mut ready).await.unwrap();
                } else {
                    stdout.read_exact(&mut ready).await.unwrap();
                }
                assert_eq!(&ready, b"ready\n");
                assert_eq!(parts.wait.await.unwrap(), 0);
                parts.control.unwrap().terminate().await.unwrap();
                assert!(!signal_process_group(leader as u32, 0).unwrap());
                let mut rest = Vec::new();
                stdout.read_to_end(&mut rest).await.unwrap();
                parts.stderr.read_to_end(&mut rest).await.unwrap();
                assert!(rest.is_empty());
                let _listener = std::net::TcpListener::bind(("127.0.0.1", port))
                    .expect("descendant listener survived termination");
            }
        })
        .await
        .expect("descendant termination timed out");
    }

    #[tokio::test]
    async fn normal_local_exit_preserves_descendant_output() {
        use futures::AsyncReadExt;
        tokio::time::timeout(Duration::from_secs(5), async {
            let command = SandboxCommand {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    "(sleep 0.3; printf late) & printf early".into(),
                ],
                env: HashMap::new(),
                display_argv: None,
                cwd: None,
                timeout: None,
            };
            let mut child = Command::new(&command.argv[0]);
            child.args(&command.argv[1..]);
            let mut parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
                .await
                .unwrap();
            assert_eq!(parts.wait.await.unwrap(), 0);
            let mut output = String::new();
            parts.stdout.read_to_string(&mut output).await.unwrap();
            assert_eq!(output, "earlylate");
        })
        .await
        .expect("normal process completion timed out");
    }

    #[tokio::test]
    async fn terminate_local_process_survives_dropped_waiter() {
        use futures::AsyncReadExt;
        tokio::time::timeout(Duration::from_secs(5), async {
            for drop_wait in [false, true] {
                let command = SandboxCommand {
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        "printf ready; exec sleep 600".into(),
                    ],
                    env: HashMap::new(),
                    display_argv: None,
                    cwd: None,
                    timeout: None,
                };
                let mut child = Command::new(&command.argv[0]);
                child.args(&command.argv[1..]);
                let mut parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
                    .await
                    .unwrap();
                let mut ready = [0; 5];
                parts.stdout.read_exact(&mut ready).await.unwrap();
                assert_eq!(&ready, b"ready");
                let control = parts.control.unwrap();
                let wait = if drop_wait {
                    drop(parts.wait);
                    None
                } else {
                    Some(parts.wait)
                };
                let (first, second) = tokio::join!(control.terminate(), control.terminate());
                first.unwrap();
                second.unwrap();
                if let Some(wait) = wait {
                    assert_eq!(wait.await.unwrap(), -libc::SIGKILL);
                }
                control.terminate().await.unwrap();
            }
        })
        .await
        .expect("local termination timed out");
    }

    #[tokio::test]
    async fn dropping_local_process_parts_kills_descendant_listener() {
        use futures::AsyncReadExt;
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            let command = SandboxCommand {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    format!(
                        "python3 -c 'import socket,time; s=socket.socket(); s.bind((\"127.0.0.1\",{port})); s.listen(); print(\"ready\",flush=True); time.sleep(600)' & wait"
                    ),
                ],
                env: HashMap::new(),
                display_argv: None,
                cwd: None,
                timeout: None,
            };
            let mut child = Command::new(&command.argv[0]);
            child.args(&command.argv[1..]);
            let mut parts = spawn_sandbox_process(child, &command, ProcessTermination::Local)
                .await
                .unwrap();
            let mut ready = [0; 6];
            parts.stdout.read_exact(&mut ready).await.unwrap();
            assert_eq!(&ready, b"ready\n");
            drop(parts);
            while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("descendant survived dropping process parts");
    }

    #[tokio::test]
    async fn child_tunnel_relays_bytes_and_closes_with_the_peer() -> Result<()> {
        if Command::new("node")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return Ok(());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut buf = [0u8; 5];
            socket.read_exact(&mut buf).await?;
            socket.write_all(&buf).await?;
            Ok::<_, anyhow::Error>(buf)
        });
        let mut command = Command::new("node");
        command.args(["-e", TCP_TUNNEL_SCRIPT, &port.to_string()]);
        let mut tunnel = spawn_tunnel(command).await?;
        tunnel.write_all(b"hello").await?;
        let mut echoed = [0u8; 5];
        time::timeout(Duration::from_secs(10), tunnel.read_exact(&mut echoed)).await??;
        assert_eq!(&echoed, b"hello");
        assert_eq!(&server.await??, b"hello");
        let mut rest = Vec::new();
        time::timeout(Duration::from_secs(10), tunnel.read_to_end(&mut rest)).await??;
        assert!(rest.is_empty());
        Ok(())
    }

    #[test]
    fn parse_docker_ps_items_reads_one_json_object_per_line() -> Result<()> {
        let stdout = concat!(
            r#"{"Command":"sleep","ID":"abc123","Names":["warm-a"]}"#,
            "\n",
            r#"{"Command":"sleep","ID":"def456","Names":"warm-b","State":"running"}"#,
            "\n",
        );
        let items = parse_docker_ps_items(stdout.as_bytes())?;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, "abc123");
        assert_eq!(items[0].names.clone().into_vec(), ["warm-a".to_string()]);
        assert_eq!(items[1].id, "def456");
        assert_eq!(items[1].names.clone().into_vec(), ["warm-b".to_string()]);
        assert!(parse_docker_ps_items(b"\n").is_ok());
        assert!(parse_docker_ps_items(b"not json\n").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_admin_commands_have_their_own_process_group() -> Result<()> {
        let output = run_container_admin_command(
            Path::new("/bin/sh"),
            Duration::from_secs(5),
            ["-c", r#"printf '%s ' "$$"; ps -o pgid= -p "$$""#],
        )
        .await?;
        assert!(output.status.success());
        let output = String::from_utf8(output.stdout)?;
        let ids = output.split_whitespace().collect::<Vec<_>>();
        assert_eq!(ids.len(), 2, "{output}");
        assert_eq!(
            ids[0], ids[1],
            "cleanup must not share the terminal's process group"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_creation_preserves_omitted_and_explicit_resources() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cli = temp.path().join("container");
        let args = temp.path().join("container.args");
        crate::test_support::write_test_executable(
            &cli,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.args\"\n",
        )?;
        for resources in [None, Some(crate::SandboxResourceShape::default())] {
            let request = SandboxRequest {
                policy: SandboxNetworkPolicy::Unrestricted.into(),
                sandbox_id: "sandbox".into(),
                scope: ResourceScope::Global,
                spec: SandboxSpec {
                    tcp_ports: vec![],
                    image: "image".into(),
                    resources,
                    mounts: vec![],
                    durable_file_systems: vec![],
                    default_workdir: "/".into(),
                },
                lifecycle: SandboxLifecycleConfig::default(),
                provider_state: None,
            };
            let command = SandboxCommand {
                argv: vec!["true".into()],
                env: HashMap::new(),
                display_argv: None,
                cwd: None,
                timeout: None,
            };
            std::fs::write(&args, "")?;
            create_named_warm_sandbox(&cli, &request, "name").await?;
            assert!(exec_one_shot(&cli, &request, None, &command).await?.ok);
            assert_eq!(
                start_one_shot_process(&cli, &request, None, &command)
                    .await?
                    .wait
                    .await?,
                0
            );
            let args = std::fs::read_to_string(&args)?;
            let expected_count = if resources.is_some() { 3 } else { 0 };
            assert_eq!(
                args.lines().filter(|arg| *arg == "--cpus").count(),
                expected_count
            );
            assert_eq!(
                args.lines().filter(|arg| *arg == "--memory").count(),
                expected_count
            );
            if let Some(resources) = resources {
                assert_eq!(
                    args.matches(&format!(
                        "--cpus\n{}\n--memory\n{}M\n",
                        resources.vcpu_count, resources.memory_mib
                    ))
                    .count(),
                    3
                );
            }
        }
        Ok(())
    }

    #[test]
    fn thread_resource_scope_round_trips() {
        let scope = ResourceScope::Thread {
            agent_id: crate::Uuid7::now(),
            thread_id: crate::Uuid7::now(),
        };
        assert_eq!(
            serde_json::from_slice::<ResourceScope>(&serde_json::to_vec(&scope).unwrap()).unwrap(),
            scope
        );
    }

    #[test]
    fn raw_sandbox_requests_do_not_require_scope() {
        let request: SandboxRequest = serde_json::from_value(serde_json::json!({
            "sandbox_id": "sandbox-1",
            "policy": { "networking": { "type": "disabled" }, "credentials": [] },
            "spec": {
                "image": "alpine",
                "mounts": [],
                "durable_file_systems": [],
                "default_workdir": "/"
            },
            "lifecycle": {},
            "provider_state": null
        }))
        .unwrap();
        assert_eq!(request.sandbox_id, "sandbox-1");
        assert_eq!(request.scope, ResourceScope::Global);
        let mut serialized = serde_json::to_value(&request).unwrap();
        assert_eq!(serialized["scope"], serde_json::json!({"type": "global"}));
        serialized.as_object_mut().unwrap().remove("sandbox_id");
        assert!(serde_json::from_value::<SandboxRequest>(serialized).is_err());
    }

    #[test]
    fn apple_container_list_item_reads_current_status_shape() {
        let container: ContainerListItem = serde_json::from_value(serde_json::json!({
            "configuration": {
                "id": "apple-container-id",
                "labels": {}
            },
            "status": {
                "state": "running",
                "startedDate": "2001-01-01T00:00:00Z"
            }
        }))
        .unwrap();

        assert_eq!(container.state(), Some("running"));
        assert_eq!(container.apple_absolute_started_date().unwrap(), Some(0.0));
    }

    #[test]
    fn apple_container_list_item_reads_legacy_status_shape() {
        let container: ContainerListItem = serde_json::from_value(serde_json::json!({
            "configuration": {
                "id": "apple-container-id",
                "labels": {}
            },
            "status": "running",
            "startedDate": 12.5
        }))
        .unwrap();

        assert_eq!(container.state(), Some("running"));
        assert_eq!(container.apple_absolute_started_date().unwrap(), Some(12.5));
    }

    #[test]
    fn apple_container_list_item_rejects_invalid_current_started_date() {
        let container: ContainerListItem = serde_json::from_value(serde_json::json!({
            "configuration": {
                "id": "apple-container-id",
                "labels": {}
            },
            "status": {
                "state": "running",
                "startedDate": "invalid"
            }
        }))
        .unwrap();

        assert!(container.apple_absolute_started_date().is_err());
    }

    #[test]
    fn snapshot_format_reads_legacy_names_and_writes_canonical_names() {
        let cases = [
            ("DockerImageTar", SnapshotFormat::DockerImageTar),
            ("docker_image_tar", SnapshotFormat::DockerImageTar),
            ("DaytonaSnapshot", SnapshotFormat::DaytonaRef),
            ("daytona_snapshot", SnapshotFormat::DaytonaRef),
            ("E2bSnapshot", SnapshotFormat::E2bRef),
            ("e2b_snapshot", SnapshotFormat::E2bRef),
            ("SpritesSnapshot", SnapshotFormat::SpritesRef),
            ("sprites_snapshot", SnapshotFormat::SpritesRef),
            ("SmolMachinePack", SnapshotFormat::SmolvmMachinePack),
            ("smol_machine_pack", SnapshotFormat::SmolvmMachinePack),
            ("FirecrackerSnapshot", SnapshotFormat::FirecrackerHostRef),
            ("firecracker_snapshot", SnapshotFormat::FirecrackerHostRef),
        ];

        for (legacy, expected) in cases {
            let decoded: SnapshotFormat =
                serde_json::from_value(serde_json::Value::String(legacy.to_string()))
                    .expect("deserialize legacy snapshot format");
            assert_eq!(decoded, expected);
            assert_eq!(serde_json::to_value(&decoded).unwrap(), expected.as_str());
        }
    }

    #[test]
    fn snapshot_format_preserves_unknown_open_identifiers() {
        let decoded: SnapshotFormat = serde_json::from_str(r#""vendor-format-v3""#).unwrap();
        assert_eq!(decoded.as_str(), "vendor-format-v3");
        assert_eq!(
            serde_json::to_string(&decoded).unwrap(),
            r#""vendor-format-v3""#
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_filesystem_snapshot_allows_only_read_only_durable_filesystems() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let binary = temp.path().join("docker");
        std::fs::write(
            &binary,
            "#!/bin/sh\nif [ \"$1\" = save ]; then printf image-tar; fi\n",
        )?;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))?;
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "test".into(),
            scope: ResourceScope::Global,
            provider_state: None,
            spec: SandboxSpec {
                image: "test".into(),
                default_workdir: "/workspace".into(),
                tcp_ports: vec![],
                mounts: vec![],
                resources: None,
                durable_file_systems: vec![crate::DurableFileSystem {
                    name: "reference".into(),
                    mount_path: "/reference".into(),
                    mode: crate::FileSystemMountMode::ReadOnly,
                    size_bytes: None,
                }],
            },
            lifecycle: Default::default(),
        };
        let warm_sandboxes = Arc::new(Mutex::new(HashMap::from([(
            request.sandbox_id.clone(),
            WarmSandboxEntry {
                name: "test".into(),
                request: request.clone(),
                last_used_at: Instant::now(),
                owned: false,
            },
        )])));
        let mut handle = WarmSandboxHandle {
            id: "test".into(),
            cli: ContainerCliFlavor::Docker,
            container_bin: binary,
            request,
            warm_sandboxes,
        };
        let payload = handle.snapshot(crate::SnapshotKind::Filesystem).await?;
        assert_eq!(payload.format, SnapshotFormat::DockerImageTar);
        assert_eq!(payload.bytes.as_ref(), b"image-tar");
        handle.request.spec.durable_file_systems[0].mode = crate::FileSystemMountMode::ReadWrite;
        assert!(
            handle
                .snapshot(crate::SnapshotKind::Filesystem)
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_warm_sandbox_lookup_uses_docker_ps_filters() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("docker");
        let args_path = temp_dir.path().join("args");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\n{{\n  for arg in \"$@\"; do\n    printf '%s\\n' \"$arg\"\n  done\n}} > '{}'\nprintf '%s\\n' '{{\"ID\":\"docker-container-id\",\"Names\":\"warm-name\"}}'\n",
                args_path.display()
            ),
        )
        .expect("write fake docker script");
        let mut permissions = fs::metadata(&script_path)
            .expect("fake docker metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod fake docker");

        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "sandbox".to_string(),
            scope: ResourceScope::Thread {
                agent_id: crate::Uuid7::now(),
                thread_id: "00000000-0000-7000-8000-000000000001".parse().unwrap(),
            },
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "docker.io/library/ubuntu:24.04".to_string(),
                resources: Default::default(),
                mounts: Vec::new(),
                durable_file_systems: Vec::new(),
                default_workdir: "/".to_string(),
            },
            lifecycle: SandboxLifecycleConfig {
                idle_ttl: Some(Duration::from_secs(60)),
            },
            provider_state: None,
        };
        let spec_hash = sandbox_spec_hash(&request.spec);

        let name = find_running_warm_sandbox(&script_path, ContainerCliFlavor::Docker, &request)
            .await
            .expect("find warm sandbox");
        assert_eq!(name.as_deref(), Some("warm-name"));

        let key_filter = format!(
            "label={WARM_SANDBOX_KEY_LABEL}={}",
            request.sandbox_id.as_str()
        );
        let spec_filter = format!("label={WARM_SANDBOX_SPEC_HASH_LABEL}={spec_hash}");
        let args = fs::read_to_string(&args_path).expect("read fake docker args");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "ps",
                "--filter",
                key_filter.as_str(),
                "--filter",
                spec_filter.as_str(),
                "--filter",
                "label=exo.sandbox.networking=false",
                "--filter",
                "status=running",
                "--format",
                "{{json .}}",
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_prepare_request_reaps_orphaned_warm_sandboxes_with_real_cli_commands() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("docker");
        let args_path = temp_dir.path().join("args");
        fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  printf '%s\\n' \"$arg\" >> '{}'\ndone\nprintf '%s\\n' '---' >> '{}'\ncase \"$1\" in\n  ps)\n    printf '%s\\n' '{{\"ID\":\"docker-container-id\",\"Names\":\"docker-container\"}}'\n    ;;\n  inspect)\n    printf '%s\\n' '[{{\"Id\":\"docker-container-id\",\"Config\":{{\"Labels\":{{\"{}\":\"conversation:conversation:sandbox\"}}}},\"State\":{{\"Status\":\"running\",\"StartedAt\":\"2024-01-01T00:00:00Z\"}}}}]'\n    ;;\n  rm)\n    ;;\nesac\n",
                args_path.display(),
                args_path.display(),
                WARM_SANDBOX_KEY_LABEL,
            ),
        )
        .expect("write fake docker script");
        let mut permissions = fs::metadata(&script_path)
            .expect("fake docker metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod fake docker");

        let backend = CliContainerSandboxBackend {
            cli: ContainerCliFlavor::Docker,
            container_bin: script_path,
            durable_file_system_root: None,
            system_started: Mutex::new(false),
            network_created: Mutex::new(false),
            warm_sandboxes: Arc::new(Mutex::new(HashMap::new())),
        };
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "sandbox".to_string(),
            scope: ResourceScope::Thread {
                agent_id: crate::Uuid7::now(),
                thread_id: "00000000-0000-7000-8000-000000000001".parse().unwrap(),
            },
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "docker.io/library/ubuntu:24.04".to_string(),
                resources: Default::default(),
                mounts: Vec::new(),
                durable_file_systems: Vec::new(),
                default_workdir: "/".to_string(),
            },
            lifecycle: SandboxLifecycleConfig {
                idle_ttl: Some(Duration::from_secs(60)),
            },
            provider_state: None,
        };

        backend
            .prepare_request(request)
            .await
            .expect("prepare request");

        let args = fs::read_to_string(&args_path).expect("read fake docker args");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "ps",
                "-a",
                "--no-trunc",
                "--filter",
                "label=exo.sandbox.key",
                "--format",
                "{{json .}}",
                "---",
                "inspect",
                "docker-container-id",
                "---",
                "rm",
                "-f",
                "docker-container-id",
                "---",
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apple_container_prepare_request_reaps_orphaned_warm_sandboxes_with_kill_delete() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("container");
        let args_path = temp_dir.path().join("args");
        fs::write(
            &script_path,
            format!(
                r#"#!/bin/sh
for arg in "$@"; do
  printf '%s\n' "$arg" >> '{}'
done
printf '%s\n' '---' >> '{}'
case "$1" in
  list)
    printf '%s\n' '[{{"configuration":{{"id":"apple-container-id","labels":{{"{}":"conversation:conversation:sandbox","{}":"999999"}}}},"status":{{"state":"running","startedDate":"2001-01-01T00:00:00Z"}}}}]'
    ;;
  kill)
    ;;
  delete)
    ;;
esac
"#,
                args_path.display(),
                args_path.display(),
                WARM_SANDBOX_KEY_LABEL,
                WARM_SANDBOX_OWNER_PID_LABEL,
            ),
        )
        .expect("write fake container script");
        let mut permissions = fs::metadata(&script_path)
            .expect("fake container metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod fake container");

        let backend = CliContainerSandboxBackend {
            cli: ContainerCliFlavor::AppleContainer,
            container_bin: script_path,
            durable_file_system_root: None,
            system_started: Mutex::new(false),
            network_created: Mutex::new(false),
            warm_sandboxes: Arc::new(Mutex::new(HashMap::new())),
        };
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "sandbox".to_string(),
            scope: ResourceScope::Thread {
                agent_id: crate::Uuid7::now(),
                thread_id: "00000000-0000-7000-8000-000000000001".parse().unwrap(),
            },
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "docker.io/library/ubuntu:24.04".to_string(),
                resources: Default::default(),
                mounts: Vec::new(),
                durable_file_systems: Vec::new(),
                default_workdir: "/".to_string(),
            },
            lifecycle: SandboxLifecycleConfig {
                idle_ttl: Some(Duration::from_secs(60)),
            },
            provider_state: None,
        };

        backend
            .prepare_request(request)
            .await
            .expect("prepare request");

        let args = fs::read_to_string(&args_path).expect("read fake container args");
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec![
                "system",
                "start",
                "---",
                "list",
                "--format",
                "json",
                "---",
                "kill",
                "apple-container-id",
                "---",
                "delete",
                "apple-container-id",
                "---",
            ]
        );
    }

    #[tokio::test]
    async fn apple_container_backend_names_missing_container_cli() {
        let missing_bin = std::env::temp_dir().join(format!(
            "exo-missing-container-cli-{}",
            Uuid::new_v4().simple()
        ));
        let backend = CliContainerSandboxBackend {
            cli: ContainerCliFlavor::AppleContainer,
            container_bin: missing_bin,
            durable_file_system_root: None,
            system_started: Mutex::new(false),
            network_created: Mutex::new(false),
            warm_sandboxes: Arc::new(Mutex::new(HashMap::new())),
        };

        let error = backend.ensure_system_started().await.unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("apple-container sandbox backend requires"));
        assert!(message.contains("install Apple container CLI"));
        assert!(message.contains("--sandbox local-process"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn borrowed_docker_sandbox_execs_without_taking_container_ownership() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let script_path = temp_dir.path().join("docker");
        let args_path = temp_dir.path().join("args");
        fs::write(
            &script_path,
            format!(
                r#"#!/bin/sh
for arg in "$@"; do
  printf '%s\n' "$arg" >> '{}'
done
printf '%s\n' '---' >> '{}'
case "$1" in
  inspect)
    printf '%s\n' '[{{"Id":"canonical-id","Config":{{"Image":"task-image","WorkingDir":"/task","Labels":{{}}}},"State":{{"Status":"running"}}}}]'
    ;;
  exec)
    printf 'borrowed output'
    ;;
esac
"#,
                args_path.display(),
                args_path.display(),
            ),
        )
        .expect("write fake docker script");
        let mut permissions = fs::metadata(&script_path)
            .expect("fake docker metadata")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script_path, permissions).expect("chmod fake docker");

        let backend = CliContainerSandboxBackend {
            cli: ContainerCliFlavor::Docker,
            container_bin: script_path,
            durable_file_system_root: None,
            system_started: Mutex::new(false),
            network_created: Mutex::new(false),
            warm_sandboxes: Arc::new(Mutex::new(HashMap::new())),
        };
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Unrestricted.into(),
            sandbox_id: "sandbox".to_string(),
            scope: ResourceScope::Thread {
                agent_id: crate::Uuid7::now(),
                thread_id: "00000000-0000-7000-8000-000000000001".parse().unwrap(),
            },
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "task-image".to_string(),
                resources: Default::default(),
                mounts: Vec::new(),
                durable_file_systems: Vec::new(),
                default_workdir: "/task".to_string(),
            },
            lifecycle: SandboxLifecycleConfig::default(),
            provider_state: None,
        };
        let handle = backend
            .attach(
                request,
                SandboxAttachment::DockerContainer {
                    container_id: "harbor-task".to_string(),
                },
            )
            .await
            .expect("attach container");
        let output = handle
            .exec(&SandboxCommand {
                argv: vec!["sh".to_string(), "-lc".to_string(), "pwd".to_string()],
                env: HashMap::new(),
                display_argv: None,
                cwd: None,
                timeout: None,
            })
            .await
            .expect("exec in borrowed container");
        assert_eq!(output.stdout, "borrowed output");
        assert!(handle.stop().await.is_err());
        assert_eq!(
            handle.detach().await.expect("detach borrowed container"),
            SandboxAttachment::DockerContainer {
                container_id: "canonical-id".to_string(),
            }
        );

        let args = fs::read_to_string(&args_path).expect("read fake docker args");
        assert!(args.contains("inspect\nharbor-task\n---"));
        assert!(args.contains("exec\n--workdir\n/task\ncanonical-id"));
        assert!(!args.lines().any(|arg| arg == "rm"));
        assert!(!args.lines().any(|arg| arg == "stop"));
        assert!(!args.lines().any(|arg| arg == "kill"));
    }
}
