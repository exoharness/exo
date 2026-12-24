use super::*;
use futures::{StreamExt, TryStreamExt};

const MAX_CAPTURE_MOUNTS: usize = 20;

fn new_capture_key() -> String {
    format!("{:x}", Sha256::digest(Uuid::new_v4().as_bytes()))
}

fn validate_capture_runtime(version: &str) -> Result<()> {
    let version = semver::Version::parse(version.trim_start_matches('v'))?;
    ensure!(
        version >= semver::Version::new(1, 16, 2),
        "filesystem capture requires Firecracker 1.16.2 or newer: older versions hang vsock after bare pause/resume (upstream #6100)"
    );
    Ok(())
}

impl Shared {
    fn base_image_digest(&self, image: &Path) -> Result<String> {
        let metadata = fs::metadata(image)?;
        let identity = (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        );
        if let Some(digest) = self
            .base_image_digests
            .lock()
            .expect("image digest cache poisoned")
            .get(&identity)
            .cloned()
        {
            return Ok(digest);
        }
        let digest = super::super::firecracker_image::sha256_hex_of_file(image)?;
        self.base_image_digests
            .lock()
            .expect("image digest cache poisoned")
            .insert(identity, digest.clone());
        Ok(digest)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FilesystemLayout {
    workdir: String,
    workspaces: Vec<crate::DurableFileSystem>,
    mounts: Vec<(String, crate::SandboxMountAccess)>,
}

impl FilesystemLayout {
    fn from_spec(spec: &SandboxSpec) -> Self {
        Self {
            workdir: spec.default_workdir.clone(),
            workspaces: spec
                .durable_file_systems
                .iter()
                .cloned()
                .map(|mut workspace| {
                    workspace.size_bytes = None;
                    workspace
                })
                .collect(),
            mounts: spec
                .mounts
                .iter()
                .map(|mount| (mount.guest_path.clone(), mount.access))
                .collect(),
        }
    }

    fn disk_names(&self) -> Vec<String> {
        let mut names = vec!["overlay.ext4".to_owned()];
        if !self.workspaces.is_empty() {
            names.push("workspace.ext4".to_owned());
        }
        names.extend((0..self.mounts.len()).map(|index| format!("resource-{index}.ext4")));
        names
    }

    fn sync_paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once("/")
            .chain(
                self.workspaces
                    .iter()
                    .map(|workspace| workspace.mount_path.as_str()),
            )
            .chain(
                self.mounts
                    .iter()
                    .filter(|(_, access)| *access == crate::SandboxMountAccess::ReadWrite)
                    .map(|(path, _)| path.as_str()),
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct WorkspaceSource {
    device: u64,
    inode: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

impl From<&fs::Metadata> for WorkspaceSource {
    fn from(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FilesystemManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_grant: Option<SandboxResourceShape>,
    template: bool,
    key: String,
    sandbox_id: SandboxId,
    base_image_sha256: String,
    layout: FilesystemLayout,
    disk_sizes: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace: Option<WorkspaceSource>,
}

pub(super) fn resource_grant(payload: &SnapshotPayload) -> Result<Option<SandboxResourceShape>> {
    Ok(FilesystemManifest::from_payload(payload)?.resource_grant)
}

impl FilesystemManifest {
    fn from_payload(payload: &SnapshotPayload) -> Result<Self> {
        ensure!(
            payload.format == SnapshotFormat::FirecrackerFilesystemRef,
            "not a Firecracker filesystem snapshot"
        );
        serde_json::from_slice::<Self>(&payload.bytes)?.validate()
    }

    fn validate(self) -> Result<Self> {
        if let Some(grant) = self.resource_grant {
            validate_resource_shape(grant)?;
        }
        validate_snapshot_key(&self.key)?;
        validate_snapshot_key(&self.base_image_sha256)?;
        ensure!(
            self.disk_sizes.len() == self.layout.disk_names().len(),
            "filesystem snapshot disk set is incomplete"
        );
        ensure!(
            self.layout.workspaces.len() <= 1 && self.layout.mounts.len() <= MAX_CAPTURE_MOUNTS,
            "invalid filesystem snapshot disk layout"
        );
        Ok(self)
    }

    fn payload(&self) -> Result<SnapshotPayload> {
        Ok(SnapshotPayload {
            format: SnapshotFormat::FirecrackerFilesystemRef,
            bytes: Bytes::from(serde_json::to_vec(self)?),
        })
    }

    fn directory(&self, config: &FirecrackerConfig) -> PathBuf {
        config
            .state_root
            .join("filesystem-snapshots")
            .join(stable_id(&self.sandbox_id))
            .join(&self.key)
    }

    fn staging_directory(
        &self,
        config: &FirecrackerConfig,
    ) -> Result<(tempfile::TempDir, SnapshotLease)> {
        let destination = self.directory(config);
        let staging = capture_store::staging_directory(
            destination
                .parent()
                .context("missing filesystem snapshot parent")?,
            &config.state_root.join("snapshot-budget.lock"),
        )?;
        enforce_disk_reserve(config)?;
        Ok(staging)
    }
}

fn enforce_disk_reserve(config: &FirecrackerConfig) -> Result<()> {
    available_disk_bytes(&config.state_root)?
        .context("insufficient free disk space for Firecracker snapshot and host reserve")?;
    Ok(())
}

/// Immutable disk files for checkpoint upload. Holding this guard prevents deletion.
pub struct FirecrackerFilesystemCapture {
    pub base_image: PathBuf,
    pub disks: Vec<PathBuf>,
    _lease: SnapshotLease,
}

fn open_capture(
    config: &FirecrackerConfig,
    payload: SnapshotPayload,
) -> Result<FirecrackerFilesystemCapture> {
    let manifest = FilesystemManifest::from_payload(&payload)?;
    let directory = manifest.directory(config);
    let lease = capture_store::read_lease(&directory)?;
    let stored: FilesystemManifest = capture_store::read_manifest(&directory)?;
    ensure!(
        stored == manifest,
        "filesystem snapshot manifest does not match its reference"
    );
    let disks: Vec<_> = manifest
        .layout
        .disk_names()
        .iter()
        .map(|name| directory.join(name))
        .collect();
    for (path, size) in disks.iter().zip(&manifest.disk_sizes) {
        let metadata =
            fs::symlink_metadata(path).context("required filesystem snapshot disk is missing")?;
        ensure!(
            metadata.is_file() && metadata.len() == *size && metadata.mode() & 0o222 == 0,
            "filesystem snapshot disk is invalid: {}",
            path.display()
        );
    }
    let base_image = directory.join("base.ext4");
    let base = fs::symlink_metadata(&base_image)?;
    ensure!(
        base.is_file() && base.mode() & 0o222 == 0,
        "filesystem snapshot base image is invalid"
    );
    Ok(FirecrackerFilesystemCapture {
        base_image,
        disks,
        _lease: lease,
    })
}

fn publish_capture(
    config: &FirecrackerConfig,
    temporary: &Path,
    manifest: &FilesystemManifest,
) -> crate::SandboxResult<()> {
    fs::write(
        temporary.join("manifest.json"),
        serde_json::to_vec(manifest)?,
    )?;
    let mut names = manifest.layout.disk_names();
    names.extend(["base.ext4".to_owned(), "manifest.json".to_owned()]);
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    seal_snapshot_files(temporary, &names)?;
    capture_store::publish(
        temporary,
        &manifest.directory(config),
        &config.state_root.join("snapshot-budget.lock"),
        || {
            enforce_snapshot_budget(config)?;
            enforce_disk_reserve(config)?;
            Ok(())
        },
    )
}

fn capture_disks(
    config: &FirecrackerConfig,
    source: &MachineRecord,
    mut manifest: FilesystemManifest,
    suspend: bool,
) -> crate::SandboxResult<SnapshotPayload> {
    let required_bytes = config.image_size_gib.saturating_mul(1024 * 1024 * 1024);
    super::super::firecracker_image::evict_image_cache(&config.state_root, None, || {
        Ok(available_disk_bytes(&config.state_root)?.is_some_and(|bytes| bytes >= required_bytes))
    })?;
    let (temporary, staging_lease) = manifest.staging_directory(config)?;
    let root = jail_root(config, &source.machine_id);
    fs::hard_link(root.join("rootfs.ext4"), temporary.path().join("base.ext4"))?;
    let captured = with_paused_snapshot_source(config, &root, &source.machine_id, suspend, || {
        for name in manifest.layout.disk_names() {
            copy_sparse_reflink(&root.join(&name), &temporary.path().join(&name))
                .with_context(|| format!("capturing required filesystem disk {name}"))?;
            manifest
                .disk_sizes
                .push(fs::metadata(temporary.path().join(name))?.len());
        }
        if suspend {
            if !manifest.layout.workspaces.is_empty() {
                manifest.source_workspace = Some(WorkspaceSource::from(&fs::metadata(
                    root.join("workspace.ext4"),
                )?));
            }
            publish_capture(config, temporary.path(), &manifest)?;
        }
        Ok(())
    });
    if let Err(error) = captured {
        drop(staging_lease);
        let directory = manifest.directory(config);
        if let Err(cleanup) = capture_store::delete(&directory) {
            return Err(error.context(format!("deleting failed filesystem capture: {cleanup:#}")));
        }
        return Err(error);
    }
    if !suspend {
        publish_capture(config, temporary.path(), &manifest)?;
    }
    Ok(manifest.payload()?)
}

pub(super) fn delete_capture(config: &FirecrackerConfig, payload: SnapshotPayload) -> Result<()> {
    capture_store::delete(&FilesystemManifest::from_payload(&payload)?.directory(config))
}

fn remove_workspace_disk(path: &Path, source: Option<&WorkspaceSource>) -> Result<bool> {
    let _disk_lock = capture_store::exclusive_lock(&path.with_extension("lock"))?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let detached = metadata.is_file() && metadata.nlink() == 1;
    if let Some(source) = source
        && (!detached || &WorkspaceSource::from(&metadata) != source)
    {
        return Ok(false);
    }
    ensure!(
        detached,
        "workspace disk is still attached or invalid: {}",
        path.display()
    );
    fs::remove_file(path)?;
    File::open(path.parent().context("workspace has no parent directory")?)?.sync_all()?;
    Ok(true)
}

impl FirecrackerSandboxBackend {
    /// Opens the immutable files referenced by a filesystem snapshot for upload.
    /// Used by the hosted sandbox service for durable checkpoint uploads.
    pub async fn filesystem_snapshot_files(
        &self,
        payload: SnapshotPayload,
    ) -> Result<FirecrackerFilesystemCapture> {
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || open_capture(&config, payload)).await?
    }

    /// Reclaims the detached workspace of a published suspension. Callers must first
    /// commit the checkpoint reference so the verified capture can be found on restore.
    pub async fn reclaim_suspended_workspace(
        &self,
        sandbox_id: &str,
        payload: SnapshotPayload,
    ) -> Result<bool> {
        let manifest = FilesystemManifest::from_payload(&payload)?;
        ensure!(
            manifest.sandbox_id == sandbox_id,
            "checkpoint belongs to another sandbox"
        );
        let Some(source) = manifest.source_workspace.as_ref() else {
            return Ok(false);
        };
        let Some(workspace) = manifest.layout.workspaces.first() else {
            return Ok(false);
        };
        let guard = self.shared.lifecycle_locks.lock_sandbox(sandbox_id).await;
        let path = workspace_disk(
            &self.shared.config,
            &workspace_id(sandbox_id, &workspace.name),
        );
        let config = self.shared.config.clone();
        let source = source.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _capture = open_capture(&config, payload)?;
            remove_workspace_disk(&path, Some(&source))
        })
        .await?
    }

    /// Deletes the detached disk after destructive termination. The caller must
    /// own the sandbox lifecycle and have fenced any replacement allocation.
    pub async fn delete_detached_workspace(&self, sandbox_id: &str, name: &str) -> Result<()> {
        let guard = self.shared.lifecycle_locks.lock_sandbox(sandbox_id).await;
        let path = workspace_disk(&self.shared.config, &workspace_id(sandbox_id, name));
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            remove_workspace_disk(&path, None)?;
            Ok(())
        })
        .await?
    }

    /// Imports verified, stable disk files, in capture order, onto this worker's XFS.
    /// Used by the hosted sandbox service for durable checkpoint recovery.
    pub async fn import_filesystem_snapshot(
        &self,
        payload: SnapshotPayload,
        base_image: PathBuf,
        disks: Vec<PathBuf>,
    ) -> crate::SandboxResult<SnapshotPayload> {
        let config = self.shared.config.clone();
        let image_lease =
            super::super::firecracker_image::prepare_image_cache(&config, base_image.to_str())
                .await?;
        tokio::task::spawn_blocking(move || {
            let _image_lease = image_lease;
            let mut manifest = FilesystemManifest::from_payload(&payload)?;
            if disks.len() != manifest.disk_sizes.len() {
                return Err(anyhow::anyhow!("filesystem import disk set is incomplete").into());
            }
            manifest.key = new_capture_key();
            manifest.source_workspace = None;
            let (temporary, _staging_lease) = manifest.staging_directory(&config)?;
            prepare_imported_base(
                &config,
                &base_image,
                &manifest.base_image_sha256,
                &temporary.path().join("base.ext4"),
            )?;
            for ((name, source), size) in manifest
                .layout
                .disk_names()
                .iter()
                .zip(&disks)
                .zip(&manifest.disk_sizes)
            {
                if fs::metadata(source)?.len() != *size {
                    return Err(anyhow::anyhow!(
                        "filesystem import disk size does not match: {name}"
                    )
                    .into());
                }
                copy_sparse_reflink(source, &temporary.path().join(name))?;
            }
            publish_capture(&config, temporary.path(), &manifest)?;
            Ok::<_, crate::SandboxError>(manifest.payload()?)
        })
        .await
        .map_err(anyhow::Error::from)?
    }

    /// Used by the hosted sandbox service for local checkpoint garbage collection.
    pub async fn collect_filesystem_snapshots(&self, keep: Vec<SnapshotPayload>) -> Result<usize> {
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || collect_captures(&config, keep)).await?
    }

    pub(super) async fn acquire_filesystem_snapshot(
        &self,
        request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> crate::SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        let terminate = self.shutdown_request(request.clone(), ShutdownMode::Terminate);
        self.egress
            .acquire(
                crate::egress::AcquisitionMode::Restore,
                request.clone(),
                self.external_proxy.as_ref(),
                |policy| async move { self.egress_transport(&policy).await },
                |egress| {
                    let backend = self.clone();
                    async move {
                        tokio::spawn(async move {
                            backend
                                .acquire_filesystem_request(
                                    FirecrackerRequest {
                                        sandbox: request,
                                        egress_proxy: egress
                                            .as_ref()
                                            .map(|egress| egress.endpoints()),
                                    },
                                    payload,
                                    egress,
                                )
                                .await
                        })
                        .await
                        .map_err(anyhow::Error::from)?
                    }
                },
                terminate,
            )
            .await
            .map(|handle| handle as Arc<dyn crate::ManagedSandboxHandle>)
    }

    pub(in crate::sandbox_provider) async fn acquire_filesystem_request(
        &self,
        request: FirecrackerRequest,
        payload: SnapshotPayload,
        egress: Option<Arc<SandboxEgress>>,
    ) -> crate::SandboxResult<FirecrackerSandboxHandle> {
        let manifest = FilesystemManifest::from_payload(&payload)?;
        if request.lifecycle.idle_ttl.is_none() {
            return Err(anyhow::anyhow!("filesystem restore requires a warm sandbox").into());
        }
        let template = manifest.template;
        if !((template
            && manifest.layout.workdir == request.spec.default_workdir
            && manifest.layout.mounts.is_empty()
            && manifest.layout.workspaces.is_empty())
            || (!template && FilesystemLayout::from_spec(&request.spec) == manifest.layout))
        {
            return Err(anyhow::anyhow!("filesystem restore mount layout does not match").into());
        }
        let capture = Arc::new(self.filesystem_snapshot_files(payload).await?);
        let _image_lease = super::super::firecracker_image::prepare_image_cache(
            &self.shared.config,
            capture.base_image.to_str(),
        )
        .await?;
        let mut resolved = prepare_request(request)?;
        validate_resource_shape(resolved.spec.resources.unwrap_or_default())?;
        let config = self.shared.config.clone();
        let capture_for_image = Arc::clone(&capture);
        let digest = manifest.base_image_sha256.clone();
        let image = tokio::task::spawn_blocking(move || {
            cache_base_image(&config, &capture_for_image.base_image, &digest)
        })
        .await
        .map_err(anyhow::Error::from)??;
        resolved.sandbox.spec.image = image
            .to_str()
            .context("cached base path is not UTF-8")?
            .to_owned();
        let spec_hash = sandbox_spec_hash(&resolved.spec);
        let id = machine_id(&resolved.sandbox_id, &spec_hash);
        let mut lifecycle_guard = Some(
            self.shared
                .lifecycle_locks
                .lock_sandbox(&resolved.sandbox_id)
                .await,
        );
        let config = self.shared.config.clone();
        let request_for_validation = resolved.clone();
        tokio::task::spawn_blocking(move || {
            let prefix = format!("fc-{}-", stable_id(&request_for_validation.sandbox_id));
            for entry in fs::read_dir(config.state_root.join("manifests"))? {
                ensure!(
                    !entry?.file_name().to_string_lossy().starts_with(&prefix),
                    "filesystem restore target already has an allocation"
                );
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(anyhow::Error::from)??;
        let reservation = self.shared.reserve_machine_capacity(&id).await?;
        let record = self
            .shared
            .new_machine_record(&resolved, &id, &spec_hash, None, manifest.resource_grant)
            .await?;
        let config = self.shared.config.clone();
        let request_for_disks = resolved.clone();
        let capture_for_disks = Arc::clone(&capture);
        let result = async {
            let disks = tokio::task::spawn_blocking(move || {
                install_disks(
                    &config,
                    &record,
                    &request_for_disks,
                    &capture_for_disks,
                    template,
                )
            })
            .await
            .map_err(anyhow::Error::from)??;
            let mut handle = self
                .acquire_resolved_locked(
                    resolved,
                    spec_hash,
                    id.clone(),
                    false,
                    Some(reservation),
                    !template,
                )
                .await?;
            if let Some(egress) = egress {
                drop(lifecycle_guard.take());
                self.track_egress(&handle, egress.transport()).await?;
                egress
                    .initialize(&handle, handle.machine.record.network().guest_ip)
                    .await?;
                handle.egress = Some(egress);
            }
            tokio::task::spawn_blocking(move || disks.commit())
                .await
                .map_err(anyhow::Error::from)??;
            Ok(handle)
        }
        .await;
        match result {
            Ok(handle) => Ok(handle),
            Err(error) => {
                let _guard = match lifecycle_guard {
                    Some(guard) => guard,
                    None => self.shared.lifecycle_locks.lock_machine(&id).await,
                };
                self.shared
                    .warm_machines
                    .lock()
                    .await
                    .retain(|_, entry| entry.machine_id != id);
                match self.shared.cleanup_machine(&id, true).await {
                    Ok(()) => Err(error),
                    Err(cleanup) => {
                        Err(error
                            .context(format!("filesystem restore cleanup failed: {cleanup:#}")))
                    }
                }
            }
        }
    }
}

pub(super) async fn snapshot_filesystem(
    shared: Arc<Shared>,
    mut request: SandboxRequest,
    suspend: bool,
    template: bool,
) -> crate::SandboxResult<SnapshotPayload> {
    tokio::spawn(async move {
        let _guard = shared
            .lifecycle_locks
            .lock_sandbox(&request.sandbox_id)
            .await;
        validate_capture_runtime(&shared.host_fingerprint.firecracker_version)?;
        if template
            && (request.policy != SandboxNetworkPolicy::Disabled.into()
                || !request.spec.mounts.is_empty()
                || !request.spec.durable_file_systems.is_empty())
        {
            return Err(anyhow::anyhow!(
                "filesystem templates require disabled networking and no mounted resources"
            )
            .into());
        }
        if request.lifecycle.idle_ttl.is_none() {
            return Err(anyhow::anyhow!("filesystem capture requires a warm sandbox").into());
        }
        let entry = shared
            .warm_machines
            .lock()
            .await
            .get(&request.sandbox_id)
            .cloned();
        let machine_id = match entry {
            Some(entry) => entry.machine_id,
            None => {
                request
                    .provider_state
                    .as_ref()
                    .map(parse_provider_state)
                    .transpose()?
                    .context("filesystem capture requires the existing sandbox's provider state")?
                    .machine_id
            }
        };
        if !valid_machine_id(&machine_id)
            || !machine_id.starts_with(&format!("fc-{}-", stable_id(&request.sandbox_id)))
        {
            return Err(anyhow::anyhow!(
                "filesystem capture provider state belongs to another sandbox"
            )
            .into());
        }
        let source = shared
            .load_machine_record(&machine_id)
            .await?
            .context("filesystem capture source is missing")?;
        request.spec.image = source.resolved_image.clone();
        if sandbox_spec_hash(&request.spec) != source.spec_hash {
            return Err(anyhow::anyhow!("filesystem capture specification changed").into());
        }
        let layout = FilesystemLayout::from_spec(&request.spec);
        if process_running(&shared.pid_path(&machine_id)) {
            let guest = GuestClient::new(
                Arc::clone(&shared),
                machine_from_record(&shared.config, source.clone()).vsock_path,
            );
            futures::stream::iter(
                layout
                    .sync_paths()
                    .map(|path| guest.sync_filesystem(path))
                    .collect::<Vec<_>>(),
            )
            .buffer_unordered(8)
            .try_collect::<Vec<_>>()
            .await
            .context("syncing filesystem capture source")?;
        }
        let capture_shared = Arc::clone(&shared);
        let source_for_capture = source.clone();
        let payload = tokio::task::spawn_blocking(move || {
            let manifest = FilesystemManifest {
                resource_grant: source_for_capture.live_resource_grant()?,
                template,
                key: new_capture_key(),
                sandbox_id: request.sandbox_id,
                base_image_sha256: capture_shared.base_image_digest(
                    &jail_root(&capture_shared.config, &source_for_capture.machine_id)
                        .join("rootfs.ext4"),
                )?,
                layout,
                disk_sizes: Vec::new(),
                source_workspace: None,
            };
            capture_disks(
                &capture_shared.config,
                &source_for_capture,
                manifest,
                suspend,
            )
        })
        .await
        .map_err(anyhow::Error::from)??;
        if suspend {
            shared
                .warm_machines
                .lock()
                .await
                .retain(|_, entry| entry.machine_id != source.machine_id);
            if let Err(error) = shared.cleanup_machine(&source.machine_id, true).await {
                tracing::warn!(machine_id = %source.machine_id, %error, "cleanup after filesystem suspension failed");
            }
        }
        Ok(payload)
    })
    .await
        .map_err(anyhow::Error::from)?
}

pub(super) fn shared_base_image_inodes(config: &FirecrackerConfig) -> Result<HashSet<(u64, u64)>> {
    let root = config.state_root.join("filesystem-snapshots");
    let mut bases = HashMap::new();
    for sandbox in capture_store::directories(&root)? {
        for capture in capture_store::directories(&sandbox?)? {
            let metadata = match fs::symlink_metadata(capture?.join("base.ext4")) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let entry = bases
                .entry((metadata.dev(), metadata.ino()))
                .or_insert((metadata.nlink(), 0u64));
            entry.1 += 1;
        }
    }
    Ok(bases
        .into_iter()
        .filter_map(|(inode, (links, captures))| (links > captures).then_some(inode))
        .collect())
}

fn collect_captures(config: &FirecrackerConfig, keep: Vec<SnapshotPayload>) -> Result<usize> {
    let keep = keep
        .iter()
        .map(|payload| Ok(FilesystemManifest::from_payload(payload)?.directory(config)))
        .collect::<Result<_>>()?;
    let root = config.state_root.join("filesystem-snapshots");
    if !root.try_exists()? {
        return Ok(0);
    }
    let _budget = snapshot_budget_lock(config)?;
    let mut removed = 0;
    for sandbox in capture_store::directories(&root)? {
        removed += capture_store::collect(&sandbox?, &keep, |directory| {
            let manifest: FilesystemManifest = capture_store::read_manifest(directory)?;
            Ok(manifest.validate()?.directory(config))
        })?;
    }
    Ok(removed)
}

fn base_image_cache_path(config: &FirecrackerConfig, digest: &str) -> PathBuf {
    config
        .state_root
        .join("images/filesystem")
        .join(format!("{digest}.ext4"))
}

fn prepare_imported_base(
    config: &FirecrackerConfig,
    source: &Path,
    digest: &str,
    target: &Path,
) -> Result<()> {
    let cached = base_image_cache_path(config, digest);
    if !cached.try_exists()? {
        copy_sparse_reflink(source, target)?;
        ensure!(
            super::super::firecracker_image::sha256_hex_of_file(target)? == digest,
            "filesystem import base image does not match"
        );
        fs::set_permissions(target, Permissions::from_mode(0o444))?;
        cache_base_image(config, target, digest)?;
        fs::remove_file(target)?;
    }
    fs::hard_link(cached, target)?;
    Ok(())
}

fn cache_base_image(config: &FirecrackerConfig, source: &Path, digest: &str) -> Result<PathBuf> {
    let cached = base_image_cache_path(config, digest);
    let parent = cached.parent().context("missing image cache parent")?;
    fs::create_dir_all(parent)?;
    match fs::hard_link(source, &cached) {
        Ok(()) => {
            File::open(&cached)?.sync_all()?;
            File::open(parent)?.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("pinning filesystem capture base image"),
    }
    Ok(cached.canonicalize()?)
}

struct InstalledDisks {
    targets: Vec<(PathBuf, PathBuf)>,
    _locks: Vec<SnapshotLease>,
}

impl InstalledDisks {
    fn commit(self) -> Result<()> {
        struct Replacement {
            target: PathBuf,
            next: tempfile::NamedTempFile,
            previous: Option<tempfile::NamedTempFile>,
        }
        fn staged_link(source: &Path, target: &Path) -> Result<tempfile::NamedTempFile> {
            let temporary = tempfile::NamedTempFile::new_in(
                target.parent().context("restored disk has no parent")?,
            )?;
            fs::remove_file(temporary.path())?;
            fs::hard_link(source, temporary.path())?;
            Ok(temporary)
        }
        let mut replacements = Vec::new();
        for (source, target) in &self.targets {
            let previous = if target.try_exists()? {
                Some(staged_link(target, target)?)
            } else {
                None
            };
            replacements.push(Replacement {
                target: target.clone(),
                next: staged_link(source, target)?,
                previous,
            });
        }
        let mut swapped = 0;
        let result = (|| {
            for replacement in &replacements {
                fs::rename(replacement.next.path(), &replacement.target)?;
                swapped += 1;
                File::open(
                    replacement
                        .target
                        .parent()
                        .context("restored disk has no parent")?,
                )?
                .sync_all()?;
            }
            Ok::<_, anyhow::Error>(())
        })();
        if result.is_err() {
            for replacement in replacements.iter_mut().take(swapped).rev() {
                let restored = match &replacement.previous {
                    Some(previous) => fs::rename(previous.path(), &replacement.target),
                    None => fs::remove_file(&replacement.target),
                };
                if let Err(error) = restored {
                    if let Some(previous) = replacement.previous.take() {
                        match previous.keep() {
                            Ok((_, backup)) => {
                                tracing::error!(path = %replacement.target.display(), backup = %backup.display(), %error, "failed to roll back restored disk")
                            }
                            Err(keep) => {
                                tracing::error!(%keep, %error, "failed to preserve restored disk backup")
                            }
                        }
                    } else {
                        tracing::error!(path = %replacement.target.display(), %error, "failed to roll back restored disk");
                    }
                }
            }
        }
        result
    }
}

fn lock_restore_destinations(targets: &[(PathBuf, Option<PathBuf>)]) -> Result<Vec<SnapshotLease>> {
    let mut persistent = targets
        .iter()
        .filter_map(|(_, target)| target.clone())
        .collect::<Vec<_>>();
    persistent.sort();
    ensure!(
        persistent.windows(2).all(|pair| pair[0] != pair[1]),
        "duplicate filesystem restore destination"
    );
    let mut locks = Vec::new();
    for target in persistent {
        locks.push(capture_store::exclusive_lock(
            &target.with_extension("lock"),
        )?);
        if target.try_exists()? {
            ensure!(
                fs::symlink_metadata(&target)?.is_file() && fs::metadata(&target)?.nlink() == 1,
                "filesystem restore disk is already attached: {}",
                target.display()
            );
        }
    }
    Ok(locks)
}

#[cfg(target_os = "linux")]
fn run_workspace_tool(
    disk: &File,
    uid: u32,
    program: &str,
    args: &[&str],
    allowed_status: &[i32],
) -> Result<()> {
    use std::os::fd::AsRawFd;

    let fd = disk.as_raw_fd();
    let mut command = Command::new(trusted_host_command(program)?);
    command
        .env_clear()
        .uid(uid)
        .gid(uid)
        .args(args)
        .arg(format!("/proc/self/fd/{fd}"));
    // SAFETY: the child only makes syscalls and the disk descriptor stays open until it exits.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1
                || libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == -1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command
        .output()
        .with_context(|| format!("running {program}"))?;
    ensure!(
        output
            .status
            .code()
            .is_some_and(|code| allowed_status.contains(&code)),
        "{program} failed for the staged Firecracker workspace ({}): {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn grow_workspace(path: &Path, size: u64, uid: u32) -> Result<()> {
    let disk = OpenOptions::new().read(true).write(true).open(path)?;
    if disk.metadata()?.len() >= size {
        return Ok(());
    }
    // The parsers operate on guest-controlled data. Give the VM's unprivileged
    // UID access to this copy via an open descriptor, leaving the parent private.
    chown(path, Some(uid), Some(uid))?;
    run_workspace_tool(&disk, uid, "e2fsck", &["-pf"], &[0, 1])?;
    disk.set_len(size)?;
    run_workspace_tool(&disk, uid, "resize2fs", &[], &[0])
}

#[cfg(not(target_os = "linux"))]
fn grow_workspace(_path: &Path, _size: u64, _uid: u32) -> Result<()> {
    bail!("Firecracker workspace growth requires Linux")
}

fn install_disks(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    request: &FirecrackerRequest,
    capture: &FirecrackerFilesystemCapture,
    template: bool,
) -> Result<InstalledDisks> {
    let root = jail_root(config, &record.machine_id);
    fs::create_dir_all(&root)?;
    let mut targets = vec![(root.join("overlay.ext4"), None)];
    if !template {
        if let Some(workspace) = &record.workspace_id {
            targets.push((
                root.join("workspace.ext4"),
                Some(workspace_disk(config, workspace)),
            ));
        }
        for (index, mount) in request.spec.mounts.iter().enumerate() {
            targets.push((
                root.join(format!("resource-{index}.ext4")),
                Some(resource_disk(config, request.scope, &mount.host_path)?),
            ));
        }
    }
    let locks = lock_restore_destinations(&targets)?;
    ensure!(
        capture.disks.len() == targets.len(),
        "capture disk count differs from restore layout"
    );
    let mut installed = InstalledDisks {
        targets: Vec::new(),
        _locks: locks,
    };
    for (source, (jailed, target)) in capture.disks.iter().zip(targets) {
        if jailed.try_exists()? {
            fs::remove_file(&jailed)?;
        }
        copy_sparse_reflink(source, &jailed)?;
        fs::set_permissions(&jailed, Permissions::from_mode(0o600))?;
        if jailed
            .file_name()
            .is_some_and(|name| name == "workspace.ext4")
            && let Some(size) = request.spec.durable_file_systems[0].size_bytes
        {
            grow_workspace(&jailed, size.get(), jailer_uid(config, record)?)?;
        }
        File::open(&jailed)?.sync_all()?;
        if let Some(target) = target {
            installed.targets.push((jailed, target));
        }
    }
    File::open(root)?.sync_all()?;
    Ok(installed)
}

#[cfg(test)]
#[path = "firecracker_filesystem_tests.rs"]
pub(super) mod tests;
