use super::*;
use futures::StreamExt;
use std::collections::BTreeMap;
use std::os::unix::fs::OpenOptionsExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

static CLAIMED_DEVICES: std::sync::LazyLock<StdMutex<HashSet<(u64, u64)>>> =
    std::sync::LazyLock::new(StdMutex::default);
static CAPTURE_SLOTS: std::sync::LazyLock<Arc<Semaphore>> = std::sync::LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    Arc::new(Semaphore::new(cpus.get()))
});

async fn reserve_capture_slots(
    slots: &Arc<Semaphore>,
    jobs: usize,
) -> Result<Vec<OwnedSemaphorePermit>> {
    let first = Arc::clone(slots)
        .acquire_owned()
        .await
        .context("reserving Firecracker filesystem capture capacity")?;
    let mut permits = vec![first];
    while permits.len() < jobs {
        let Ok(spare) = Arc::clone(slots).try_acquire_owned() else {
            break;
        };
        permits.push(spare);
    }
    Ok(permits)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirecrackerSnapshotDurability {
    WorkerLocal,
    CrossWorker,
}

/// An immutable reference interpreted by the storage provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirecrackerProviderSnapshot {
    pub provider: String,
    pub id: String,
    pub durability: FirecrackerSnapshotDurability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FirecrackerDiskCapture {
    CompleteFile,
    /// The caller tracks the parent and missing ranges in its own checkpoint metadata.
    CallerManagedFile,
    PartialFile {
        dependencies: Vec<FirecrackerProviderSnapshot>,
    },
    ProviderSnapshot {
        reference: FirecrackerProviderSnapshot,
    },
}

impl FirecrackerDiskCapture {
    fn is_complete(&self) -> bool {
        matches!(self, Self::CompleteFile)
    }

    fn has_file(&self) -> bool {
        !matches!(self, Self::ProviderSnapshot { .. })
    }

    fn references(&self) -> &[FirecrackerProviderSnapshot] {
        match self {
            Self::CompleteFile | Self::CallerManagedFile => &[],
            Self::PartialFile { dependencies } => dependencies,
            Self::ProviderSnapshot { reference } => std::slice::from_ref(reference),
        }
    }

    fn validate(&self) -> Result<()> {
        if let Self::PartialFile { dependencies } = self {
            ensure!(
                !dependencies.is_empty(),
                "partial disk has no restore dependencies"
            );
        }
        for reference in self.references() {
            ensure!(
                !reference.provider.is_empty() && !reference.id.is_empty(),
                "provider snapshot reference is incomplete"
            );
        }
        Ok(())
    }
}

/// Owns exclusive use of a block device for one attachment.
/// Snapshot references have a separate lifetime.
pub trait FirecrackerFilesystemDisk: Send + Sync {
    fn device_path(&self) -> &Path;
    fn capacity_bytes(&self) -> u64;
    fn backing_file(&self) -> Option<&Path> {
        None
    }
    fn restored_from(&self) -> Option<&FirecrackerProviderSnapshot> {
        None
    }
    /// Capture a flushed disk while the whole disk set is quiesced. Exo may
    /// capture several disks concurrently with the same attempt ID. File
    /// captures write to `destination`. Cross-worker references must be durable
    /// when returned.
    fn capture(&self, attempt_id: &str, destination: &Path) -> Result<FirecrackerDiskCapture>;
    /// Discard provider state created for this attempt, including unpublished
    /// snapshots. This is idempotent and must leave earlier captures usable.
    fn abort_capture(&self, attempt_id: &str) -> Result<()>;
    /// Release this attachment after Firecracker exits and Exo closes its device.
    /// Previously captured snapshots must remain usable.
    fn detach(&self) {}
}

pub(super) struct AttachedDisks {
    snapshot_key: Option<String>,
    disks: Vec<AttachedDisk>,
}

impl AttachedDisks {
    fn claim(snapshot_key: Option<String>, mut disks: Vec<AttachedDisk>) -> Result<Self> {
        ensure!(!disks.is_empty(), "no external filesystem disks were bound");
        disks.sort_unstable_by_key(|disk| disk.role);
        ensure!(
            disks.windows(2).all(|pair| pair[0].role != pair[1].role),
            "duplicate external filesystem disk role"
        );
        let identities: HashSet<_> = disks
            .iter()
            .map(|disk| (disk.device_number, disk.sequence))
            .collect();
        ensure!(
            identities.len() == disks.len(),
            "external filesystem disk set contains duplicate devices"
        );
        let mut claimed = CLAIMED_DEVICES.lock().unwrap();
        ensure!(
            claimed.is_disjoint(&identities),
            "external filesystem device is already attached or registered"
        );
        claimed.extend(identities);
        Ok(Self {
            snapshot_key,
            disks,
        })
    }

    fn disk(&self, role: DiskRole) -> Option<&AttachedDisk> {
        self.disks.iter().find(|disk| disk.role == role)
    }

    pub(super) fn roles(&self) -> Vec<DiskRole> {
        self.disks.iter().map(|disk| disk.role).collect()
    }

    pub(super) fn workspace_capacity(&self) -> Option<u64> {
        self.disk(DiskRole::Workspace).map(|disk| disk.capacity)
    }

    pub(super) fn install(&self, root: &Path, uid: u32) -> Result<()> {
        fs::create_dir_all(root)?;
        for disk in &self.disks {
            disk.install(root, uid)?;
        }
        Ok(())
    }

    async fn flush(self: &Arc<Self>, parallelism: usize) -> Result<()> {
        let jobs = (0..self.disks.len()).map(|index| {
            let disks = Arc::clone(self);
            async move { tokio::task::spawn_blocking(move || disks.disks[index].flush()).await? }
        });
        futures::stream::iter(jobs)
            .buffer_unordered(parallelism.min(self.disks.len()))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect()
    }

    pub(super) fn validate(&self, root: &Path) -> Result<()> {
        for disk in &self.disks {
            disk.validate(&root.join(disk.role.file_name(false)))?;
        }
        Ok(())
    }

    pub(super) fn detach(&self) {
        for disk in &self.disks {
            disk.detach(true);
        }
    }
}

impl Drop for AttachedDisks {
    fn drop(&mut self) {
        for disk in &self.disks {
            disk.detach(false);
        }
        let mut claims = CLAIMED_DEVICES.lock().unwrap();
        for disk in &self.disks {
            claims.remove(&(disk.device_number, disk.sequence));
        }
    }
}

struct AttachedDisk {
    role: DiskRole,
    device: StdMutex<Option<File>>,
    device_number: u64,
    sequence: u64,
    capacity: u64,
    backing: Option<(PathBuf, u64, u64)>,
    owner: Arc<dyn FirecrackerFilesystemDisk>,
}

#[cfg(target_os = "linux")]
fn disk_sequence(device: &File) -> Result<u64> {
    use std::os::fd::AsRawFd;
    const BLKGETDISKSEQ: libc::c_ulong = 0x8008_1280;
    let mut sequence = 0_u64;
    // Linux BLKGETDISKSEQ identifies a device generation, unlike reusable rdev.
    if unsafe { libc::ioctl(device.as_raw_fd(), BLKGETDISKSEQ, &mut sequence) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(sequence)
}

#[cfg(not(target_os = "linux"))]
fn disk_sequence(_device: &File) -> Result<u64> {
    bail!("external Firecracker block devices require a Linux host")
}

impl AttachedDisk {
    fn open(
        owner: Arc<dyn FirecrackerFilesystemDisk>,
        role: DiskRole,
        saved_size: Option<u64>,
    ) -> Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        let capacity = owner.capacity_bytes();
        ensure!(
            saved_size.is_none_or(
                |size| capacity == size || (role == DiskRole::Workspace && capacity > size)
            ),
            "external filesystem capacity differs from the snapshot"
        );
        let backing = owner
            .backing_file()
            .map(|path| {
                let metadata = fs::symlink_metadata(path)?;
                ensure!(
                    metadata.is_file() && metadata.len() == capacity,
                    "external filesystem backing size mismatch"
                );
                Ok((path.to_owned(), metadata.dev(), metadata.ino()))
            })
            .transpose()?;
        let mut device = File::open(owner.device_path())?;
        let metadata = device.metadata()?;
        ensure!(
            metadata.file_type().is_block_device(),
            "external disk is not a block device"
        );
        use std::io::{Seek, SeekFrom};
        ensure!(
            device.seek(SeekFrom::End(0))? == capacity,
            "external block device capacity mismatch"
        );
        Ok(Self {
            role,
            owner,
            device_number: metadata.rdev(),
            sequence: disk_sequence(&device)?,
            device: StdMutex::new(Some(device)),
            capacity,
            backing,
        })
    }

    fn install(&self, root: &Path, uid: u32) -> Result<()> {
        let jailed = root.join(self.role.file_name(false));
        if let Some((backing, device, inode)) = &self.backing {
            fs::hard_link(backing, &jailed)?;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&jailed)?;
            let metadata = file.metadata()?;
            self.validate_backing(&metadata, *device, *inode)?;
            if metadata.mode() & 0o7777 != 0o600 {
                file.set_permissions(Permissions::from_mode(0o600))?;
            }
        }
        install_block_device(
            self.owner.device_path(),
            &root.join(self.role.file_name(true)),
            uid,
        )?;
        self.validate(&jailed)
    }

    fn validate_device(&self, mut device: &File) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        use std::os::unix::fs::FileTypeExt;
        let metadata = device.metadata()?;
        ensure!(
            metadata.file_type().is_block_device()
                && metadata.rdev() == self.device_number
                && disk_sequence(device)? == self.sequence,
            "external block device generation changed"
        );
        ensure!(
            device.seek(SeekFrom::End(0))? == self.capacity,
            "external block device capacity mismatch"
        );
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.device
            .lock()
            .expect("external disk poisoned")
            .as_ref()
            .context("external block device was detached")?
            .sync_all()
            .context("flushing external block device before filesystem capture")
    }

    fn capture(&self, attempt_id: &str, destination: &Path) -> Result<DiskManifest> {
        let capture = self.owner.capture(attempt_id, destination)?;
        capture.validate()?;
        if capture.has_file() {
            let captured = fs::symlink_metadata(destination)?;
            ensure!(
                captured.is_file() && captured.len() == self.capacity,
                "external filesystem capture disk size mismatch: {}",
                destination.display()
            );
        }
        Ok(DiskManifest {
            role: self.role,
            capacity: self.capacity,
            capture,
        })
    }

    fn validate_backing(&self, metadata: &fs::Metadata, device: u64, inode: u64) -> Result<()> {
        ensure!(
            metadata.is_file()
                && (metadata.dev(), metadata.ino(), metadata.len())
                    == (device, inode, self.capacity),
            "external filesystem backing was replaced"
        );
        Ok(())
    }

    fn validate(&self, jailed: &Path) -> Result<()> {
        ensure!(
            self.device
                .lock()
                .expect("external disk poisoned")
                .is_some(),
            "external block device was detached"
        );
        if let Some((backing, device, inode)) = &self.backing {
            for path in [backing.as_path(), jailed] {
                self.validate_backing(&fs::symlink_metadata(path)?, *device, *inode)?;
            }
        }
        ensure!(
            fs::metadata(self.owner.device_path())?.rdev() == self.device_number,
            "external block device generation changed"
        );
        self.validate_device(&File::open(
            jailed.with_file_name(self.role.file_name(true)),
        )?)
    }

    fn detach(&self, flush: bool) {
        let device = self.device.lock().expect("external disk poisoned").take();
        if let Some(device) = device {
            if flush && let Err(error) = device.sync_all() {
                tracing::warn!(disk = ?self.role, %error, "flushing external block device at VM teardown");
            }
            drop(device);
            self.owner.detach();
        }
    }
}

impl Shared {
    pub(super) fn fresh_disk_bindings(
        &self,
        request: &SandboxRequest,
    ) -> Result<Option<Arc<AttachedDisks>>> {
        let attached = self
            .filesystem_disks
            .lock()
            .unwrap()
            .get(&request.sandbox_id)
            .filter(|disks| disks.snapshot_key.is_none())
            .cloned();
        if let Some(disks) = &attached {
            ensure!(
                request.lifecycle.idle_ttl.is_some(),
                "fresh external filesystem disks require a warm sandbox"
            );
            ensure!(
                disks.disks.iter().all(|disk| disk_roles(
                    !request.spec.durable_file_systems.is_empty(),
                    request.spec.mounts.len(),
                )
                .any(|role| role == disk.role)),
                "external filesystem disk role is absent from the sandbox layout"
            );
        }
        Ok(attached)
    }

    pub(super) fn disk_owners(&self, record: &MachineRecord) -> Result<Option<Arc<AttachedDisks>>> {
        if !record.has_external_disks() {
            return Ok(None);
        }
        let attached = self
            .active_filesystem_disks
            .lock()
            .expect("filesystem disks poisoned")
            .get(&record.machine_id)
            .cloned()
            .context(
                "external filesystem disk ownership is unavailable; restore with registered disks",
            )?;
        ensure!(
            attached
                .disks
                .iter()
                .map(|disk| disk.role)
                .eq(record.external_disks.iter().copied()),
            "external filesystem disk ownership does not match the allocation"
        );
        Ok(Some(attached))
    }

    pub(super) async fn attached_disks(
        &self,
        record: &MachineRecord,
    ) -> Result<Option<Arc<AttachedDisks>>> {
        let Some(attached) = self.disk_owners(record)? else {
            return Ok(None);
        };
        let root = jail_root(&self.config, &record.machine_id);
        tokio::task::spawn_blocking(move || {
            attached.validate(&root)?;
            Ok(Some(attached))
        })
        .await?
    }
}

/// Assigns a caller-owned block device to one drive in a sandbox.
pub struct FirecrackerFilesystemDiskBinding {
    pub role: DiskRole,
    pub device: Arc<dyn FirecrackerFilesystemDisk>,
}

/// Controls registration for future allocations. Running VMs retain their own
/// disk owners until termination, even after this guard is dropped.
#[must_use]
pub struct FirecrackerFilesystemDisks {
    shared: Arc<Shared>,
    sandbox_id: SandboxId,
}

impl Drop for FirecrackerFilesystemDisks {
    fn drop(&mut self) {
        let detached = self
            .shared
            .filesystem_disks
            .lock()
            .expect("filesystem disks poisoned")
            .remove(&self.sandbox_id);
        if let Some(disks) = detached.and_then(Arc::into_inner) {
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(move || drop(disks))),
                Err(_) => drop(disks),
            }
        }
    }
}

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

fn base_image_identity(image: &Path) -> Result<ImageIdentity> {
    let metadata = fs::metadata(image)?;
    Ok((
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    ))
}

impl Shared {
    fn base_image_digest(&self, image: &Path) -> Result<String> {
        let identity = base_image_identity(image)?;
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

    fn disk_roles(&self) -> impl Iterator<Item = DiskRole> + Clone + use<> {
        disk_roles(!self.workspaces.is_empty(), self.mounts.len())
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

/// Identifies a writable drive or an indexed resource mount in a sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskRole {
    Overlay,
    Workspace,
    Resource(usize),
}

impl DiskRole {
    pub(super) fn file_name(self, external: bool) -> String {
        let extension = if external { "block" } else { "ext4" };
        match self {
            Self::Overlay => format!("overlay.{extension}"),
            Self::Workspace => format!("workspace.{extension}"),
            Self::Resource(index) => format!("resource-{index}.{extension}"),
        }
    }
}

pub(super) fn disk_roles(
    workspace: bool,
    resources: usize,
) -> impl Iterator<Item = DiskRole> + Clone {
    std::iter::once(DiskRole::Overlay)
        .chain(workspace.then_some(DiskRole::Workspace))
        .chain((0..resources).map(DiskRole::Resource))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiskManifest {
    role: DiskRole,
    capacity: u64,
    capture: FirecrackerDiskCapture,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "FilesystemPurposeFields", into = "FilesystemPurposeFields")]
enum FilesystemPurpose {
    Checkpoint { original_key: Option<String> },
    Template,
    PreparedFork,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FilesystemPurposeFields {
    template: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prepared_fork: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_checkpoint_key: Option<String>,
}

impl TryFrom<FilesystemPurposeFields> for FilesystemPurpose {
    type Error = anyhow::Error;

    fn try_from(fields: FilesystemPurposeFields) -> Result<Self> {
        if let Some(key) = &fields.original_checkpoint_key {
            validate_snapshot_key(key)?;
        }
        match (
            fields.template,
            fields.prepared_fork,
            fields.original_checkpoint_key,
        ) {
            (false, false, original_key) => Ok(Self::Checkpoint { original_key }),
            (true, false, _) => Ok(Self::Template),
            (false, true, None) => Ok(Self::PreparedFork),
            _ => bail!("invalid prepared filesystem purpose"),
        }
    }
}

impl From<FilesystemPurpose> for FilesystemPurposeFields {
    fn from(purpose: FilesystemPurpose) -> Self {
        match purpose {
            FilesystemPurpose::Checkpoint { original_key } => Self {
                original_checkpoint_key: original_key,
                ..Self::default()
            },
            FilesystemPurpose::Template => Self {
                template: true,
                ..Self::default()
            },
            FilesystemPurpose::PreparedFork => Self {
                prepared_fork: true,
                ..Self::default()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FilesystemManifestMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_grant: Option<SandboxResourceShape>,
    #[serde(flatten)]
    purpose: FilesystemPurpose,
    key: String,
    sandbox_id: SandboxId,
    base_image_sha256: String,
    layout: FilesystemLayout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace: Option<WorkspaceSource>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FilesystemManifest {
    metadata: FilesystemManifestMetadata,
    disks: Vec<DiskManifest>,
}

fn captures_complete<'a>(mut captures: impl Iterator<Item = &'a FirecrackerDiskCapture>) -> bool {
    captures.all(FirecrackerDiskCapture::is_complete)
}

#[derive(Serialize, Deserialize)]
struct FilesystemManifestV1<C> {
    #[serde(flatten)]
    metadata: FilesystemManifestMetadata,
    disk_sizes: Vec<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_captures: Option<C>,
}

type StoredFilesystemManifest = FilesystemManifestV1<Vec<FirecrackerDiskCapture>>;

pub(super) fn resource_grant(payload: &SnapshotPayload) -> Result<Option<SandboxResourceShape>> {
    Ok(FilesystemManifest::from_payload(payload)?
        .metadata
        .resource_grant)
}

pub(in crate::sandbox_provider) fn is_format(format: &SnapshotFormat) -> bool {
    *format == SnapshotFormat::FirecrackerFilesystemRef
        || *format == SnapshotFormat::FirecrackerLazyFilesystemRef
}

impl FilesystemManifest {
    fn from_payload(payload: &SnapshotPayload) -> Result<Self> {
        ensure!(
            is_format(&payload.format),
            "not a Firecracker filesystem snapshot"
        );
        ensure!(
            payload.bytes.len() <= capture_store::MAX_MANIFEST_BYTES,
            "capture manifest exceeds its limit"
        );
        let manifest = Self::from_wire(serde_json::from_slice(&payload.bytes)?)?;
        ensure!(
            manifest.format() == payload.format,
            "filesystem snapshot format does not match its manifest"
        );
        Ok(manifest)
    }

    fn from_wire(wire: StoredFilesystemManifest) -> Result<Self> {
        let FilesystemManifestV1 {
            metadata,
            disk_sizes,
            disk_captures,
        } = wire;
        if let Some(grant) = metadata.resource_grant {
            validate_resource_shape(grant)?;
        }
        validate_snapshot_key(&metadata.key)?;
        validate_snapshot_key(&metadata.base_image_sha256)?;
        let layout = &metadata.layout;
        ensure!(
            layout.workspaces.len() <= 1 && layout.mounts.len() <= MAX_RESOURCE_MOUNTS,
            "invalid filesystem snapshot disk layout"
        );
        let roles = layout.disk_roles();
        ensure!(
            disk_sizes.len() == roles.clone().count(),
            "filesystem snapshot disk set is incomplete"
        );
        let disk_captures = disk_captures
            .unwrap_or_else(|| vec![FirecrackerDiskCapture::CompleteFile; disk_sizes.len()]);
        ensure!(
            disk_captures.len() == disk_sizes.len(),
            "filesystem snapshot disk types do not match the manifest"
        );
        let mut disks = Vec::with_capacity(disk_sizes.len());
        for ((role, capacity), capture) in roles.zip(disk_sizes).zip(disk_captures) {
            capture.validate()?;
            ensure!(
                !matches!(metadata.purpose, FilesystemPurpose::Template) || capture.is_complete(),
                "filesystem templates require complete local disk captures"
            );
            disks.push(DiskManifest {
                role,
                capacity,
                capture,
            });
        }
        Ok(Self { metadata, disks })
    }

    fn complete(&self) -> bool {
        captures_complete(self.disks.iter().map(|disk| &disk.capture))
    }

    fn format(&self) -> SnapshotFormat {
        if self.complete() {
            SnapshotFormat::FirecrackerFilesystemRef
        } else {
            SnapshotFormat::FirecrackerLazyFilesystemRef
        }
    }

    fn payload(&self) -> Result<SnapshotPayload> {
        let format = self.format();
        let bytes = serde_json::to_vec(&FilesystemManifestV1 {
            metadata: self.metadata.clone(),
            disk_sizes: self.disks.iter().map(|disk| disk.capacity).collect(),
            disk_captures: (format == SnapshotFormat::FirecrackerLazyFilesystemRef).then(|| {
                self.disks
                    .iter()
                    .map(|disk| &disk.capture)
                    .collect::<Vec<_>>()
            }),
        })?;
        ensure!(
            bytes.len() <= capture_store::MAX_MANIFEST_BYTES,
            "capture manifest exceeds its limit"
        );
        Ok(SnapshotPayload {
            format,
            bytes: Bytes::from(bytes),
        })
    }

    fn directory(&self, config: &FirecrackerConfig) -> PathBuf {
        config
            .state_root
            .join("filesystem-snapshots")
            .join(stable_id(&self.metadata.sandbox_id))
            .join(&self.metadata.key)
    }

    fn staging_directory(
        &self,
        config: &FirecrackerConfig,
    ) -> Result<(tempfile::TempDir, SnapshotLease)> {
        let destination = self.directory(config);
        capture_store::staging_directory(
            destination
                .parent()
                .context("missing filesystem snapshot parent")?,
            &config.state_root.join("snapshot-budget.lock"),
        )
    }
}

pub struct FirecrackerFilesystemSnapshotDisk {
    pub role: DiskRole,
    pub file: Option<PathBuf>,
    pub capacity_bytes: u64,
    pub capture: FirecrackerDiskCapture,
}

/// A leased view of the files and provider references in a filesystem snapshot.
pub struct FirecrackerFilesystemSnapshot {
    pub base_image: PathBuf,
    pub disks: Vec<FirecrackerFilesystemSnapshotDisk>,
    _lease: SnapshotLease,
}

fn open_capture_manifest(
    config: &FirecrackerConfig,
    manifest: &FilesystemManifest,
) -> Result<FirecrackerFilesystemSnapshot> {
    let directory = manifest.directory(config);
    let lease = capture_store::read_lease(&directory)?;
    let stored = FilesystemManifest::from_wire(capture_store::read_manifest(&directory)?)?;
    ensure!(
        stored == *manifest,
        "filesystem snapshot manifest does not match its reference"
    );
    let mut disks = Vec::with_capacity(manifest.disks.len());
    for disk in &manifest.disks {
        let file = if disk.capture.has_file() {
            let path = directory.join(disk.role.file_name(false));
            let metadata = fs::symlink_metadata(&path)
                .context("required filesystem snapshot disk is missing")?;
            ensure!(
                metadata.is_file()
                    && metadata.len() == disk.capacity
                    && metadata.mode() & 0o222 == 0,
                "filesystem snapshot disk is invalid: {}",
                path.display()
            );
            Some(path)
        } else {
            None
        };
        disks.push(FirecrackerFilesystemSnapshotDisk {
            role: disk.role,
            file,
            capacity_bytes: disk.capacity,
            capture: disk.capture.clone(),
        });
    }
    let base_image = directory.join("base.ext4");
    let base = fs::symlink_metadata(&base_image)?;
    ensure!(
        base.is_file() && base.mode() & 0o222 == 0,
        "filesystem snapshot base image is invalid"
    );
    Ok(FirecrackerFilesystemSnapshot {
        base_image,
        disks,
        _lease: lease,
    })
}

fn publish_capture(
    config: &FirecrackerConfig,
    temporary: &Path,
    manifest: &FilesystemManifest,
    manifest_bytes: &[u8],
) -> crate::SandboxResult<()> {
    fs::write(temporary.join("manifest.json"), manifest_bytes)?;
    let mut names: Vec<_> = manifest
        .disks
        .iter()
        .filter(|disk| disk.capture.has_file())
        .map(|disk| disk.role.file_name(false))
        .collect();
    names.extend(["base.ext4".to_owned(), "manifest.json".to_owned()]);
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    seal_snapshot_files(temporary, &names)?;
    capture_store::publish(
        temporary,
        &manifest.directory(config),
        &config.state_root.join("snapshot-budget.lock"),
        || enforce_snapshot_budget(config),
    )
}

async fn capture_disks(
    shared: &Arc<Shared>,
    source: &MachineRecord,
    manifest: FilesystemManifest,
    suspend: bool,
    attached: Option<Arc<AttachedDisks>>,
    parallelism: usize,
) -> crate::SandboxResult<(SnapshotPayload, SnapshotLease)> {
    let workspace_requirement = if suspend {
        shared.external_workspace_requirement(
            source,
            &sandbox_lifecycle_key(&manifest.metadata.sandbox_id),
        )?
    } else {
        None
    };
    let local_workspace =
        suspend && source.workspace_id.is_some() && workspace_requirement.is_none();
    let config = shared.config.clone();
    let machine_id = source.machine_id.clone();
    let root = jail_root(&config, &machine_id);
    let (config, root, mut manifest, temporary, staging_lease, paused) =
        tokio::task::spawn_blocking(move || {
            let (temporary, staging_lease) = manifest.staging_directory(&config)?;
            fs::hard_link(root.join("rootfs.ext4"), temporary.path().join("base.ext4"))?;
            let paused = pause_snapshot_source(&config, &root, &machine_id)?;
            Ok::<_, crate::SandboxError>((config, root, manifest, temporary, staging_lease, paused))
        })
        .await
        .map_err(anyhow::Error::from)??;
    let captured_disks = async {
        if let Some(disks) = &attached {
            disks.flush(parallelism).await?;
        }
        let jobs = manifest.metadata.layout.disk_roles().map(|role| {
            let attached = attached.clone();
            let attempt = manifest.metadata.key.clone();
            let name = role.file_name(false);
            let source = root.join(&name);
            let destination = temporary.path().join(&name);
            async move {
                tokio::task::spawn_blocking(move || {
                    if let Some(disk) = attached.as_ref().and_then(|disks| disks.disk(role)) {
                        return disk.capture(&attempt, &destination);
                    }
                    copy_sparse_reflink(&source, &destination)
                        .with_context(|| format!("capturing required filesystem disk {name}"))?;
                    Ok(DiskManifest {
                        role,
                        capacity: fs::metadata(&destination)?.len(),
                        capture: FirecrackerDiskCapture::CompleteFile,
                    })
                })
                .await?
            }
        });
        // Drain all jobs before reporting failure so rollback cannot race a provider capture.
        let mut disks = futures::stream::iter(jobs)
            .buffer_unordered(parallelism)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        disks.sort_unstable_by_key(|disk| disk.role);
        Ok::<_, anyhow::Error>(disks)
    }
    .await;
    tokio::task::spawn_blocking(move || {
        let captured = (|| {
            manifest.disks = captured_disks?;
            if local_workspace {
                manifest.metadata.source_workspace = Some(WorkspaceSource::from(&fs::metadata(
                    root.join(DiskRole::Workspace.file_name(false)),
                )?));
            }
            let payload = manifest.payload()?;
            if suspend {
                publish_capture(&config, temporary.path(), &manifest, &payload.bytes)?;
                if let Some(requirement) = workspace_requirement {
                    requirement.save()?;
                }
            }
            Ok(payload)
        })();
        let captured = match paused {
            Some(api) if !suspend || captured.is_err() => resume_snapshot_source(&api, captured),
            _ => captured,
        }
        .and_then(|payload| {
            if !suspend {
                publish_capture(&config, temporary.path(), &manifest, &payload.bytes)?;
            }
            Ok(payload)
        });
        match captured {
            Ok(payload) => Ok((payload, staging_lease)),
            Err(mut error) => {
                if let Some(attached) = attached {
                    for disk in &attached.disks {
                        if let Err(abort) = disk.owner.abort_capture(&manifest.metadata.key) {
                            error = error.context(format!(
                                "aborting filesystem capture {} for {:?}: {abort:#}",
                                manifest.metadata.key, disk.role
                            ));
                        }
                    }
                }
                drop(staging_lease);
                if let Err(cleanup) = capture_store::delete(&manifest.directory(&config)) {
                    error =
                        error.context(format!("deleting failed filesystem capture: {cleanup:#}"));
                }
                Err(error)
            }
        }
    })
    .await
    .map_err(anyhow::Error::from)?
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
    /// Pin the cached base to the staging directory, falling back to the exact
    /// digest of a locally materialized pinned image when available.
    pub async fn link_cached_filesystem_base_from_image(
        &self,
        payload: SnapshotPayload,
        image: Option<String>,
        destination: PathBuf,
    ) -> Result<bool> {
        let manifest = FilesystemManifest::from_payload(&payload)?;
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            let digest = &manifest.metadata.base_image_sha256;
            let cached = base_image_cache_path(&shared.config, digest);
            if !link_cached_base(&cached, &destination)? {
                let Some(image) = image else {
                    return Ok(false);
                };
                let Some(rootfs) = super::super::firecracker_image::cached_pinned_rootfs(
                    &shared.config.state_root,
                    &image,
                )?
                else {
                    return Ok(false);
                };
                validate_cached_base(&fs::symlink_metadata(&rootfs)?)?;
                if shared.base_image_digest(&rootfs)? != *digest {
                    return Ok(false);
                }
                let cached = cache_base_image(&shared.config, &rootfs, digest)?;
                fs::hard_link(cached, &destination)?;
            }
            File::open(
                destination
                    .parent()
                    .context("missing base staging directory")?,
            )?
            .sync_all()?;
            Ok(true)
        })
        .await?
    }

    /// Binds external drives by role. Pass a snapshot for restore, or no snapshot
    /// to attach provider-prepared drives on the sandbox's first boot.
    /// Unbound roles use local files. Incomplete snapshot disks require a binding.
    pub async fn register_filesystem_disk_bindings(
        &self,
        sandbox_id: SandboxId,
        snapshot: Option<SnapshotPayload>,
        bindings: Vec<FirecrackerFilesystemDiskBinding>,
    ) -> Result<FirecrackerFilesystemDisks> {
        let manifest = snapshot
            .as_ref()
            .map(FilesystemManifest::from_payload)
            .transpose()?;
        if let Some(manifest) = &manifest {
            ensure!(
                manifest.metadata.sandbox_id == sandbox_id
                    && !matches!(manifest.metadata.purpose, FilesystemPurpose::Template),
                "external filesystem disks belong to another sandbox"
            );
            ensure!(
                manifest.disks.iter().all(|disk| disk.capture.is_complete()
                    || bindings.iter().any(|binding| binding.role == disk.role)),
                "incomplete filesystem snapshot disk requires an external binding"
            );
        }
        // Opening a block device may wait on a partition scan served by this runtime.
        let (snapshot_key, disks) = tokio::task::spawn_blocking(move || {
            let disks = bindings
                .into_iter()
                .map(|binding| {
                    let saved = manifest
                        .as_ref()
                        .map(|manifest| {
                            manifest.disks.iter().find(|disk| disk.role == binding.role)
                        .context("external filesystem disk role is absent from the snapshot layout")
                        })
                        .transpose()?;
                    if let Some(DiskManifest {
                        capture: FirecrackerDiskCapture::ProviderSnapshot { reference },
                        ..
                    }) = saved
                    {
                        ensure!(
                            binding.device.restored_from() == Some(reference),
                            "external disk was restored from a different provider snapshot"
                        );
                    }
                    AttachedDisk::open(
                        binding.device,
                        binding.role,
                        saved.map(|disk| disk.capacity),
                    )
                })
                .collect::<Result<Vec<_>>>()?;
            Ok::<_, anyhow::Error>((manifest.map(|manifest| manifest.metadata.key), disks))
        })
        .await??;
        let _creation_guard = if snapshot_key.is_none() {
            Some(self.shared.lifecycle_locks.lock_sandbox(&sandbox_id).await)
        } else {
            None
        };
        let mut registered = self.shared.filesystem_disks.lock().unwrap();
        ensure!(
            !registered.contains_key(&sandbox_id),
            "sandbox already has external filesystem disks"
        );
        let disks = AttachedDisks::claim(snapshot_key, disks)?;
        registered.insert(sandbox_id.clone(), Arc::new(disks));
        Ok(FirecrackerFilesystemDisks {
            shared: Arc::clone(&self.shared),
            sandbox_id,
        })
    }

    /// Pin the local files and expose each disk's capture kind and provider references.
    pub async fn filesystem_snapshot(
        &self,
        payload: SnapshotPayload,
    ) -> Result<FirecrackerFilesystemSnapshot> {
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || {
            open_capture_manifest(&config, &FilesystemManifest::from_payload(&payload)?)
        })
        .await?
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
            manifest.metadata.sandbox_id == sandbox_id,
            "checkpoint belongs to another sandbox"
        );
        let Some(source) = manifest.metadata.source_workspace.as_ref() else {
            return Ok(false);
        };
        let Some(workspace) = manifest.metadata.layout.workspaces.first() else {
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
            let _capture = open_capture_manifest(&config, &manifest)?;
            remove_workspace_disk(&path, Some(&source))
        })
        .await?
    }

    /// Deletes the detached disk after destructive termination. The caller must
    /// own the sandbox lifecycle and have fenced any replacement allocation.
    pub async fn delete_detached_workspace(&self, sandbox_id: &str, name: &str) -> Result<()> {
        let guard = self.shared.lifecycle_locks.lock_sandbox(sandbox_id).await;
        let workspace = workspace_id(sandbox_id, name);
        let path = workspace_disk(&self.shared.config, &workspace);
        let marker = self.shared.workspace_restore_marker(sandbox_id);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            remove_workspace_disk(&path, None)?;
            match fs::read_to_string(&marker) {
                Ok(saved) if saved == workspace => clear_workspace_restore_requirement(&marker)?,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            Ok(())
        })
        .await?
    }

    /// Import one disk per captured role, then register the devices needed for restore.
    /// Referenced snapshots must be portable. The caller authenticates the payload
    /// and verifies its disk data. Input files must remain stable through import.
    pub async fn import_filesystem_snapshot_disks(
        &self,
        payload: SnapshotPayload,
        base_image: PathBuf,
        disks: Vec<(DiskRole, FirecrackerFilesystemImportDisk)>,
    ) -> crate::SandboxResult<SnapshotPayload> {
        self.import_filesystem_disks(
            FilesystemManifest::from_payload(&payload)?,
            base_image,
            disks,
        )
        .await
    }

    /// Import a sealed prepared filesystem for a new allocation. The caller
    /// authorizes the source and supplies the private disks for the target.
    pub async fn import_prepared_filesystem_fork(
        &self,
        sandbox_id: SandboxId,
        payload: SnapshotPayload,
        base_image: PathBuf,
        disks: Vec<(DiskRole, FirecrackerFilesystemImportDisk)>,
    ) -> crate::SandboxResult<SnapshotPayload> {
        let mut manifest = FilesystemManifest::from_payload(&payload)?;
        if sandbox_id == manifest.metadata.sandbox_id
            || !matches!(
                manifest.metadata.purpose,
                FilesystemPurpose::Checkpoint { original_key: None }
            )
            || manifest.metadata.source_workspace.is_some()
            || !manifest.complete()
        {
            return Err(anyhow!(
                "prepared filesystem fork requires a sealed source and a new sandbox ID"
            )
            .into());
        }
        manifest.metadata.sandbox_id = sandbox_id;
        manifest.metadata.purpose = FilesystemPurpose::PreparedFork;
        manifest.metadata.resource_grant = None;
        self.import_filesystem_disks(manifest, base_image, disks)
            .await
    }

    async fn import_filesystem_disks(
        &self,
        mut manifest: FilesystemManifest,
        base_image: PathBuf,
        disks: Vec<(DiskRole, FirecrackerFilesystemImportDisk)>,
    ) -> crate::SandboxResult<SnapshotPayload> {
        let mut by_role = BTreeMap::new();
        for (role, disk) in disks {
            if by_role.insert(role, disk).is_some() {
                return Err(anyhow!("duplicate filesystem import role: {role:?}").into());
            }
        }
        for saved in &manifest.disks {
            if !by_role.contains_key(&saved.role) {
                return Err(anyhow!("missing filesystem import role: {:?}", saved.role).into());
            }
        }
        if by_role.len() != manifest.disks.len()
            && let Some(role) = by_role
                .keys()
                .find(|role| !manifest.disks.iter().any(|saved| saved.role == **role))
        {
            return Err(anyhow!("unknown filesystem import role: {role:?}").into());
        }
        let config = self.shared.config.clone();
        tokio::task::spawn_blocking(move || {
            let previous_key = std::mem::replace(&mut manifest.metadata.key, new_capture_key());
            if let FilesystemPurpose::Checkpoint { original_key } = &mut manifest.metadata.purpose {
                original_key.get_or_insert(previous_key);
            }
            manifest.metadata.source_workspace = None;
            let (temporary, _staging_lease) = manifest.staging_directory(&config)?;
            prepare_imported_base(
                &config,
                &base_image,
                &manifest.metadata.base_image_sha256,
                &temporary.path().join("base.ext4"),
            )?;
            for saved in &mut manifest.disks {
                let disk = by_role
                    .remove(&saved.role)
                    .with_context(|| format!("missing filesystem import role: {:?}", saved.role))?;
                let name = saved.role.file_name(false);
                let capture = &mut saved.capture;
                let file = match disk {
                    FirecrackerFilesystemImportDisk::CapturedFile(file) => Some(file),
                    FirecrackerFilesystemImportDisk::ProviderReference => None,
                    FirecrackerFilesystemImportDisk::CompleteFile(file) => {
                        *capture = FirecrackerDiskCapture::CompleteFile;
                        Some(file)
                    }
                    FirecrackerFilesystemImportDisk::CallerManagedFile(file) => {
                        *capture = FirecrackerDiskCapture::CallerManagedFile;
                        Some(file)
                    }
                };
                if capture.references().iter().any(|reference| {
                    reference.durability == FirecrackerSnapshotDurability::WorkerLocal
                }) {
                    return Err(anyhow::anyhow!(
                        "worker-local disk snapshots cannot be imported on another worker"
                    )
                    .into());
                }
                if capture.has_file() != file.is_some() {
                    return Err(anyhow::anyhow!(
                        "filesystem import file does not match its capture kind: {name}"
                    )
                    .into());
                }
                if let Some(file) = file {
                    if fs::metadata(&file)?.len() != saved.capacity {
                        return Err(anyhow::anyhow!(
                            "filesystem import disk size does not match: {name}"
                        )
                        .into());
                    }
                    copy_sparse_reflink(&file, &temporary.path().join(name))?;
                }
            }
            if matches!(manifest.metadata.purpose, FilesystemPurpose::Template)
                && !manifest.complete()
            {
                return Err(
                    anyhow!("filesystem templates require complete local disk captures").into(),
                );
            }
            let payload = manifest.payload()?;
            publish_capture(&config, temporary.path(), &manifest, &payload.bytes)?;
            Ok::<_, crate::SandboxError>(payload)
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
        self.with_acquisition(async |acquisition| {
            self.egress
                .acquire(
                    crate::egress::AcquisitionMode::Restore,
                    request.clone(),
                    self.external_proxy.as_ref(),
                    |policy| async move { self.egress_transport(&policy).await },
                    |egress| {
                        self.acquire_filesystem_request(
                            FirecrackerRequest {
                                sandbox: request,
                                egress_proxy: egress.as_ref().map(|egress| egress.endpoints()),
                            },
                            payload,
                            egress,
                            acquisition,
                        )
                    },
                    std::future::ready(Ok(())),
                )
                .await
                .map(|handle| handle as Arc<dyn ManagedSandboxHandle>)
        })
        .await
    }

    pub(in crate::sandbox_provider) async fn acquire_filesystem_request(
        &self,
        request: FirecrackerRequest,
        payload: SnapshotPayload,
        egress: Option<Arc<SandboxEgress>>,
        acquisition: Arc<AcquisitionGuard>,
    ) -> SandboxResult<FirecrackerSandboxHandle> {
        let backend = self.clone();
        tokio::spawn(
            async move {
                backend
                    .restore_filesystem(request, payload, egress, &acquisition)
                    .await
            }
            .in_current_span(),
        )
        .await
        .map_err(anyhow::Error::from)?
    }

    async fn restore_filesystem(
        &self,
        request: FirecrackerRequest,
        payload: SnapshotPayload,
        egress: Option<Arc<SandboxEgress>>,
        acquisition: &AcquisitionGuard,
    ) -> SandboxResult<FirecrackerSandboxHandle> {
        let manifest = FilesystemManifest::from_payload(&payload)?;
        if request.lifecycle.idle_ttl.is_none() {
            return Err(anyhow::anyhow!("filesystem restore requires a warm sandbox").into());
        }
        let prepared_fork = matches!(manifest.metadata.purpose, FilesystemPurpose::PreparedFork);
        if prepared_fork
            && (manifest.metadata.sandbox_id != request.sandbox_id
                || request.provider_state.is_some())
        {
            return Err(anyhow!("prepared filesystem belongs to a different allocation").into());
        }
        let attached = self
            .shared
            .filesystem_disks
            .lock()
            .expect("filesystem disks poisoned")
            .get(&request.sandbox_id)
            .cloned();
        if manifest.disks.iter().any(|disk| {
            !disk.capture.is_complete()
                && attached
                    .as_ref()
                    .is_none_or(|bound| bound.disk(disk.role).is_none())
        }) {
            return Err(
                anyhow::anyhow!("partial filesystem snapshot requires external disks").into(),
            );
        }
        if attached
            .as_ref()
            .is_some_and(|disks| disks.snapshot_key.as_deref() != Some(&manifest.metadata.key))
        {
            return Err(
                anyhow::anyhow!("external disks belong to another filesystem snapshot").into(),
            );
        }
        let template = matches!(manifest.metadata.purpose, FilesystemPurpose::Template);
        if !((template
            && manifest.metadata.layout.workdir == request.spec.default_workdir
            && manifest.metadata.layout.mounts.is_empty()
            && manifest.metadata.layout.workspaces.is_empty())
            || (!template
                && FilesystemLayout::from_spec(&request.spec) == manifest.metadata.layout))
        {
            return Err(anyhow::anyhow!("filesystem restore mount layout does not match").into());
        }
        let mut resolved = prepare_request(request)?;
        validate_resource_shape(resolved.spec.resources.unwrap_or_default())?;
        let resource_grant = manifest.metadata.resource_grant;
        let checkpoint_key = match &manifest.metadata.purpose {
            FilesystemPurpose::Checkpoint {
                original_key: Some(key),
            } => key,
            _ => &manifest.metadata.key,
        }
        .clone();
        let shared = Arc::clone(&self.shared);
        let (capture, image) = tokio::task::spawn_blocking(move || {
            let capture = open_capture_manifest(&shared.config, &manifest)?;
            let digest = manifest.metadata.base_image_sha256;
            let image = cache_base_image(&shared.config, &capture.base_image, &digest)?;
            let identity = base_image_identity(&image)?;
            shared
                .base_image_digests
                .lock()
                .expect("image digest cache poisoned")
                .insert(identity, digest);
            Ok::<_, anyhow::Error>((Arc::new(capture), image))
        })
        .await
        .map_err(anyhow::Error::from)??;
        resolved.sandbox.spec.image = image
            .to_str()
            .context("cached base path is not UTF-8")?
            .to_owned();
        let spec_hash = sandbox_spec_hash(&resolved.spec);
        let id = machine_id(&resolved.sandbox_id, &spec_hash);
        let _lifecycle_guard = self
            .shared
            .lifecycle_locks
            .lock_sandbox(&resolved.sandbox_id)
            .await;
        let family = sandbox_lifecycle_key(&resolved.sandbox_id);
        let marker = workspace_restore_marker(&self.shared.config.state_root, &family);
        let workspace = resolved
            .spec
            .durable_file_systems
            .first()
            .map(|workspace| workspace_id(&resolved.sandbox_id, &workspace.name));
        if prepared_fork {
            if tokio::fs::try_exists(&marker).await?
                || !self
                    .shared
                    .machine_family(&resolved.sandbox_id)
                    .await?
                    .is_empty()
            {
                return Err(anyhow!("prepared filesystem fork target already has state").into());
            }
            if let Some(workspace) = &workspace
                && tokio::fs::try_exists(workspace_disk(&self.shared.config, workspace)).await?
            {
                return Err(
                    anyhow!("prepared filesystem fork target already has a workspace").into(),
                );
            }
        }
        let validate_workspace = |saved: &str| {
            if template || workspace.as_deref() != Some(saved) {
                return Err(crate::SandboxFailure::InvalidRequest {
                    message: "filesystem checkpoint must restore the external workspace".into(),
                });
            }
            Ok(())
        };
        let mut needs_recovery = match tokio::fs::read_to_string(&marker).await {
            Ok(saved) => {
                validate_workspace(&saved)?;
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        self.shared.finish_machine_teardown(&id).await?;
        for record in self.shared.machine_family(&resolved.sandbox_id).await? {
            if self.shared.machine_teardown_pending(&record.machine_id) {
                self.shared
                    .finish_machine_teardown(&record.machine_id)
                    .await?;
            } else if needs_recovery
                && record.machine_id == id
                && record.spec_hash == spec_hash
                && record.workspace_id == workspace
                && !record.is_external_disk(DiskRole::Workspace)
                && let Some(recovery) = &record.workspace_recovery
                && recovery.checkpoint_key == checkpoint_key
                && self.shared.uncommitted_allocation(&id).is_none()
                && !self.shared.has_active_filesystem_disks(&id)
            {
                // The controller lock excludes an earlier controller. The persisted
                // intent and slot identity distinguish its unfinished restore from a
                // live VM that merely shares the sandbox's recovery marker.
                recovery
                    .verify_slot(&self.shared.config.state_root, &record)
                    .await?;
                self.shared.teardown_machine(&id, Some(record)).await?;
            } else if record.has_external_disks()
                && (!needs_recovery || record.workspace_recovery.is_none())
                && !self.shared.has_active_filesystem_disks(&record.machine_id)
                && self
                    .shared
                    .uncommitted_allocation(&record.machine_id)
                    .is_none()
                && observe_machine_process(&self.shared.pid_path(&record.machine_id))?
                    == Some(false)
            {
                if let Some(requirement) = self
                    .shared
                    .external_workspace_requirement(&record, &family)?
                {
                    validate_workspace(&requirement.workspace)?;
                    requirement.save_async().await?;
                    needs_recovery = true;
                }
                self.shared
                    .cleanup_machine(&record.machine_id, true)
                    .await?;
            } else {
                return Err(anyhow!("filesystem restore target already has an allocation").into());
            }
        }
        let reservation = self.shared.reserve_machine_capacity(&id).await?;
        let external_disks = attached
            .as_ref()
            .map_or_else(Vec::new, |disks| disks.roles());
        let recovery = (needs_recovery && !external_disks.contains(&DiskRole::Workspace))
            .then_some(SnapshotMachineRecord::WorkspaceRecovery(checkpoint_key));
        let (record, claim) = self
            .shared
            .new_machine_record(
                &resolved,
                &id,
                &spec_hash,
                recovery,
                resource_grant,
                external_disks,
            )
            .await?;
        acquisition.arm(
            &record,
            claim,
            Some(StagedRestore {
                workspace_marker: needs_recovery.then_some(marker),
                ..Default::default()
            }),
        );
        let result = async {
            if let Some(attached) = &attached {
                self.shared
                    .active_filesystem_disks
                    .lock()
                    .expect("filesystem disks poisoned")
                    .insert(id.clone(), Arc::clone(attached));
            }
            let config = self.shared.config.clone();
            let request_for_disks = resolved.clone();
            let capture_for_disks = Arc::clone(&capture);
            let (record, disks) = tokio::task::spawn_blocking(move || {
                let disks = install_disks(
                    &config,
                    &record,
                    &request_for_disks,
                    &capture_for_disks,
                    template,
                    attached.as_deref(),
                )?;
                Ok::<_, anyhow::Error>((record, disks))
            })
            .await
            .map_err(anyhow::Error::from)??;
            let preparation = if template {
                DiskPreparation::Fresh
            } else {
                DiskPreparation::Staged
            };
            let mut handle = self
                .acquire_resolved_locked(
                    resolved,
                    spec_hash,
                    id,
                    ResolvedAcquisition::Restore {
                        capacity: reservation,
                        preparation,
                        record: Box::new(record),
                    },
                    acquisition,
                )
                .await?;
            if let Some(egress) = egress {
                self.shared
                    .initialize_egress_locked(&mut handle, egress)
                    .await?;
            }
            if !disks.targets.is_empty() {
                #[cfg(all(test, target_os = "linux"))]
                let remove_disk = self
                    .shared
                    .remove_disk_before_restore_commit
                    .swap(false, Ordering::Relaxed);
                tokio::task::spawn_blocking(move || {
                    #[cfg(all(test, target_os = "linux"))]
                    if remove_disk {
                        let (staged, _) =
                            disks.targets.last().context("missing staged test disk")?;
                        fs::remove_file(staged).context("removing staged disk for restore test")?;
                    }
                    disks
                        .commit()
                        .context("committing restored Firecracker disks")
                })
                .await
                .map_err(anyhow::Error::from)??;
            }
            Ok(handle)
        }
        .await;
        acquisition.finish_restore(result)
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
        let persisted = entry.is_none();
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
        if template && source.has_external_disks() {
            return Err(anyhow::anyhow!(
                "external filesystem disks cannot be captured as a template"
            )
            .into());
        }
        let attached = shared.attached_disks(&source).await?;
        if persisted {
            shared
                .validate_persisted_local_disks(&request, &source)
                .await?;
        }
        let layout = FilesystemLayout::from_spec(&request.spec);
        let sync_count = layout.sync_paths().count();
        let work = layout.disk_roles().count().max(sync_count);
        // Keep capacity through sync, flush, and capture. A paused VM never waits
        // for another permit, even when the worker can run only one job.
        let permits = reserve_capture_slots(&CAPTURE_SLOTS, work).await?;
        let parallelism = permits.len();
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
            .buffer_unordered(parallelism.min(sync_count))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<()>>()
            .context("syncing filesystem capture source")?;
        }
        let capture_shared = Arc::clone(&shared);
        let source_for_capture = source.clone();
        let manifest = tokio::task::spawn_blocking(move || {
            Ok::<_, anyhow::Error>(FilesystemManifest {
                metadata: FilesystemManifestMetadata {
                    resource_grant: source_for_capture.live_resource_grant()?,
                    purpose: if template {
                        FilesystemPurpose::Template
                    } else {
                        FilesystemPurpose::Checkpoint { original_key: None }
                    },
                    key: new_capture_key(),
                    sandbox_id: request.sandbox_id,
                    base_image_sha256: capture_shared.base_image_digest(
                        &jail_root(&capture_shared.config, &source_for_capture.machine_id)
                            .join("rootfs.ext4"),
                    )?,
                    layout,
                    source_workspace: None,
                },
                disks: Vec::new(),
            })
        })
        .await
        .map_err(anyhow::Error::from)??;
        let (payload, _capture_lease) =
            capture_disks(&shared, &source, manifest, suspend, attached, parallelism).await?;
        drop(permits);
        if suspend {
            // The capture is published and the source is paused. Cleanup can
            // be retried independently if exit cannot be confirmed.
            let machine_id = source.machine_id.clone();
            if let Err(error) = shared.teardown_machine(&machine_id, Some(source)).await {
                tracing::warn!(%machine_id, %error, "cleanup after filesystem suspension failed");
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
            Ok(
                FilesystemManifest::from_wire(capture_store::read_manifest(directory)?)?
                    .directory(config),
            )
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

pub enum FirecrackerFilesystemImportDisk {
    /// Supply a file with the capture kind recorded in the payload.
    CapturedFile(PathBuf),
    /// Preserve the provider snapshot reference recorded in the payload.
    ProviderReference,
    /// Supply a fully materialized disk, including ranges missing in the captured file.
    CompleteFile(PathBuf),
    /// Supply a partial file whose missing ranges are tracked by the caller.
    CallerManagedFile(PathBuf),
}

fn prepare_imported_base(
    config: &FirecrackerConfig,
    source: &Path,
    digest: &str,
    target: &Path,
) -> Result<()> {
    let cached = base_image_cache_path(config, digest);
    if link_cached_base(&cached, target)? {
        return Ok(());
    }
    copy_sparse_reflink(source, target)?;
    ensure!(
        super::super::firecracker_image::sha256_hex_of_file(target)? == digest,
        "filesystem import base image does not match"
    );
    fs::set_permissions(target, Permissions::from_mode(0o444))?;
    cache_base_image(config, target, digest)?;
    fs::remove_file(target)?;
    fs::hard_link(cached, target).context("linking cached filesystem base")?;
    Ok(())
}

fn link_cached_base(cached: &Path, target: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(cached) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    validate_cached_base(&metadata)?;
    fs::hard_link(cached, target).context("linking cached filesystem base")?;
    Ok(true)
}

fn validate_cached_base(metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file() && metadata.mode() & 0o222 == 0,
        "cached filesystem base is invalid"
    );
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
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            validate_cached_base(&fs::symlink_metadata(&cached)?)?;
        }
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
    timeout: Duration,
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
    // Workspace installation already runs on the blocking pool. Use the
    // runtime's process pipes here so output and exit share the same deadline.
    tokio::runtime::Handle::current().block_on(async {
        let mut child = tokio::process::Command::from(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("running {program}"))?;
        let stdout = child.stdout.take().expect("workspace tool stdout is piped");
        let stderr = child.stderr.take().expect("workspace tool stderr is piped");
        let output = tokio::time::timeout(timeout, async {
            tokio::try_join!(
                child.wait(),
                workspace_tool_output(stdout),
                workspace_tool_output(stderr)
            )
        })
        .await
        .with_context(|| format!("{program} timed out after {timeout:?}"))
        .and_then(|output| output.with_context(|| format!("waiting for {program}")));
        if output.is_err() {
            let killed = child.start_kill();
            child
                .wait()
                .await
                .with_context(|| format!("reaping {program}"))?;
            killed.with_context(|| format!("stopping {program}"))?;
        }
        let (status, stdout, stderr) = output?;
        ensure!(
            status
                .code()
                .is_some_and(|code| allowed_status.contains(&code)),
            "{program} failed for the staged Firecracker workspace ({status}): {}{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        );
        Ok(())
    })
}

#[cfg(target_os = "linux")]
async fn workspace_tool_output(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
) -> std::io::Result<Vec<u8>> {
    const MAX_DIAGNOSTIC_BYTES: u64 = 16 * 1024;
    let mut output = Vec::new();
    (&mut pipe)
        .take(MAX_DIAGNOSTIC_BYTES)
        .read_to_end(&mut output)
        .await?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(output)
}

#[cfg(target_os = "linux")]
fn grow_workspace(
    path: &Path,
    size: u64,
    uid: u32,
    external: Option<(u64, &AttachedDisk)>,
    timeout: Duration,
) -> Result<()> {
    let device;
    let path = if let Some((original, identity)) = external {
        let capacity = identity.capacity;
        ensure!(
            capacity == size.max(original),
            "external workspace has the wrong capacity"
        );
        if capacity == original {
            return Ok(());
        }
        device = path.with_file_name(DiskRole::Workspace.file_name(true));
        device.as_path()
    } else {
        if fs::metadata(path)?.len() >= size {
            return Ok(());
        }
        path
    };
    let disk = OpenOptions::new().read(true).write(true).open(path)?;
    if let Some((_, identity)) = external {
        identity.validate_device(&disk)?;
    }
    // The parsers operate on guest-controlled data. Give the VM's unprivileged
    // UID access to this copy via an open descriptor, leaving the parent private.
    chown(path, Some(uid), Some(uid))?;
    run_workspace_tool(&disk, uid, "e2fsck", &["-pf"], &[0, 1], timeout)?;
    if external.is_none() {
        disk.set_len(size)?;
    }
    run_workspace_tool(&disk, uid, "resize2fs", &[], &[0], timeout)
}

#[cfg(not(target_os = "linux"))]
fn grow_workspace(
    _path: &Path,
    _size: u64,
    _uid: u32,
    _external: Option<(u64, &AttachedDisk)>,
    _timeout: Duration,
) -> Result<()> {
    bail!("Firecracker workspace growth requires Linux")
}

fn install_disks(
    config: &FirecrackerConfig,
    record: &MachineRecord,
    request: &FirecrackerRequest,
    capture: &FirecrackerFilesystemSnapshot,
    template: bool,
    attached: Option<&AttachedDisks>,
) -> Result<InstalledDisks> {
    let root = jail_root(config, &record.machine_id);
    fs::create_dir_all(&root)?;
    let roles = disk_roles(
        !template && record.workspace_id.is_some(),
        if template {
            0
        } else {
            request.spec.mounts.len()
        },
    );
    ensure!(
        capture.disks.iter().map(|disk| disk.role).eq(roles),
        "capture disks differ from restore layout"
    );
    let targets = capture
        .disks
        .iter()
        .map(|disk| {
            let target = if record.is_external_disk(disk.role) {
                None
            } else {
                match disk.role {
                    DiskRole::Overlay => None,
                    DiskRole::Workspace => record
                        .workspace_id
                        .as_ref()
                        .map(|workspace| workspace_disk(config, workspace)),
                    DiskRole::Resource(index) => Some(resource_disk(
                        config,
                        request.scope,
                        &request.spec.mounts[index].host_path,
                    )?),
                }
            };
            Ok((root.join(disk.role.file_name(false)), target))
        })
        .collect::<Result<Vec<_>>>()?;
    let locks = lock_restore_destinations(&targets)?;
    let mut installed = InstalledDisks {
        targets: Vec::new(),
        _locks: locks,
    };
    let host_uid = jailer_uid(config, record)?;
    for (source, (jailed, target)) in capture.disks.iter().zip(targets) {
        if jailed.try_exists()? {
            fs::remove_file(&jailed)?;
        }
        let external = attached.and_then(|set| set.disk(source.role));
        let has_file = external.is_none_or(|disk| disk.backing.is_some());
        if let Some(disk) = external {
            disk.install(&root, host_uid)?;
        } else {
            ensure!(
                source.capture.is_complete(),
                "incomplete disk requires an external binding"
            );
            let file = source
                .file
                .as_ref()
                .context("complete snapshot disk file is missing")?;
            copy_sparse_reflink(file, &jailed)?;
            fs::set_permissions(&jailed, Permissions::from_mode(0o600))?;
        }
        if source.role == DiskRole::Workspace
            && let Some(size) = request.spec.durable_file_systems[0].size_bytes
        {
            grow_workspace(
                &jailed,
                size.get(),
                host_uid,
                external.map(|disk| (source.capacity_bytes, disk)),
                Duration::from_millis(config.timeouts.guest_request_timeout_ms),
            )?;
        }
        if has_file {
            File::open(&jailed)?.sync_all()?;
        }
        if let Some(target) = target {
            installed.targets.push((jailed, target));
        }
    }
    File::open(root)?.sync_all()?;
    Ok(installed)
}

#[cfg(target_os = "linux")]
fn install_block_device(source: &Path, target: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;
    let metadata = fs::metadata(source)?;
    ensure!(
        metadata.file_type().is_block_device(),
        "external disk is not a block device"
    );
    let path = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    if unsafe { libc::mknod(path.as_ptr(), libc::S_IFBLK | 0o600, metadata.rdev()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    chown(target, Some(uid), Some(uid))?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_block_device(_source: &Path, _target: &Path, _uid: u32) -> Result<()> {
    bail!("external Firecracker block devices require a Linux host")
}

#[cfg(test)]
#[path = "firecracker_filesystem_tests.rs"]
pub(super) mod tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "firecracker_external_disk_tests.rs"]
mod external_disk_tests;
