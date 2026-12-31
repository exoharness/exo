use super::super::tests::{native_request, shell};
use super::tests::{captured_file, materialized_imports, native_config};
use super::*;
use crate::SnapshotKind;
use std::os::unix::fs::FileTypeExt;
use std::sync::atomic::{AtomicBool, AtomicUsize};

// A real block device supplies bytes missing from the sparse backing file.
// This exercises jail attachment and capture ownership without a ublk daemon.
struct LoopDisk {
    backing: PathBuf,
    full: PathBuf,
    device: PathBuf,
    capacity: u64,
    complete: AtomicBool,
    fail: AtomicBool,
    captures: AtomicUsize,
}

fn attach_loop(path: &Path) -> Result<PathBuf> {
    let output = Command::new("losetup")
        .args(["--find", "--show"])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "losetup: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

impl LoopDisk {
    fn new(directory: &Path, index: usize, source: &Path) -> Result<Arc<Self>> {
        let full = directory.join(format!("loop-{index}.ext4"));
        copy_sparse_reflink(source, &full)?;
        fs::set_permissions(&full, Permissions::from_mode(0o600))?;
        let backing = directory.join(format!("partial-{index}.ext4"));
        let capacity = fs::metadata(source)?.len();
        File::create(&backing)?.set_len(capacity)?;
        Ok(Arc::new(Self {
            device: attach_loop(&full)?,
            backing,
            full,
            capacity,
            complete: AtomicBool::new(false),
            fail: AtomicBool::new(false),
            captures: AtomicUsize::new(0),
        }))
    }
}

struct SnapshotOnlyDisk {
    device: PathBuf,
    alias: PathBuf,
    image: PathBuf,
    store: PathBuf,
    source: Option<FirecrackerProviderSnapshot>,
    capacity: u64,
    detaches: AtomicUsize,
    fail: AtomicBool,
    oversized: AtomicBool,
    attempts: StdMutex<Vec<String>>,
    staged_overlay: StdMutex<Option<PathBuf>>,
    copied_overlay_on_abort: AtomicBool,
}

impl SnapshotOnlyDisk {
    fn new(
        source_file: &Path,
        store: &Path,
        source: Option<FirecrackerProviderSnapshot>,
    ) -> Result<Arc<Self>> {
        let image = store.join(new_capture_key());
        copy_sparse_reflink(source_file, &image)?;
        fs::set_permissions(&image, Permissions::from_mode(0o600))?;
        let capacity = fs::metadata(&image)?.len();
        let device = attach_loop(&image)?;
        let alias = image.with_extension("device");
        let disk = Arc::new(Self {
            device,
            alias,
            image,
            store: store.into(),
            source,
            capacity,
            detaches: AtomicUsize::new(0),
            fail: AtomicBool::new(false),
            oversized: AtomicBool::new(false),
            attempts: StdMutex::new(Vec::new()),
            staged_overlay: StdMutex::default(),
            copied_overlay_on_abort: AtomicBool::new(false),
        });
        std::os::unix::fs::symlink(&disk.device, &disk.alias)?;
        Ok(disk)
    }
}

impl FirecrackerFilesystemDisk for SnapshotOnlyDisk {
    fn device_path(&self) -> &Path {
        &self.alias
    }

    fn capacity_bytes(&self) -> u64 {
        self.capacity
    }

    fn restored_from(&self) -> Option<&FirecrackerProviderSnapshot> {
        self.source.as_ref()
    }

    fn capture(&self, attempt_id: &str, destination: &Path) -> Result<FirecrackerDiskCapture> {
        self.attempts.lock().unwrap().push(attempt_id.to_owned());
        *self.staged_overlay.lock().unwrap() = Some(destination.with_file_name("overlay.ext4"));
        let mut id = format!("{attempt_id}/{}", new_capture_key());
        let snapshot = self.store.join("captures").join(&id);
        fs::create_dir_all(snapshot.parent().context("provider attempt directory")?)?;
        copy_sparse_reflink(&self.image, &snapshot)?;
        fs::set_permissions(&snapshot, Permissions::from_mode(0o444))?;
        ensure!(
            !self.fail.swap(false, Ordering::SeqCst),
            "injected provider capture failure"
        );
        if self.oversized.swap(false, Ordering::SeqCst) {
            id.push_str(&"x".repeat(capture_store::MAX_MANIFEST_BYTES));
        }
        Ok(FirecrackerDiskCapture::ProviderSnapshot {
            reference: FirecrackerProviderSnapshot {
                provider: "test".into(),
                id,
                durability: FirecrackerSnapshotDurability::CrossWorker,
            },
        })
    }

    fn abort_capture(&self, attempt_id: &str) -> Result<()> {
        self.copied_overlay_on_abort.store(
            self.staged_overlay
                .lock()
                .unwrap()
                .take()
                .is_some_and(|path| path.is_file()),
            Ordering::SeqCst,
        );
        remove_directory_if_present(&self.store.join("captures").join(attempt_id))
    }

    fn detach(&self) {
        assert_eq!(self.detaches.fetch_add(1, Ordering::SeqCst), 0);
        run_checked("losetup", &["--detach", &self.device.to_string_lossy()])
            .expect("detach provider device");
    }
}

impl Drop for SnapshotOnlyDisk {
    fn drop(&mut self) {
        if self.detaches.load(Ordering::SeqCst) == 0 {
            self.detach();
        }
    }
}

struct DeviceAlias {
    path: PathBuf,
    disk: Arc<SnapshotOnlyDisk>,
}

impl FirecrackerFilesystemDisk for DeviceAlias {
    fn device_path(&self) -> &Path {
        &self.path
    }

    fn capacity_bytes(&self) -> u64 {
        self.disk.capacity_bytes()
    }

    fn capture(&self, attempt_id: &str, destination: &Path) -> Result<FirecrackerDiskCapture> {
        self.disk.capture(attempt_id, destination)
    }

    fn abort_capture(&self, attempt_id: &str) -> Result<()> {
        self.disk.abort_capture(attempt_id)
    }

    fn detach(&self) {
        self.disk.detach();
    }
}

impl FirecrackerFilesystemDisk for LoopDisk {
    fn backing_file(&self) -> Option<&Path> {
        Some(&self.backing)
    }
    fn device_path(&self) -> &Path {
        &self.device
    }
    fn capacity_bytes(&self) -> u64 {
        self.capacity
    }
    fn capture(&self, _attempt_id: &str, destination: &Path) -> Result<FirecrackerDiskCapture> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        ensure!(
            !self.fail.swap(false, Ordering::SeqCst),
            "injected disk capture failure"
        );
        let complete = self.complete.load(Ordering::SeqCst);
        copy_sparse_reflink(
            if complete { &self.full } else { &self.backing },
            destination,
        )?;
        Ok(if complete {
            FirecrackerDiskCapture::CompleteFile
        } else {
            FirecrackerDiskCapture::PartialFile {
                dependencies: vec![FirecrackerProviderSnapshot {
                    provider: "loop-test".into(),
                    id: "parent".into(),
                    durability: FirecrackerSnapshotDurability::WorkerLocal,
                }],
            }
        })
    }

    fn abort_capture(&self, _attempt_id: &str) -> Result<()> {
        Ok(())
    }
}

impl Drop for LoopDisk {
    fn drop(&mut self) {
        if let Err(error) = run_checked("losetup", &["--detach", &self.device.to_string_lossy()]) {
            eprintln!("loop device cleanup: {error:#}");
        }
        if let Err(error) = fs::remove_file(&self.backing) {
            eprintln!("backing cleanup: {error}");
        }
    }
}

fn config(root: &Path, image: &str) -> FirecrackerConfig {
    native_config(root.join("s"), image)
}

async fn with_native_backend(
    prefix: &str,
    test: impl AsyncFnOnce(&FirecrackerSandboxBackend, &FirecrackerConfig, &Path, &str) -> Result<()>,
) -> Result<()> {
    let temp = tempfile::Builder::new().prefix(prefix).tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = config(temp.path(), &image);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let result = test(&backend, &config, temp.path(), &image).await;
    let cleanup = backend.terminate_all().await;
    result?;
    cleanup?;
    Ok(())
}

#[track_caller]
fn assert_detach_count(disks: &[Arc<SnapshotOnlyDisk>], expected: usize) {
    for disk in disks {
        assert_eq!(
            disk.detaches.load(Ordering::SeqCst),
            expected,
            "{}",
            disk.alias.display()
        );
    }
}

#[track_caller]
fn assert_error_contains<T, E: std::fmt::Display>(
    result: Result<T, E>,
    expected: &str,
) -> Result<()> {
    let error = result
        .err()
        .with_context(|| format!("expected {expected:?}, but the operation succeeded"))?;
    assert!(
        error.to_string().contains(expected),
        "expected {expected:?}: {error:#}"
    );
    Ok(())
}

async fn local_checkpoint(
    backend: &FirecrackerSandboxBackend,
    request: &SandboxRequest,
    script: &str,
) -> Result<SnapshotPayload> {
    let source = backend.acquire(request.clone()).await?;
    shell(&source, script).await?;
    Ok(backend
        .suspend(request.clone(), SnapshotKind::Filesystem)
        .await?)
}

fn binding(role: DiskRole, device: &Arc<SnapshotOnlyDisk>) -> FirecrackerFilesystemDiskBinding {
    FirecrackerFilesystemDiskBinding {
        role,
        device: device.clone(),
    }
}

fn add_local_resource(request: &mut SandboxRequest) -> Result<()> {
    let mut mount = request.spec.mounts[0].clone();
    let directory = mount.host_path.with_file_name("local");
    fs::create_dir(&directory)?;
    copy_sparse_reflink(
        &mount.host_path.join("volume.ext4"),
        &directory.join("volume.ext4"),
    )?;
    mount.host_path = directory;
    mount.guest_path = "/local".into();
    request.spec.mounts.push(mount);
    Ok(())
}

fn by_capture_order<T>(
    snapshot: &SnapshotPayload,
    values: impl IntoIterator<Item = T>,
) -> Result<Vec<(DiskRole, T)>> {
    let manifest = FilesystemManifest::from_payload(snapshot)?;
    let values = values.into_iter().collect::<Vec<_>>();
    ensure!(
        manifest.disks.len() == values.len(),
        "test disk set does not match the snapshot"
    );
    Ok(manifest
        .disks
        .into_iter()
        .map(|disk| disk.role)
        .zip(values)
        .collect())
}

async fn register_fixture_disks(
    backend: &FirecrackerSandboxBackend,
    sandbox_id: SandboxId,
    snapshot: SnapshotPayload,
    devices: Vec<Arc<dyn FirecrackerFilesystemDisk>>,
) -> Result<FirecrackerFilesystemDisks> {
    let bindings = by_capture_order(&snapshot, devices)?
        .into_iter()
        .map(|(role, device)| FirecrackerFilesystemDiskBinding { role, device })
        .collect();
    backend
        .register_filesystem_disk_bindings(sandbox_id, Some(snapshot), bindings)
        .await
}

async fn register_loop_disks(
    backend: &FirecrackerSandboxBackend,
    sandbox_id: &SandboxId,
    snapshot: SnapshotPayload,
    base_image: PathBuf,
    disks: &[Arc<LoopDisk>],
) -> Result<(SnapshotPayload, FirecrackerFilesystemDisks)> {
    let imports = by_capture_order(
        &snapshot,
        disks
            .iter()
            .map(|disk| FirecrackerFilesystemImportDisk::CallerManagedFile(disk.backing.clone())),
    )?;
    let partial = backend
        .import_filesystem_snapshot_disks(snapshot, base_image, imports)
        .await?;
    let owners = disks
        .iter()
        .cloned()
        .map(|disk| disk as Arc<dyn FirecrackerFilesystemDisk>)
        .collect();
    let registration =
        register_fixture_disks(backend, sandbox_id.clone(), partial.clone(), owners).await?;
    Ok((partial, registration))
}

async fn restored_machine(
    backend: &FirecrackerSandboxBackend,
    handle: &dyn ManagedSandboxHandle,
) -> Result<MachineRecord> {
    let state = parse_provider_state(&handle.provider_state().context("provider state")?)?;
    backend
        .shared
        .load_machine_record(&state.machine_id)
        .await?
        .context("machine record")
}

#[tokio::test]
#[ignore = "requires Linux root, KVM and XFS TMPDIR"]
async fn native_filesystem_import_restores_reversed_resources() -> Result<()> {
    with_native_backend("i", async |backend, config, _root, image| {
        let mut request = native_request(config, "reverse-import", image)?;
        add_local_resource(&mut request)?;
        let snapshot = local_checkpoint(
            backend,
            &request,
            "printf first > /repo/proof; printf second > /local/proof",
        )
        .await?;
        let view = backend.filesystem_snapshot(snapshot.clone()).await?;
        let imports = || {
            view.disks
                .iter()
                .rev()
                .map(|disk| {
                    let path = disk.file.clone().context("missing local capture")?;
                    Ok((
                        disk.role,
                        FirecrackerFilesystemImportDisk::CapturedFile(path),
                    ))
                })
                .collect::<Result<Vec<_>>>()
        };
        let import = |disks| {
            backend.import_filesystem_snapshot_disks(
                snapshot.clone(),
                view.base_image.clone(),
                disks,
            )
        };
        let mut duplicate = imports()?;
        duplicate[0].0 = duplicate[1].0;
        assert_error_contains(import(duplicate).await, "duplicate filesystem import role")?;
        let mut missing = imports()?;
        missing.pop().context("missing test disk")?;
        assert_error_contains(import(missing).await, "missing filesystem import role")?;
        let mut unknown = imports()?;
        unknown.push((
            DiskRole::Resource(request.spec.mounts.len()),
            FirecrackerFilesystemImportDisk::ProviderReference,
        ));
        assert_error_contains(import(unknown).await, "unknown filesystem import role")?;

        let imported = import(imports()?).await?;
        let restored = backend.acquire_from_snapshot(request, imported).await?;
        assert_eq!(shell(&restored, "cat /repo/proof").await?, "first");
        assert_eq!(shell(&restored, "cat /local/proof").await?, "second");
        Ok(())
    })
    .await
}

struct ProviderDiskFixture {
    image: String,
    backend: FirecrackerSandboxBackend,
    request: SandboxRequest,
    snapshot: SnapshotPayload,
    store: PathBuf,
    devices: Vec<Arc<SnapshotOnlyDisk>>,
    temp: tempfile::TempDir,
}

impl ProviderDiskFixture {
    async fn new() -> Result<Self> {
        let temp = tempfile::Builder::new().prefix("p").tempdir()?;
        let image = std::env::var("FIRECRACKER_IMAGE")?;
        let mut config = config(&temp.path().join("a"), &image);
        config.snapshot_budget_bytes = 2 * 1024 * 1024 * 1024;
        let store = temp.path().join("provider");
        fs::create_dir(&store)?;
        let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
        let request = native_request(&config, "provider", &image)?;
        backend.acquire(request.clone()).await?;
        let snapshot = backend
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        let files = backend.filesystem_snapshot(snapshot.clone()).await?;
        let devices = files
            .disks
            .iter()
            .map(|disk| SnapshotOnlyDisk::new(captured_file(disk)?, &store, None))
            .collect::<Result<_>>()?;
        Ok(Self {
            temp,
            image,
            backend,
            request,
            snapshot,
            store,
            devices,
        })
    }

    async fn boot(&self) -> Result<Arc<dyn ManagedSandboxHandle>> {
        let registration = register_fixture_disks(
            &self.backend,
            self.request.sandbox_id.clone(),
            self.snapshot.clone(),
            fixture_owners(&self.devices),
        )
        .await?;
        let running = self
            .backend
            .acquire_from_snapshot(self.request.clone(), self.snapshot.clone())
            .await?;
        drop(registration);
        shell(&running, "printf overlay > /tmp/overlay-proof; printf workspace > /workspace/proof; printf resource > /repo/proof").await?;
        Ok(running)
    }
}

fn fixture_owners(disks: &[Arc<SnapshotOnlyDisk>]) -> Vec<Arc<dyn FirecrackerFilesystemDisk>> {
    disks
        .iter()
        .map(|disk| disk.clone() as Arc<dyn FirecrackerFilesystemDisk>)
        .collect()
}

fn provider_references(
    snapshot: &FirecrackerFilesystemSnapshot,
) -> Result<Vec<FirecrackerProviderSnapshot>> {
    snapshot
        .disks
        .iter()
        .map(|disk| match &disk.capture {
            FirecrackerDiskCapture::ProviderSnapshot { reference } => {
                assert!(disk.file.is_none());
                Ok(reference.clone())
            }
            _ => bail!("provider capture produced a file"),
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_provider_device_claims_are_exclusive() -> Result<()> {
    let fixture = ProviderDiskFixture::new().await?;
    let source = &fixture.backend;
    let request = &fixture.request;
    let ordinary = fixture.snapshot.clone();
    let old = &fixture.devices;
    let temp = &fixture.temp;
    let result: Result<()> = async {
        let alias_path = temp.path().join("alternate-device");
        std::os::unix::fs::symlink(old[0].device_path(), &alias_path)?;
        let alias: Arc<dyn FirecrackerFilesystemDisk> = Arc::new(DeviceAlias {
            path: alias_path,
            disk: Arc::clone(&old[0]),
        });
        let mut duplicate = fixture_owners(old);
        duplicate[1] = Arc::clone(&alias);
        assert_error_contains(
            register_fixture_disks(
                source,
                request.sandbox_id.clone(),
                ordinary.clone(),
                duplicate,
            )
            .await,
            "duplicate devices",
        )?;
        let registration = register_fixture_disks(
            source,
            request.sandbox_id.clone(),
            ordinary.clone(),
            fixture_owners(old),
        )
        .await?;
        let mut alternate_disks = fixture_owners(old);
        alternate_disks[0] = alias;
        let mut alternate = FilesystemManifest::from_payload(&ordinary)?;
        alternate.metadata.sandbox_id = "alias".into();
        assert_error_contains(
            register_fixture_disks(
                source,
                alternate.metadata.sandbox_id.clone(),
                alternate.payload()?,
                alternate_disks.clone(),
            )
            .await,
            "already attached or registered",
        )?;
        let running = source
            .acquire_from_snapshot(request.clone(), ordinary.clone())
            .await?;
        drop(registration);
        assert_error_contains(
            register_fixture_disks(
                source,
                request.sandbox_id.clone(),
                ordinary,
                alternate_disks,
            )
            .await,
            "already attached or registered",
        )?;
        assert_detach_count(old, 0);
        running.stop().await?;
        assert_detach_count(old, 1);
        Ok(())
    }
    .await;
    let cleanup = source.terminate_all().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_provider_capture_and_teardown_retry() -> Result<()> {
    let fixture = ProviderDiskFixture::new().await?;
    let source = &fixture.backend;
    let source_config = &source.shared.config;
    let request = &fixture.request;
    let temp = &fixture.temp;
    let store = &fixture.store;
    let old = &fixture.devices;
    let result: Result<()> = async {
        let running = fixture.boot().await?;
        let previous = running.snapshot(SnapshotKind::Filesystem).await?;
        let previous_storage = source.filesystem_snapshot(previous.clone()).await?;
        let previous_references = provider_references(&previous_storage)?;
        drop(previous_storage);
        let snapshot_path =
            |reference: &FirecrackerProviderSnapshot| store.join("captures").join(&reference.id);
        let mut last_attempt = FilesystemManifest::from_payload(&previous)?.metadata.key;
        enum Failure {
            Provider,
            Budget,
            ManifestSize,
        }
        let resource_disk = old.last().context("resource disk is missing")?;
        for failure in [Failure::Provider, Failure::Budget, Failure::ManifestSize] {
            let filler = match failure {
                Failure::Budget => {
                    let filler = tempfile::NamedTempFile::new_in(
                        source_config.state_root.join("filesystem-snapshots"),
                    )?;
                    rustix::fs::fallocate(
                        filler.as_file(),
                        rustix::fs::FallocateFlags::empty(),
                        0,
                        source_config.snapshot_budget_bytes,
                    )?;
                    Some(filler)
                }
                Failure::Provider => {
                    resource_disk.fail.store(true, Ordering::SeqCst);
                    None
                }
                Failure::ManifestSize => {
                    resource_disk.oversized.store(true, Ordering::SeqCst);
                    None
                }
            };
            let error = source
                .suspend(request.clone(), SnapshotKind::Filesystem)
                .await
                .err()
                .context("failed snapshot was accepted")?;
            drop(filler);
            match failure {
                Failure::Budget => assert!(matches!(
                    error.failure(),
                    Some(crate::SandboxFailure::SnapshotBudgetExhausted { .. })
                )),
                Failure::Provider => assert!(
                    error
                        .to_string()
                        .contains("injected provider capture failure"),
                    "{error:#}"
                ),
                Failure::ManifestSize => assert!(
                    error
                        .to_string()
                        .contains("capture manifest exceeds its limit"),
                    "{error:#}"
                ),
            }
            let attempt = old[0]
                .attempts
                .lock()
                .unwrap()
                .last()
                .context("missing attempt")?
                .clone();
            assert_ne!(attempt, last_attempt);
            assert!(
                old.iter()
                    .all(|disk| disk.attempts.lock().unwrap().last() == Some(&attempt))
            );
            assert!(!store.join("captures").join(&attempt).exists());
            assert!(
                previous_references
                    .iter()
                    .all(|reference| snapshot_path(reference).is_file())
            );
            assert_eq!(shell(&running, "cat /workspace/proof").await?, "workspace");
            last_attempt = attempt;
        }
        let record = restored_machine(&source, running.as_ref()).await?;
        let broken_cgroup = temp.path().join("broken-cgroup");
        fs::create_dir_all(broken_cgroup.join("cgroup.events"))?;
        *source.shared.stop_pid_override.lock().unwrap() = Some(broken_cgroup.clone());
        let suspended = source
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        assert_eq!(
            observe_machine_process(&source.shared.pid_path(&record.machine_id))?,
            Some(true)
        );
        assert!(source.shared.machine_teardown_pending(&record.machine_id));
        assert_detach_count(old, 0);
        {
            let _guard = source
                .shared
                .lifecycle_locks
                .lock_machine(&record.machine_id)
                .await;
            *source.shared.stop_cgroup_override.lock().unwrap() = Some(broken_cgroup);
            let error = source
                .shared
                .finish_machine_teardown(&record.machine_id)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("checking Firecracker cgroup"));
        }
        assert_eq!(
            observe_machine_process(&source.shared.pid_path(&record.machine_id))?,
            Some(false)
        );
        assert_detach_count(old, 0);
        let storage = source.filesystem_snapshot(suspended.clone()).await?;
        let references = provider_references(&storage)?;
        assert!(
            references
                .iter()
                .all(|reference| snapshot_path(reference).is_file())
        );
        // Fail after the manifest is removed. The pending record must still own the slot.
        let lease = lease_path(&source_config.state_root, &record.machine_id);
        let slot = resource_slot_path(&source_config.state_root, record.slot);
        {
            let _guard = source
                .shared
                .lifecycle_locks
                .lock_machine(&record.machine_id)
                .await;
            fs::remove_file(&lease)?;
            fs::create_dir(&lease)?;
            let error = source
                .shared
                .finish_machine_teardown(&record.machine_id)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("removing Firecracker lease"));
            assert!(!source.shared.manifest_path(&record.machine_id).exists());
            assert_eq!(fs::read_to_string(&slot)?.trim(), record.machine_id);
            assert_detach_count(old, 1);
            fs::remove_dir(&lease)?;
        }
        // The public acquisition path retries cleanup before admitting a new VM.
        let mut next_request = request.clone();
        next_request.sandbox_id = "after-suspend".into();
        next_request.spec.mounts.clear();
        next_request.spec.durable_file_systems.clear();
        next_request.spec.default_workdir = "/".into();
        let next = source.acquire(next_request).await?;
        assert!(!source.shared.machine_teardown_pending(&record.machine_id));
        next.stop().await?;
        let owner = "fc-slot-reuse";
        let (slot, _claim) =
            allocate_resource_slot_from(&source_config.state_root, owner, record.slot)?;
        assert_eq!(slot, record.slot);
        release_resource_slot(&source_config.state_root, slot, owner)?;
        drop(running);
        assert_detach_count(old, 1);

        let previous_storage = source.filesystem_snapshot(previous).await?;
        assert_eq!(provider_references(&previous_storage)?, previous_references);
        assert!(
            previous_references
                .iter()
                .all(|reference| snapshot_path(reference).is_file())
        );

        Ok(())
    }
    .await;
    let cleanup = source.terminate_all().await;
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_provider_snapshot_restores_without_backing_files() -> Result<()> {
    let fixture = ProviderDiskFixture::new().await?;
    let source = &fixture.backend;
    let request = &fixture.request;
    let store = &fixture.store;
    let destination_config = config(&fixture.temp.path().join("b"), &fixture.image);
    let destination = FirecrackerSandboxBackend::new(destination_config.clone()).await?;
    let result: Result<()> = async {
        let old_generation = disk_sequence(&File::open(fixture.devices[0].device_path())?)?;
        let running = fixture.boot().await?;
        let suspended = source
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        drop(running);
        let storage = source.filesystem_snapshot(suspended.clone()).await?;
        let references = provider_references(&storage)?;
        let snapshot_path =
            |reference: &FirecrackerProviderSnapshot| store.join("captures").join(&reference.id);
        let imports = || {
            storage
                .disks
                .iter()
                .map(|disk| {
                    (
                        disk.role,
                        FirecrackerFilesystemImportDisk::ProviderReference,
                    )
                })
                .collect()
        };
        let mut worker_local = FilesystemManifest::from_payload(&suspended)?;
        if let FirecrackerDiskCapture::ProviderSnapshot { reference } =
            &mut worker_local.disks[0].capture
        {
            reference.durability = FirecrackerSnapshotDurability::WorkerLocal;
        }
        assert_error_contains(
            destination
                .import_filesystem_snapshot_disks(
                    worker_local.payload()?,
                    storage.base_image.clone(),
                    imports(),
                )
                .await,
            "worker-local",
        )?;
        let imported = destination
            .import_filesystem_snapshot_disks(suspended, storage.base_image.clone(), imports())
            .await?;
        let resolve = || {
            references
                .iter()
                .map(|reference| {
                    SnapshotOnlyDisk::new(
                        &snapshot_path(reference),
                        &store,
                        Some(reference.clone()),
                    )
                })
                .collect::<Result<Vec<_>>>()
        };
        let new = resolve()?;
        assert_ne!(
            disk_sequence(&File::open(new[0].device_path())?)?,
            old_generation
        );
        let registration = register_fixture_disks(
            &destination,
            request.sandbox_id.clone(),
            imported.clone(),
            fixture_owners(&new),
        )
        .await?;
        let restored = destination
            .acquire_from_snapshot(request.clone(), imported.clone())
            .await?;
        let record = restored_machine(&destination, restored.as_ref()).await?;
        let jail = jail_root(&destination_config, &record.machine_id);
        for name in ["overlay", "workspace"] {
            assert!(!jail.join(format!("{name}.ext4")).exists());
            assert!(
                fs::metadata(jail.join(format!("{name}.block")))?
                    .file_type()
                    .is_block_device()
            );
        }
        assert_eq!(
            shell(
                &restored,
                "cat /tmp/overlay-proof /workspace/proof /repo/proof"
            )
            .await?,
            "overlayworkspaceresource"
        );
        let pid = destination.shared.pid_path(&record.machine_id);
        let saved_pid = pid.with_extension("saved");
        fs::rename(&pid, &saved_pid)?;
        fs::create_dir(&pid)?;
        let cleanup = destination
            .shared
            .cleanup_machine(&record.machine_id, true)
            .await;
        fs::remove_dir(&pid)?;
        fs::rename(saved_pid, &pid)?;
        assert_error_contains(cleanup, "reading Firecracker pid")?;
        assert_detach_count(&new, 0);
        assert_eq!(shell(&restored, "cat /workspace/proof").await?, "workspace");
        destination.shutdown_external_filesystems().await?;
        assert_detach_count(&new, 1);
        drop(registration);

        let failed = resolve()?;
        let _registration = register_fixture_disks(
            &destination,
            request.sandbox_id.clone(),
            imported.clone(),
            fixture_owners(&failed),
        )
        .await?;
        fs::remove_file(failed[0].device_path())?;
        assert!(
            destination
                .acquire_from_snapshot(request.clone(), imported)
                .await
                .is_err()
        );
        assert_detach_count(&failed, 1);
        assert!(
            references
                .iter()
                .all(|reference| snapshot_path(reference).is_file())
        );
        Ok(())
    }
    .await;
    let source_cleanup = source.terminate_all().await;
    let destination_cleanup = destination.terminate_all().await;
    result?;
    source_cleanup?;
    destination_cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires root, XFS TMPDIR and loop devices"]
async fn external_capture_and_detach_flush_buffered_host_writes() -> Result<()> {
    use std::os::unix::fs::FileExt;

    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let size = 32 * 1024 * 1024;
    File::create(&source)?.set_len(size)?;
    let disk = LoopDisk::new(root.path(), 0, &source)?;
    disk.complete.store(true, Ordering::SeqCst);
    let device = OpenOptions::new().write(true).open(&disk.device)?;
    let attached = Arc::new(AttachedDisks::claim(
        None,
        vec![AttachedDisk::open(
            disk.clone(),
            DiskRole::Overlay,
            Some(size),
        )?],
    )?);
    device.write_all_at(b"last write", 4096)?;
    let captured = root.path().join("captured");
    fs::create_dir(&captured)?;
    let permits = reserve_capture_slots(&CAPTURE_SLOTS, 1).await?;
    attached.flush(permits.len()).await?;
    let destination = captured.join(DiskRole::Overlay.file_name(false));
    let capture_path = destination.clone();
    let capture_disks = Arc::clone(&attached);
    assert_eq!(
        tokio::task::spawn_blocking(
            move || capture_disks.disks[0].capture("attempt", &capture_path)
        )
        .await??,
        DiskManifest {
            role: DiskRole::Overlay,
            capacity: size,
            capture: FirecrackerDiskCapture::CompleteFile
        },
    );
    drop(permits);
    let mut bytes = [0; 10];
    File::open(destination)?.read_exact_at(&mut bytes, 4096)?;
    assert_eq!(&bytes, b"last write");
    device.write_all_at(b"after stop", 4096)?;
    attached.detach();
    File::open(&disk.full)?.read_exact_at(&mut bytes, 4096)?;
    assert_eq!(&bytes, b"after stop");
    Ok(())
}

#[test]
#[ignore = "requires root, XFS TMPDIR and loop devices"]
fn external_disk_rejects_a_device_larger_than_its_backing() -> Result<()> {
    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let size = 32 * 1024 * 1024;
    File::create(&source)?.set_len(size * 2)?;
    let disk = LoopDisk::new(root.path(), 0, &source)?;
    File::options()
        .write(true)
        .open(&disk.backing)?
        .set_len(size)?;
    assert!(AttachedDisk::open(disk.clone(), DiskRole::Overlay, Some(size)).is_err());
    let file = OpenOptions::new().write(true).open(&disk.backing)?;
    file.set_len(size * 2)?;
    let identity = AttachedDisk::open(disk.clone(), DiskRole::Overlay, Some(size * 2))?;
    fs::rename(&disk.backing, root.path().join("original"))?;
    File::create(&disk.backing)?.set_len(size * 2)?;
    fs::set_permissions(&disk.backing, Permissions::from_mode(0o640))?;
    assert_error_contains(identity.install(root.path(), 65534), "backing was replaced")?;
    assert_eq!(fs::symlink_metadata(&disk.backing)?.mode() & 0o777, 0o640);
    Ok(())
}

#[tokio::test]
#[ignore = "requires root, XFS TMPDIR, loop devices and ext4 utilities"]
async fn external_workspace_growth_uses_the_device_and_preserves_sparse_backing() -> Result<()> {
    tokio::task::spawn_blocking(|| {
        use std::os::unix::fs::FileExt;
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        let image = root.path().join("image");
        let size = 64 * 1024 * 1024;
        File::create(&source)?.set_len(size / 2)?;
        ensure!(
            Command::new("mkfs.ext4")
                .args(["-q", "-F", "-b", "4096"])
                .arg(&source)
                .status()?
                .success()
        );
        copy_sparse_reflink(&source, &image)?;
        File::options().write(true).open(&image)?.set_len(size)?;
        let disk = LoopDisk::new(root.path(), 0, &image)?;
        assert!(AttachedDisk::open(disk.clone(), DiskRole::Overlay, Some(size / 2)).is_err());
        let identity = AttachedDisk::open(disk.clone(), DiskRole::Workspace, Some(size / 2))?;
        let other = LoopDisk::new(root.path(), 1, &image)?;
        let node = disk
            .backing
            .with_file_name(DiskRole::Workspace.file_name(true));
        let timeout =
            Duration::from_millis(FirecrackerTimeouts::default().guest_request_timeout_ms);
        install_block_device(&other.device, &node, 65534)?;
        assert!(
            grow_workspace(
                &disk.backing,
                size,
                65534,
                Some((size / 2, &identity)),
                timeout
            )
            .is_err()
        );
        fs::remove_file(&node)?;
        install_block_device(&disk.device, &node, 65534)?;
        assert_error_contains(
            run_workspace_tool(
                &File::open(&node)?,
                65534,
                "sh",
                &["-c", "exec /bin/sleep 60"],
                &[0],
                Duration::from_millis(50),
            ),
            "timed out",
        )?;
        grow_workspace(
            &disk.backing,
            size,
            65534,
            Some((size / 2, &identity)),
            timeout,
        )?;
        let mut count = [0; 4];
        File::open(&disk.device)?.read_exact_at(&mut count, 1028)?;
        assert_eq!(u64::from(u32::from_le_bytes(count)) * 4096, size);
        File::open(&disk.backing)?.read_exact_at(&mut count, 1028)?;
        assert_eq!(count, [0; 4]);
        Ok(())
    })
    .await?
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices, Python guest image, and XFS TMPDIR"]
async fn native_external_disks_capture_and_recover() -> Result<()> {
    use std::num::NonZeroU64;

    with_native_backend("ext-", async |backend, config, root, image| {
        let mut request = native_request(config, "external", image)?;
        let workspace_size = 128 * 1024 * 1024;
        request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(workspace_size);
        let source = backend.acquire(request.clone()).await?;
        shell(&source, "printf root > /tmp/overlay-proof; printf workspace > /workspace/proof; printf repository > /repo/proof").await?;
        request.provider_state = source.provider_state();
        let snapshot = backend.suspend(request.clone(), SnapshotKind::Filesystem).await?;
        drop(source);
        request.provider_state = None;
        let files = backend.filesystem_snapshot(snapshot.clone()).await?;
        // An unverified lazy base must never poison the shared digest cache.
        let mut wrong = FilesystemManifest::from_payload(&snapshot)?;
        wrong.metadata.base_image_sha256 = "0".repeat(64);
        let lazy_imports = || files.disks.iter().map(|disk| {
            Ok((disk.role, FirecrackerFilesystemImportDisk::CallerManagedFile(captured_file(disk)?.to_owned())))
        }).collect::<Result<Vec<_>>>();
        for lazy in [true, false] {
            let result = if lazy {
                backend.import_filesystem_snapshot_disks(wrong.payload()?, files.base_image.clone(), lazy_imports()?).await
            } else {
                backend.import_filesystem_snapshot_disks(wrong.payload()?, files.base_image.clone(), materialized_imports(&files)?).await
            };
            assert!(result.unwrap_err().to_string().contains("base image does not match"));
            assert!(!base_image_cache_path(config, &wrong.metadata.base_image_sha256).exists());
        }
        let grown_workspace = root.join("grown-workspace.ext4");
        copy_sparse_reflink(captured_file(&files.disks[1])?, &grown_workspace)?;
        let grown_size = workspace_size * 2;
        File::options().write(true).open(&grown_workspace)?.set_len(grown_size)?;
        request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(grown_size);
        let disks = files.disks.iter().enumerate()
            .map(|(i, source)| {
                let source = if source.role == DiskRole::Workspace { &grown_workspace } else { captured_file(source)? };
                LoopDisk::new(root, i, source)
            }).collect::<Result<Vec<_>>>()?;
        let imports = lazy_imports()?;
        let partial = backend.import_filesystem_snapshot_disks(
            snapshot,
            files.base_image.clone(),
            imports,
        ).await?;
        let registration = register_fixture_disks(backend,
            request.sandbox_id.clone(),
            partial.clone(),
            disks.iter().cloned().map(|disk| disk as Arc<dyn FirecrackerFilesystemDisk>).collect(),
        ).await?;
        let mut mismatched = FilesystemManifest::from_payload(&partial)?;
        mismatched.metadata.key = new_capture_key();
        assert_error_contains(backend.acquire_from_snapshot(request.clone(), mismatched.payload()?).await, "another filesystem snapshot")?;
        let handle = backend.acquire_from_snapshot(request.clone(), partial).await?;
        let record = restored_machine(backend, handle.as_ref()).await?;
        let names = FilesystemLayout::from_spec(&request.spec).disk_roles().map(|role| role.file_name(false)).collect::<Vec<_>>();
        for (name, disk) in names.iter().zip(&disks) {
            let jailed = jail_root(config, &record.machine_id).join(name);
            let linked = fs::metadata(&jailed)?;
            let backing = fs::metadata(&disk.backing)?;
            assert_eq!((linked.dev(), linked.ino()), (backing.dev(), backing.ino()));
            let node = fs::metadata(jailed.with_extension("block"))?;
            assert!(node.file_type().is_block_device());
            assert_eq!(node.rdev(), fs::metadata(&disk.device)?.rdev());
            assert_eq!(backing.blocks(), 0);
        }
        assert_eq!(shell(&handle, "cat /tmp/overlay-proof /workspace/proof /repo/proof").await?, "rootworkspacerepository");
        let workspace_id = record.workspace_id.as_ref().context("restored workspace id")?;
        assert_eq!(fs::metadata(workspace_disk(config, workspace_id))?.len(), workspace_size);
        let mut resumed = request.clone();
        resumed.spec.image = handle.effective_image().context("effective restored image")?;
        resumed.provider_state = handle.provider_state();
        let running = backend.acquire(resumed.clone()).await?;
        assert_eq!(shell(&running, "cat /workspace/proof").await?, "workspace");
        drop(running);
        backend.shared.stop_machine_process(&record.machine_id).await?;
        let handle = backend.acquire(resumed).await?;
        assert_eq!(shell(&handle, "cat /tmp/overlay-proof /workspace/proof /repo/proof").await?, "rootworkspacerepository");

        shell(&handle, "printf grown > /tmp/overlay-proof; printf updated > /workspace/proof; printf latest > /repo/proof").await?;
        // A resource/spec change must not silently switch to sparse local files.
        let mut changed = request.clone();
        changed.provider_state = handle.provider_state();
        changed.spec.resources = SandboxResourceShape::new(1, 1536);
        let rejected = backend.acquire(changed).await.err().context("replacement accepted")?;
        assert!(matches!(rejected.failure(), Some(crate::SandboxFailure::InvalidRequest { .. })));
        assert!(rejected.to_string().contains("external disks require filesystem suspend"));
        assert_eq!(shell(&handle, "printf alive").await?, "alive");
        assert!(handle.snapshot(SnapshotKind::Full).await.is_err());
        disks[0].fail.store(true, Ordering::SeqCst);
        assert!(handle.snapshot(SnapshotKind::Filesystem).await.is_err());
        assert_eq!(shell(&handle, "cat /tmp/overlay-proof").await?, "grown");
        drop(registration);
        let weak: Vec<_> = disks.iter().map(Arc::downgrade).collect();
        drop(disks);
        assert!(weak.iter().all(|disk| disk.upgrade().is_some()));
        let partial = handle.snapshot(SnapshotKind::Filesystem).await?;
        assert_eq!(partial.format, SnapshotFormat::FirecrackerLazyFilesystemRef);
        assert!(backend.filesystem_snapshot(partial.clone()).await?.disks.iter().any(|disk| !disk.capture.is_complete()));
        assert_error_contains(backend.acquire_from_snapshot(request.clone(), partial).await, "requires external disks")?;
        for disk in &weak { disk.upgrade().context("disk owner lost")?.complete.store(true, Ordering::SeqCst); }
        let full = handle.snapshot(SnapshotKind::Filesystem).await?;
        assert!(backend.filesystem_snapshot(full.clone()).await?.disks.iter().all(|disk| disk.capture.is_complete()));
        handle.stop().await?;
        drop(handle);
        assert!(weak.iter().all(|disk| disk.upgrade().is_none()));
        let restored = backend.acquire_from_snapshot(request.clone(), full).await?;
        assert_eq!(shell(&restored, "cat /tmp/overlay-proof /workspace/proof /repo/proof").await?, "grownupdatedlatest");
        Ok(())
    }).await
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices, Python guest image, and XFS TMPDIR"]
async fn native_external_restart_and_stale_registration() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("ext-").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = config(temp.path(), &image);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let mut request = native_request(&config, "restart", &image)?;
    request.spec.mounts.clear();
    request.spec.durable_file_systems.clear();
    request.spec.default_workdir = "/".into();
    let result: Result<SnapshotPayload> = async {
        let source = backend.acquire(request.clone()).await?;
        let local_image = restored_machine(&backend, source.as_ref())
            .await?
            .resolved_image;
        shell(&source, "printf external > /tmp/overlay-proof").await?;
        let snapshot = backend
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        drop(source);
        let files = backend.filesystem_snapshot(snapshot.clone()).await?;
        let disk = LoopDisk::new(temp.path(), 0, captured_file(&files.disks[0])?)?;
        let (partial, registration) = register_loop_disks(
            &backend,
            &request.sandbox_id,
            snapshot,
            files.base_image.clone(),
            std::slice::from_ref(&disk),
        )
        .await?;
        let handle = backend
            .acquire_from_snapshot(request.clone(), partial)
            .await?;
        let before = disk.captures.load(Ordering::SeqCst);
        let template = handle
            .snapshot_template(SnapshotKind::Filesystem)
            .await
            .err()
            .context("external disk allowed a template")?;
        assert!(template.to_string().contains("external filesystem disks"));
        assert_eq!(disk.captures.load(Ordering::SeqCst), before);
        let record = restored_machine(&backend, handle.as_ref()).await?;
        let id = record.machine_id.clone();
        let mut resolved = request.clone();
        resolved.spec.image = handle
            .effective_image()
            .context("effective restored image")?;
        resolved.provider_state = handle.provider_state();
        shell(&handle, "printf latest > /tmp/overlay-proof; sync").await?;
        backend.shared.stop_machine_process(&id).await?;
        let mut unrelated = request.clone();
        unrelated.sandbox_id = "unrelated".into();
        backend.acquire(unrelated).await?.stop().await?;
        let ownership = backend
            .shared
            .active_filesystem_disks
            .lock()
            .expect("disk owners")
            .remove(&id)
            .context("active ownership")?;
        assert_error_contains(
            backend.acquire(resolved.clone()).await,
            "ownership is unavailable",
        )?;
        assert_error_contains(
            backend.acquire(request.clone()).await,
            "external disks require filesystem suspend",
        )?;
        assert!(backend.shared.load_machine_record(&id).await?.is_some());
        assert!(!process_running(&backend.shared.pid_path(&id)));
        backend
            .shared
            .active_filesystem_disks
            .lock()
            .expect("disk owners")
            .insert(id.clone(), ownership);
        let restarted = backend.acquire(resolved.clone()).await?;
        assert_eq!(shell(&restarted, "cat /tmp/overlay-proof").await?, "latest");
        backend.shared.stop_machine_process(&id).await?;
        // A node pointing to another live block device cannot be reused on restart.
        let other = LoopDisk::new(temp.path(), 1, captured_file(&files.disks[0])?)?;
        let node = jail_root(&config, &id).join("overlay.block");
        fs::remove_file(&node)?;
        install_block_device(&other.device, &node, jailer_uid(&config, &record)?)?;
        assert_error_contains(
            backend.acquire(resolved.clone()).await,
            "generation changed",
        )?;
        assert!(!process_running(&backend.shared.pid_path(&id)));
        fs::remove_file(&node)?;
        install_block_device(&disk.device, &node, jailer_uid(&config, &record)?)?;
        let restarted = backend.acquire(resolved).await?;
        assert_eq!(shell(&restarted, "cat /tmp/overlay-proof").await?, "latest");
        restarted.stop().await?;
        drop(restarted);
        drop(handle);
        let calls = disk.captures.load(Ordering::SeqCst);
        // The registration remains alive but belongs to a terminated machine.
        let mut local = request.clone();
        local.spec.image = local_image;
        local.spec.resources = SandboxResourceShape::new(1, 1536);
        let local_id = machine_id(&local.sandbox_id, &sandbox_spec_hash(&local.spec));
        let stale = jail_root(&config, &local_id).join("overlay.block");
        fs::create_dir_all(stale.parent().context("stale parent")?)?;
        install_block_device(&other.device, &stale, 0)?;
        let local: Arc<dyn ManagedSandboxHandle> = Arc::new(
            backend
                .acquire_resolved(FirecrackerRequest {
                    sandbox: local,
                    egress_proxy: None,
                })
                .await?,
        );
        assert_eq!(
            shell(&local, "test ! -e /tmp/overlay-proof && printf local").await?,
            "local"
        );
        let captured = local.snapshot(SnapshotKind::Filesystem).await?;
        assert_eq!(captured.format, SnapshotFormat::FirecrackerFilesystemRef);
        assert_eq!(disk.captures.load(Ordering::SeqCst), calls);
        drop(registration);
        Ok(captured)
    }
    .await;
    let cleanup = backend.terminate_all().await;
    let snapshot = result?;
    cleanup?;

    // The last controller owner must stop its VMM before releasing device owners.
    let files = backend.filesystem_snapshot(snapshot.clone()).await?;
    let disk = LoopDisk::new(temp.path(), 2, captured_file(&files.disks[0])?)?;
    let (partial, registration) = register_loop_disks(
        &backend,
        &request.sandbox_id,
        snapshot,
        files.base_image.clone(),
        std::slice::from_ref(&disk),
    )
    .await?;
    let handle = backend
        .acquire_from_snapshot(request.clone(), partial)
        .await?;
    let record = restored_machine(&backend, handle.as_ref()).await?;
    let id = record.machine_id;
    let pid = backend.shared.pid_path(&id);
    let weak = Arc::downgrade(&disk);
    request.spec.image = record.resolved_image.clone();
    request.provider_state = handle.provider_state();
    drop(disk);
    drop(registration);
    drop(handle);
    drop(backend);
    assert!(!process_running(&pid));
    assert!(weak.upgrade().is_none());
    let backend = FirecrackerSandboxBackend::new(FirecrackerConfig {
        allow_guest_root: false,
        ..config
    })
    .await?;
    assert_error_contains(
        backend
            .acquire_resolved(FirecrackerRequest {
                sandbox: request,
                egress_proxy: None,
            })
            .await,
        "external disks require filesystem suspend",
    )?;
    assert!(
        backend
            .shared
            .load_machine_record(&id)
            .await?
            .context("allocation lost")?
            .has_external_disks()
    );
    backend.terminate_all().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_mixed_filesystem_restores_without_source_worker() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("m").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let source_config = config(&temp.path().join("a"), &image);
    let destination_config = config(&temp.path().join("b"), &image);
    let store = temp.path().join("provider");
    let transfer = temp.path().join("transfer");
    fs::create_dir(&store)?;
    fs::create_dir(&transfer)?;
    let source = FirecrackerSandboxBackend::new(source_config.clone()).await?;
    let mut request = native_request(&source_config, "mixed", &image)?;
    add_local_resource(&mut request)?;
    let seed = request.spec.mounts[0].host_path.join("volume.ext4");
    fs::set_permissions(&seed, Permissions::from_mode(0o444))?;
    let workspace = SnapshotOnlyDisk::new(&seed, &store, None)?;
    let repo = SnapshotOnlyDisk::new(&seed, &store, None)?;

    let exported = async {
        let registration = source.register_filesystem_disk_bindings(
            request.sandbox_id.clone(),
            None,
            vec![binding(DiskRole::Resource(0), &repo), binding(DiskRole::Workspace, &workspace)],
        ).await?;
        let running = source.acquire(request.clone()).await?;
        drop(registration);
        shell(&running, "printf overlay > /tmp/proof; printf workspace > /workspace/proof; printf repo > /repo/proof; printf local > /local/proof").await?;
        let record = restored_machine(&source, running.as_ref()).await?;
        assert_eq!(record.external_disks, [DiskRole::Workspace, DiskRole::Resource(0)]);
        let proof = "cat /tmp/proof /workspace/proof /repo/proof /local/proof";
        let previous = running.snapshot(SnapshotKind::Filesystem).await?;
        let saved = source.filesystem_snapshot(previous.clone()).await?;
        let previous_refs = saved.disks.iter().filter_map(|disk| {
            match &disk.capture {
                FirecrackerDiskCapture::ProviderSnapshot { reference } => Some(reference.clone()),
                _ => None,
            }
        }).collect::<Vec<_>>();
        drop(saved);

        let overlay = jail_root(&source_config, &record.machine_id).join(DiskRole::Overlay.file_name(false));
        let hidden = overlay.with_extension("hidden");
        fs::rename(&overlay, &hidden)?;
        let failed = source.suspend(request.clone(), SnapshotKind::Filesystem).await;
        fs::rename(hidden, &overlay)?;
        assert_error_contains(failed, "capturing required filesystem disk overlay.ext4")?;
        let last_attempt = |disk: &SnapshotOnlyDisk| {
            disk.attempts.lock().unwrap().last().cloned().context("missing provider capture attempt")
        };
        let local_failure = last_attempt(&workspace)?;
        assert_eq!(last_attempt(&repo)?, local_failure);
        assert!(!store.join("captures").join(&local_failure).exists());
        assert_eq!(shell(&running, proof).await?, "overlayworkspacerepolocal");

        repo.fail.store(true, Ordering::SeqCst);
        assert_error_contains(source.suspend(request.clone(), SnapshotKind::Filesystem)
            .await, "injected provider capture failure")?;
        let provider_failure = last_attempt(&repo)?;
        assert_ne!(provider_failure, local_failure);
        assert_eq!(last_attempt(&workspace)?, provider_failure);
        assert!(repo.copied_overlay_on_abort.load(Ordering::SeqCst));
        assert!(!store.join("captures").join(provider_failure).exists());
        assert_eq!(shell(&running, proof).await?, "overlayworkspacerepolocal");
        assert!(source.filesystem_snapshot(previous).await.is_ok());
        assert!(previous_refs.iter().all(|reference| store.join("captures").join(&reference.id).is_file()));

        let marker = source.shared.workspace_restore_marker(&request.sandbox_id);
        fs::create_dir(&marker)?;
        let failed = source.suspend(request.clone(), SnapshotKind::Filesystem).await;
        fs::remove_dir(&marker)?;
        assert_error_contains(failed, "saving external workspace recovery requirement")?;
        assert_eq!(shell(&running, proof).await?, "overlayworkspacerepolocal");
        assert!(!store.join("captures").join(last_attempt(&workspace)?).exists());

        let snapshot = source.suspend(request.clone(), SnapshotKind::Filesystem).await?;
        assert_error_contains(
            source.acquire(request.clone()).await,
            "requires a filesystem checkpoint restore",
        )?;
        let capture = source.filesystem_snapshot(snapshot.clone()).await?;
        let base = transfer.join("base.ext4");
        copy_sparse_reflink(&capture.base_image, &base)?;
        let mut disks = Vec::new();
        let mut refs = Vec::new();
        for disk in &capture.disks {
            match (disk.role, &disk.capture) {
                (DiskRole::Overlay | DiskRole::Resource(1), FirecrackerDiskCapture::CompleteFile) => {
                    let path = transfer.join(disk.role.file_name(false));
                    copy_sparse_reflink(disk.file.as_deref().context("captured local file")?, &path)?;
                    disks.push((disk.role, FirecrackerFilesystemImportDisk::CapturedFile(path)));
                }
                (DiskRole::Workspace | DiskRole::Resource(0), FirecrackerDiskCapture::ProviderSnapshot { reference }) => {
                    assert!(disk.file.is_none());
                    refs.push((disk.role, reference.clone()));
                    disks.push((disk.role, FirecrackerFilesystemImportDisk::ProviderReference));
                }
                _ => bail!("unexpected capture for {:?}", disk.role),
            }
        }
        Ok::<_, anyhow::Error>((snapshot, base, disks, refs))
    }.await;
    let cleanup = source.terminate_all().await;
    let (snapshot, base, disks, refs) = exported?;
    cleanup?;
    drop(source);
    fs::remove_dir_all(&source_config.state_root)?;

    let destination = FirecrackerSandboxBackend::new(destination_config.clone()).await?;
    let restored = async {
        let mut request = native_request(&destination_config, "mixed", &image)?;
        add_local_resource(&mut request)?;
        let imported = destination
            .import_filesystem_snapshot_disks(snapshot, base, disks)
            .await?;
        assert_error_contains(
            destination
                .acquire_from_snapshot(request.clone(), imported.clone())
                .await,
            "requires external disks",
        )?;
        let devices = refs
            .into_iter()
            .map(|(role, reference)| {
                let file = store.join("captures").join(&reference.id);
                let device = SnapshotOnlyDisk::new(&file, &store, Some(reference))?;
                Ok((role, device))
            })
            .collect::<Result<Vec<_>>>()?;
        let bindings = || {
            devices
                .iter()
                .map(|(role, device)| binding(*role, device))
                .collect::<Vec<_>>()
        };
        assert_error_contains(
            destination
                .register_filesystem_disk_bindings(
                    request.sandbox_id.clone(),
                    Some(imported.clone()),
                    vec![binding(devices[0].0, &devices[0].1)],
                )
                .await,
            "requires an external binding",
        )?;
        let mut unknown = bindings();
        unknown.push(binding(
            DiskRole::Resource(request.spec.mounts.len()),
            &devices[0].1,
        ));
        assert_error_contains(
            destination
                .register_filesystem_disk_bindings(
                    request.sandbox_id.clone(),
                    Some(imported.clone()),
                    unknown,
                )
                .await,
            "absent from the snapshot layout",
        )?;
        let registration = destination
            .register_filesystem_disk_bindings(
                request.sandbox_id.clone(),
                Some(imported.clone()),
                bindings(),
            )
            .await?;
        let running = destination.acquire_from_snapshot(request, imported).await?;
        assert_eq!(
            shell(
                &running,
                "cat /tmp/proof /workspace/proof /repo/proof /local/proof"
            )
            .await?,
            "overlayworkspacerepolocal"
        );
        drop(registration);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let cleanup = destination.terminate_all().await;
    restored?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_external_acquire_rolls_back_failed_egress() -> Result<()> {
    with_native_backend("e", async |backend, config, root, image| {
        let proxy_policy = SandboxNetworkPolicy::Limited {
            allowed_hosts: vec!["example.com".into()],
        };
        let failed = native_request(config, "failed-egress", image)?;
        let disk = SnapshotOnlyDisk::new(
            &failed.spec.mounts[0].host_path.join("volume.ext4"),
            root,
            None,
        )?;
        let failed_id = fail_egress_with_unreadable_pid(backend, failed, None, &disk, root).await?;

        let mut next = native_request(config, "after-egress-failure", image)?;
        next.policy = SandboxNetworkPolicy::Unrestricted.into();
        let next_disk = SnapshotOnlyDisk::new(
            &next.spec.mounts[0].host_path.join("volume.ext4"),
            root,
            None,
        )?;
        let _binding = backend
            .register_filesystem_disk_bindings(
                next.sandbox_id.clone(),
                None,
                vec![binding(DiskRole::Resource(0), &next_disk)],
            )
            .await?;
        let running = backend.acquire(next.clone()).await?;
        assert!(!backend.shared.machine_teardown_pending(&failed_id));
        assert!(
            backend
                .shared
                .load_machine_record(&failed_id)
                .await?
                .is_none()
        );
        assert_eq!(disk.detaches.load(Ordering::SeqCst), 1);

        shell(&running, "printf kept > /repo/proof; sync").await?;
        next.spec.image = running.effective_image().context("effective image")?;
        next.provider_state = running.provider_state();
        let machine = restored_machine(backend, running.as_ref()).await?;
        let pid_path = backend.shared.pid_path(&machine.machine_id);
        let pid = fs::read_to_string(&pid_path)?;
        let mut limited = next.clone();
        limited.policy = proxy_policy.into();
        *backend.shared.egress_init_fault.lock().unwrap() = Some(EgressInitFault {
            stop_pid_override: None,
        });
        assert_error_contains(
            backend.acquire(limited).await,
            "invalid proxy source address",
        )?;
        assert_eq!(shell(&running, "cat /repo/proof").await?, "kept");
        assert_eq!(next_disk.detaches.load(Ordering::SeqCst), 0);
        let recovered = backend.acquire(next).await?;
        assert_eq!(recovered.id(), running.id());
        assert_eq!(fs::read_to_string(&pid_path)?, pid);
        shell(
            &recovered,
            r#"python3 - <<'PY'
import socket
import urllib.request

assert socket.getaddrinfo("example.com", 443, socket.AF_INET, socket.SOCK_STREAM)
with urllib.request.urlopen("https://example.com/", timeout=10) as response:
    assert response.status == 200
PY"#,
        )
        .await?;
        recovered.stop().await?;
        assert_eq!(disk.detaches.load(Ordering::SeqCst), 1);
        assert_eq!(next_disk.detaches.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

async fn fail_egress_with_unreadable_pid(
    backend: &FirecrackerSandboxBackend,
    mut request: SandboxRequest,
    snapshot: Option<SnapshotPayload>,
    disk: &Arc<SnapshotOnlyDisk>,
    bad_pid: &Path,
) -> Result<String> {
    request.policy = SandboxNetworkPolicy::Limited {
        allowed_hosts: vec!["example.com".into()],
    }
    .into();
    let sandbox_id = request.sandbox_id.clone();
    let _binding = backend
        .register_filesystem_disk_bindings(
            sandbox_id.clone(),
            snapshot.clone(),
            vec![binding(DiskRole::Resource(0), disk)],
        )
        .await?;
    // A directory in place of the PID file prevents the first stop from
    // confirming exit. The provider must keep serving the disk until retry.
    *backend.shared.egress_init_fault.lock().unwrap() = Some(EgressInitFault {
        stop_pid_override: Some(bad_pid.into()),
    });
    let result = match snapshot {
        Some(snapshot) => backend.acquire_from_snapshot(request, snapshot).await,
        None => backend.acquire(request).await,
    };
    let error = result.err().context("egress initialization succeeded")?;
    assert!(
        format!("{error:#}").contains("invalid proxy source address"),
        "{error:#}"
    );
    let allocated = backend.shared.machine_family(&sandbox_id).await?;
    let [record] = allocated.as_slice() else {
        bail!("expected one pending allocation");
    };
    assert!(backend.shared.machine_teardown_pending(&record.machine_id));
    assert!(process_running(
        &backend.shared.pid_path(&record.machine_id)
    ));
    assert_eq!(disk.detaches.load(Ordering::SeqCst), 0);
    Ok(record.machine_id.clone())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_external_restore_rolls_back_failed_egress() -> Result<()> {
    with_native_backend("f", async |backend, config, root, image| {
        let request = native_request(config, "failed-restore-egress", image)?;
        let snapshot =
            local_checkpoint(backend, &request, "printf checkpoint > /repo/proof").await?;
        let view = backend.filesystem_snapshot(snapshot.clone()).await?;
        let resource = view
            .disks
            .iter()
            .find(|disk| disk.role == DiskRole::Resource(0))
            .and_then(|disk| disk.file.as_deref())
            .context("missing captured resource file")?;
        let disk = SnapshotOnlyDisk::new(resource, root, None)?;
        let failed_id = fail_egress_with_unreadable_pid(
            backend,
            request.clone(),
            Some(snapshot.clone()),
            &disk,
            root,
        )
        .await?;

        let mut next = request.clone();
        next.sandbox_id = "after-restore-failure".into();
        next.spec.mounts.clear();
        let running = backend.acquire(next).await?;
        assert!(!backend.shared.machine_teardown_pending(&failed_id));
        assert!(
            backend
                .shared
                .load_machine_record(&failed_id)
                .await?
                .is_none()
        );
        assert_eq!(disk.detaches.load(Ordering::SeqCst), 1);
        running.stop().await?;

        let restored = backend.acquire_from_snapshot(request, snapshot).await?;
        assert_eq!(shell(&restored, "cat /repo/proof").await?, "checkpoint");
        restored.stop().await?;
        assert_eq!(disk.detaches.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_retry_preserves_workspace_after_restore_commit_fails() -> Result<()> {
    with_native_backend("c", async |backend, config, _root, image| {
        let mut request = native_request(config, "failed-restore-commit", image)?;
        let snapshot =
            local_checkpoint(backend, &request, "printf checkpoint > /workspace/proof").await?;
        let old = backend.acquire(request.clone()).await?;
        shell(&old, "printf previous > /workspace/proof").await?;
        request.spec.image = old.effective_image().context("effective image")?;
        request.provider_state = old.provider_state();
        old.stop().await?;

        backend
            .shared
            .remove_disk_before_restore_commit
            .store(true, Ordering::Relaxed);
        assert_error_contains(
            backend
                .acquire_from_snapshot(request.clone(), snapshot.clone())
                .await,
            "committing restored Firecracker disks",
        )?;
        assert!(
            backend
                .shared
                .machine_family(&request.sandbox_id)
                .await?
                .is_empty()
        );
        let retry = backend.acquire(request.clone()).await?;
        assert_eq!(shell(&retry, "cat /workspace/proof").await?, "previous");
        retry.stop().await?;

        let restored = backend.acquire_from_snapshot(request, snapshot).await?;
        assert_eq!(
            shell(&restored, "cat /workspace/proof").await?,
            "checkpoint"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_controller_adoption_requires_matching_durable_disks() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("a").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = config(temp.path(), &image);
    let mut backend = Some(FirecrackerSandboxBackend::new(config.clone()).await?);
    let result: Result<()> = async {
        let controller = backend.as_ref().unwrap();
        let mut request = native_request(&config, "persisted-disk-adoption", &image)?;
        let vm = controller.acquire(request.clone()).await?;
        shell(&vm, "printf live > /workspace/proof").await?;
        let record = restored_machine(controller, vm.as_ref()).await?;
        request.spec.image = vm.effective_image().context("effective image")?;
        request.provider_state = vm.provider_state();
        let id = vm.id().to_owned();
        let pid_path = controller.shared.pid_path(&record.machine_id);
        let pid = fs::read_to_string(&pid_path)?;
        drop(vm);

        let workspace = workspace_disk(
            &config,
            record.workspace_id.as_deref().context("workspace ID")?,
        );
        let resource = request.spec.mounts[0].host_path.join("volume.ext4");
        let previous_workspace = workspace.with_extension("saved");
        fs::rename(&workspace, &previous_workspace)?;
        fs::write(&workspace, b"previous workspace")?;
        let warm = controller.acquire(request.clone()).await?;
        assert_eq!(shell(&warm, "cat /workspace/proof").await?, "live");
        drop(warm);

        // Reopen the state while the guest still responds through its staged links.
        drop(backend.take());
        let controller = backend.insert(FirecrackerSandboxBackend::new(config.clone()).await?);
        assert_error_contains(
            controller.acquire(request.clone()).await,
            "invalid local disk",
        )?;
        assert_error_contains(
            controller
                .suspend(request.clone(), SnapshotKind::Filesystem)
                .await,
            "invalid local disk",
        )?;
        assert!(
            !config
                .state_root
                .join("filesystem-snapshots")
                .join(stable_id(&request.sandbox_id))
                .exists()
        );
        assert_eq!(fs::read_to_string(&pid_path)?, pid);
        assert_eq!(fs::read(&workspace)?, b"previous workspace");
        fs::rename(previous_workspace, workspace)?;
        let previous_resource = resource.with_extension("saved");
        fs::rename(&resource, &previous_resource)?;
        fs::write(&resource, b"previous resource")?;
        assert_error_contains(
            controller.acquire(request.clone()).await,
            "invalid local disk",
        )?;
        assert_eq!(fs::read(&resource)?, b"previous resource");
        fs::rename(previous_resource, resource)?;

        let adopted = controller.acquire(request).await?;
        assert_eq!(adopted.id(), id);
        assert_eq!(fs::read_to_string(pid_path)?, pid);
        assert_eq!(shell(&adopted, "cat /workspace/proof").await?, "live");
        Ok(())
    }
    .await;
    let cleanup = match backend {
        Some(backend) => backend.terminate_all().await,
        None => Ok(0),
    };
    result?;
    cleanup?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_external_workspace_recovers_from_checkpoint() -> Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum WorkspaceLoss {
        Expiry,
        Stop,
        ControllerRestart,
        InterruptedRestore { external_repo: bool },
    }
    for loss in [
        WorkspaceLoss::Expiry,
        WorkspaceLoss::Stop,
        WorkspaceLoss::ControllerRestart,
        WorkspaceLoss::InterruptedRestore {
            external_repo: false,
        },
        WorkspaceLoss::InterruptedRestore {
            external_repo: true,
        },
    ] {
        let temp = tempfile::Builder::new().prefix("x").tempdir()?;
        let image = std::env::var("FIRECRACKER_IMAGE")?;
        let config = config(temp.path(), &image);
        let mut backend = Some(FirecrackerSandboxBackend::new(config.clone()).await?);
        let mut orphaned_disks = None;
        let result: Result<()> = async {
            let controller = backend.as_ref().unwrap();
            let mut request = native_request(&config, "external-workspace", &image)?;
            let mut snapshot =
                local_checkpoint(controller, &request, "printf checkpoint > /workspace/proof")
                    .await?;
            let view = controller.filesystem_snapshot(snapshot.clone()).await?;
            let workspace = view
                .disks
                .iter()
                .find(|disk| disk.role == DiskRole::Workspace)
                .and_then(|disk| disk.file.as_deref())
                .context("missing captured workspace")?;
            let disk = SnapshotOnlyDisk::new(workspace, temp.path(), None)?;
            let registration = controller
                .register_filesystem_disk_bindings(
                    request.sandbox_id.clone(),
                    Some(snapshot.clone()),
                    vec![binding(DiskRole::Workspace, &disk)],
                )
                .await?;
            let mut external = request.clone();
            if matches!(loss, WorkspaceLoss::Expiry) {
                external.lifecycle.idle_ttl = Some(Duration::ZERO);
            }
            let restored = controller
                .acquire_from_snapshot(external, snapshot.clone())
                .await?;
            request.spec.image = restored.effective_image().context("effective image")?;
            request.provider_state = restored.provider_state();
            let record = restored_machine(controller, restored.as_ref()).await?;
            match loss {
                WorkspaceLoss::Expiry => controller.reap_expired_machines().await?,
                WorkspaceLoss::Stop | WorkspaceLoss::InterruptedRestore { .. } => {
                    restored.stop().await?
                }
                WorkspaceLoss::ControllerRestart => {
                    controller.shutdown_external_filesystems().await?
                }
            }
            drop(registration);
            drop(restored);
            assert_eq!(disk.detaches.load(Ordering::SeqCst), 1);
            if matches!(loss, WorkspaceLoss::ControllerRestart) {
                drop(backend.take());
                let controller =
                    backend.insert(FirecrackerSandboxBackend::new(config.clone()).await?);
                assert!(
                    controller
                        .shared
                        .load_machine_record(&record.machine_id)
                        .await?
                        .is_some()
                );
                let mut blocker = request.clone();
                blocker.sandbox_id = "occupies-restore-capacity".into();
                blocker.provider_state = None;
                blocker.spec.mounts.clear();
                blocker.spec.durable_file_systems.clear();
                blocker.spec.default_workdir = "/".into();
                let blocker = controller.acquire(blocker).await?;
                assert_error_contains(
                    controller
                        .acquire_from_snapshot(request.clone(), snapshot.clone())
                        .await,
                    "sandbox VM capacity exhausted",
                )?;
                assert!(
                    controller
                        .shared
                        .load_machine_record(&record.machine_id)
                        .await?
                        .is_none()
                );
                blocker.stop().await?;
            }
            let controller = backend.as_ref().unwrap();
            let marker = workspace_restore_marker(
                &config.state_root,
                &sandbox_lifecycle_key(&request.sandbox_id),
            );
            assert_error_contains(
                controller.acquire(request.clone()).await,
                "requires a filesystem checkpoint restore",
            )?;

            if matches!(loss, WorkspaceLoss::Expiry) {
                let mut protected = request.clone();
                protected.policy = SandboxNetworkPolicy::Limited {
                    allowed_hosts: vec!["example.com".into()],
                }
                .into();
                *controller.shared.egress_init_fault.lock().unwrap() = Some(EgressInitFault {
                    stop_pid_override: None,
                });
                assert_error_contains(
                    controller
                        .acquire_from_snapshot(protected, snapshot.clone())
                        .await,
                    "invalid proxy source address",
                )?;
            }
            assert!(marker.is_file());

            let _retry_binding = if let WorkspaceLoss::InterruptedRestore { external_repo } = loss {
                let files = controller.filesystem_snapshot(snapshot.clone()).await?;
                let first = controller
                    .import_filesystem_snapshot_disks(
                        snapshot.clone(),
                        files.base_image.clone(),
                        materialized_imports(&files)?,
                    )
                    .await?;
                let repo_file = files
                    .disks
                    .iter()
                    .find(|disk| disk.role == DiskRole::Resource(0))
                    .context("captured repo is missing")
                    .and_then(captured_file)?;
                let binding_guard = if external_repo {
                    let repo = SnapshotOnlyDisk::new(repo_file, temp.path(), None)?;
                    Some(
                        controller
                            .register_filesystem_disk_bindings(
                                request.sandbox_id.clone(),
                                Some(first.clone()),
                                vec![binding(DiskRole::Resource(0), &repo)],
                            )
                            .await?,
                    )
                } else {
                    None
                };
                let acquisition = Arc::new(AcquisitionGuard {
                    shared: Arc::clone(&controller.shared),
                    claim: StdMutex::default(),
                });
                let interrupted = controller
                    .acquire_filesystem_request(
                        FirecrackerRequest::from(request.clone()),
                        first.clone(),
                        None,
                        Arc::clone(&acquisition),
                    )
                    .await?;
                assert_eq!(interrupted.is_running().await?, Some(true));
                assert!(marker.is_file());
                let record = &interrupted.machine.record;
                assert_eq!(record.has_external_disks(), external_repo);
                assert!(!record.is_external_disk(DiskRole::Workspace));
                let machine_id = record.machine_id.clone();
                let slot = resource_slot_path(&config.state_root, record.slot);
                let pid_path = controller.shared.pid_path(&machine_id);
                let pid = fs::read_to_string(&pid_path)?;
                let different = if external_repo {
                    let mut other = FilesystemManifest::from_payload(&snapshot)?;
                    other.metadata.key = new_capture_key();
                    controller
                        .import_filesystem_snapshot_disks(
                            other.payload()?,
                            files.base_image.clone(),
                            materialized_imports(&files)?,
                        )
                        .await?
                } else {
                    interrupted.snapshot(SnapshotKind::Filesystem).await?
                };
                // Drop the controller's claim without commit or rollback, as on a crash.
                assert!(acquisition.claim.lock().unwrap().take().is_some());
                if external_repo {
                    assert_error_contains(
                        controller
                            .acquire_from_snapshot(request.clone(), first.clone())
                            .await,
                        "filesystem restore target already has an allocation",
                    )?;
                    // Keep the test's device server alive while bypassing the old controller's
                    // graceful shutdown. The replacement controller has no active owner.
                    orphaned_disks = controller
                        .shared
                        .active_filesystem_disks
                        .lock()
                        .unwrap()
                        .remove(&machine_id);
                    assert!(orphaned_disks.is_some());
                }
                drop(binding_guard);
                drop((interrupted, acquisition));
                drop(backend.take());
                let controller =
                    backend.insert(FirecrackerSandboxBackend::new(config.clone()).await?);
                assert_error_contains(
                    controller.acquire(request.clone()).await,
                    "requires a filesystem checkpoint restore",
                )?;
                assert_error_contains(
                    controller
                        .acquire_from_snapshot(request.clone(), different)
                        .await,
                    "filesystem restore target already has an allocation",
                )?;
                assert_eq!(fs::read_to_string(&pid_path)?, pid);

                // A replacement slot with the same owner text is a different allocation.
                let saved_slot = slot.with_extension("saved");
                fs::rename(&slot, &saved_slot)?;
                fs::copy(&saved_slot, &slot)?;
                let retry = controller
                    .acquire_from_snapshot(request.clone(), first)
                    .await;
                fs::rename(saved_slot, slot)?;
                assert_error_contains(retry, "no longer owns its resource slot")?;
                assert_eq!(fs::read_to_string(pid_path)?, pid);
                assert!(marker.is_file());
                snapshot = controller
                    .import_filesystem_snapshot_disks(
                        snapshot,
                        files.base_image.clone(),
                        materialized_imports(&files)?,
                    )
                    .await?;
                if external_repo {
                    let repo = SnapshotOnlyDisk::new(repo_file, temp.path(), None)?;
                    Some(
                        controller
                            .register_filesystem_disk_bindings(
                                request.sandbox_id.clone(),
                                Some(snapshot.clone()),
                                vec![binding(DiskRole::Resource(0), &repo)],
                            )
                            .await?,
                    )
                } else {
                    None
                }
            } else {
                None
            };
            let controller = backend.as_ref().unwrap();
            let recovered = controller
                .acquire_from_snapshot(request.clone(), snapshot)
                .await?;
            assert!(!marker.exists());
            request.provider_state = recovered.provider_state();
            let retry = controller.acquire(request).await?;
            assert_eq!(retry.id(), recovered.id());
            assert_eq!(shell(&retry, "cat /workspace/proof").await?, "checkpoint");
            Ok(())
        }
        .await;
        let cleanup = match backend {
            Some(backend) => backend.terminate_all().await,
            None => Ok(0),
        };
        result.with_context(|| format!("recovering external workspace after {loss:?}"))?;
        cleanup?;
        tokio::task::spawn_blocking(move || drop(orphaned_disks)).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_external_repo_clones_keep_local_workspaces() -> Result<()> {
    use std::num::NonZeroU64;

    let temp = tempfile::Builder::new().prefix("r").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let mut config = config(temp.path(), &image);
    config.max_machines = NonZeroUsize::new(2);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let store = temp.path().join("provider");
    fs::create_dir(&store)?;
    let result = async {
        let mut first = native_request(&config, "repo-first", &image)?;
        add_local_resource(&mut first)?;
        let mut second = native_request(&config, "repo-second", &image)?;
        first.spec.mounts[0].guest_path = "/workspace/repo".into();
        second.spec.mounts[0].guest_path = "/workspace/repo".into();
        let size = gib_bytes(config.workspace_size_gib, "workspace")?;
        first.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(size);
        let seed = first.spec.mounts[0].host_path.join("volume.ext4");
        let local = backend.acquire(first.clone()).await?;
        shell(&local, "printf existing > /workspace/existing").await?;
        local.stop().await?;
        let workspace = SnapshotOnlyDisk::new(&seed, &store, None)?;
        let binding_guard = backend.register_filesystem_disk_bindings(
            first.sandbox_id.clone(), None, vec![binding(DiskRole::Workspace, &workspace)],
        ).await?;
        assert_error_contains(backend.acquire(first.clone()).await, "existing workspace requires a filesystem checkpoint restore")?;
        drop(binding_guard);
        let local = backend.acquire(first.clone()).await?;
        assert_eq!(shell(&local, "cat /workspace/existing").await?, "existing");
        local.stop().await?;
        fs::set_permissions(&seed, Permissions::from_mode(0o444))?;
        let repo_a = SnapshotOnlyDisk::new(&seed, &store, None)?;
        let repo_b = SnapshotOnlyDisk::new(&seed, &store, None)?;
        assert_error_contains(backend.register_filesystem_disk_bindings(
            first.sandbox_id.clone(), None, vec![binding(DiskRole::Resource(0), &repo_a), binding(DiskRole::Resource(0), &repo_b)],
        ).await, "duplicate external filesystem disk role")?;
        let unknown = backend.register_filesystem_disk_bindings(
            first.sandbox_id.clone(), None, vec![binding(DiskRole::Resource(first.spec.mounts.len()), &repo_a)],
        ).await?;
        assert_error_contains(backend.acquire(first.clone()).await, "absent from the sandbox layout")?;
        // Drop the rejected registration before binding the real device.
        drop(unknown);
        let repo_a = SnapshotOnlyDisk::new(&seed, &store, None)?;
        let first_binding = backend.register_filesystem_disk_bindings(
            first.sandbox_id.clone(), None, vec![binding(DiskRole::Resource(0), &repo_a)],
        ).await?;
        let mut one_shot = first.clone();
        one_shot.lifecycle.idle_ttl = None;
        assert_error_contains(backend.acquire(one_shot).await, "fresh external filesystem disks require a warm sandbox")?;
        let second_binding = backend.register_filesystem_disk_bindings(
            second.sandbox_id.clone(), None, vec![binding(DiskRole::Resource(0), &repo_b)],
        ).await?;
        let a = backend.acquire(first.clone()).await?;
        let b = backend.acquire(second).await?;
        drop((first_binding, second_binding));
        assert_eq!(shell(&a, "cat /workspace/existing").await?, "existing");
        shell(&a, "test ! -e /workspace/repo/proof && printf first > /workspace/repo/proof && printf local > /workspace/proof && printf resource > /local/proof && sync").await?;
        shell(&b, "test ! -e /workspace/repo/proof && printf second > /workspace/repo/proof").await?;
        assert_eq!(shell(&a, "cat /workspace/repo/proof").await?, "first");
        assert_eq!(shell(&b, "cat /workspace/repo/proof").await?, "second");
        let (a_capture, b_capture) = tokio::join!(
            a.snapshot(SnapshotKind::Filesystem),
            b.snapshot(SnapshotKind::Filesystem),
        );
        backend.delete_snapshot(a_capture?).await?;
        backend.delete_snapshot(b_capture?).await?;

        let record = restored_machine(&backend, a.as_ref()).await?;
        let disk = workspace_disk(&config, record.workspace_id.as_deref().context("local workspace ID")?);
        assert_eq!(fs::metadata(&disk)?.len(), size);
        first.spec.image = a.effective_image().context("effective image")?;
        first.provider_state = a.provider_state();
        backend.shared.stop_machine_process(&record.machine_id).await?;
        let jail = jail_root(&config, &record.machine_id);
        let jailed_workspace = jail.join(DiskRole::Workspace.file_name(false));
        let workspace_inode = fs::metadata(&jailed_workspace)?.ino();
        fs::remove_file(&disk)?;
        assert_error_contains(backend.acquire(first.clone()).await, "restore the VM from a checkpoint")?;
        assert!(!disk.exists());
        assert_eq!(fs::metadata(&jailed_workspace)?.ino(), workspace_inode);
        fs::hard_link(&jailed_workspace, &disk)?;

        let resource = first.spec.mounts[1].host_path.join("volume.ext4");
        let jailed_resource = jail.join(DiskRole::Resource(1).file_name(false));
        let resource_inode = fs::metadata(&jailed_resource)?.ino();
        let saved_resource = resource.with_extension("original");
        fs::rename(&resource, &saved_resource)?;
        copy_sparse_reflink(&seed, &resource)?;
        let replacement_inode = fs::metadata(&resource)?.ino();
        assert_error_contains(backend.acquire(first.clone()).await, "restore the VM from a checkpoint")?;
        assert_eq!(fs::metadata(&jailed_resource)?.ino(), resource_inode);
        assert_eq!(fs::metadata(&resource)?.ino(), replacement_inode);
        fs::rename(&saved_resource, &resource)?;

        let a = backend.acquire(first.clone()).await?;
        assert_eq!(shell(&a, "cat /workspace/proof").await?, "local");
        assert_eq!(shell(&a, "cat /local/proof").await?, "resource");
        let snapshot = backend.suspend(first.clone(), SnapshotKind::Filesystem).await?;
        let view = backend.filesystem_snapshot(snapshot.clone()).await?;
        let local = view.disks.iter().find(|disk| disk.role == DiskRole::Workspace).context("workspace capture")?;
        assert!(local.file.is_some() && local.capture.is_complete());
        let committed = temp.path().join("committed-checkpoint");
        fs::write(&committed, &snapshot.bytes)?;
        File::open(committed)?.sync_all()?;
        assert!(disk.is_file());
        assert!(backend.reclaim_suspended_workspace(&first.sandbox_id, snapshot).await?);
        assert!(!disk.exists());
        assert_eq!(shell(&b, "cat /workspace/repo/proof").await?, "second");
        Ok::<_, anyhow::Error>(())
    }.await;
    let cleanup = backend.terminate_all().await;
    result?;
    cleanup?;
    Ok(())
}

#[test]
fn cleanup_recognizes_an_exited_process_before_its_parent_reaps_it() -> Result<()> {
    let root = tempfile::tempdir()?;
    let pid_path = root.path().join("firecracker.pid");
    let cgroup_events = root.path().join("cgroup.events");
    let mut child = Command::new("/bin/true").spawn()?;
    fs::write(&pid_path, child.id().to_string())?;
    let pid = Pid::from_raw(child.id().try_into()?).context("missing child PID")?;
    let descriptor = pidfd_open(pid, PidfdFlags::empty())?;
    let exited = wait_for_pidfd(&descriptor, Duration::from_secs(2))?;
    fs::write(&cgroup_events, "populated 1\n")?;
    let populated =
        stop_machine_process_blocking("already-stopped", &pid_path, root.path(), Duration::ZERO);
    std::thread::scope(|threads| -> Result<()> {
        let updater = threads.spawn(|| -> Result<()> {
            std::thread::sleep(Duration::from_millis(20));
            let next = root.path().join("next.events");
            fs::write(&next, "populated 0\n")?;
            fs::rename(next, &cgroup_events)?;
            Ok(())
        });
        let stopped = stop_machine_process_blocking(
            "already-stopped",
            &pid_path,
            root.path(),
            Duration::from_secs(2),
        );
        updater.join().expect("cgroup event writer panicked")?;
        stopped
    })?;
    fs::write(&cgroup_events, "populated 0\n")?;
    let empty =
        stop_machine_process_blocking("already-stopped", &pid_path, root.path(), Duration::ZERO);
    child.wait()?;
    assert!(exited);
    assert!(
        populated
            .unwrap_err()
            .to_string()
            .contains("populated cgroup")
    );
    empty
}
