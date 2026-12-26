use super::super::tests::{native_request, shell};
use super::tests::native_config;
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

    fn capture(&self, attempt_id: &str, _destination: &Path) -> Result<FirecrackerDiskCapture> {
        self.attempts.lock().unwrap().push(attempt_id.to_owned());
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
        match Command::new("losetup")
            .arg("--detach")
            .arg(&self.device)
            .status()
        {
            Ok(status) if status.success() => {}
            result => eprintln!("loop device cleanup: {result:?}"),
        }
        if let Err(error) = fs::remove_file(&self.backing) {
            eprintln!("backing cleanup: {error}");
        }
    }
}

fn config(root: &Path, image: &str) -> FirecrackerConfig {
    native_config(root.join("s"), image)
}

async fn register_loop_disks(
    backend: &FirecrackerSandboxBackend,
    sandbox_id: &SandboxId,
    snapshot: SnapshotPayload,
    base_image: PathBuf,
    disks: &[Arc<LoopDisk>],
) -> Result<(SnapshotPayload, FirecrackerFilesystemDisks)> {
    let partial = backend
        .import_filesystem_snapshot_disks(
            snapshot,
            base_image,
            disks
                .iter()
                .map(|disk| {
                    FirecrackerFilesystemImportDisk::CallerManagedFile(disk.backing.clone())
                })
                .collect(),
            FirecrackerFilesystemBaseVerification::Verify,
        )
        .await?;
    let owners = disks
        .iter()
        .cloned()
        .map(|disk| disk as Arc<dyn FirecrackerFilesystemDisk>)
        .collect();
    let registration = backend
        .register_filesystem_disks(sandbox_id.clone(), partial.clone(), owners)
        .await?;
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
#[ignore = "requires Linux root, KVM, loop devices and XFS TMPDIR"]
async fn native_provider_snapshot_restores_without_backing_files() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("p").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let mut source_config = config(&temp.path().join("a"), &image);
    source_config.snapshot_budget_bytes = 2 * 1024 * 1024 * 1024;
    let destination_config = config(&temp.path().join("b"), &image);
    let store = temp.path().join("provider");
    fs::create_dir(&store)?;
    let source = FirecrackerSandboxBackend::new(source_config.clone()).await?;
    let destination = FirecrackerSandboxBackend::new(destination_config.clone()).await?;
    let request = native_request(&source_config, "provider", &image)?;
    let owners = |disks: &[Arc<SnapshotOnlyDisk>]| -> Vec<Arc<dyn FirecrackerFilesystemDisk>> {
        disks
            .iter()
            .map(|disk| disk.clone() as Arc<dyn FirecrackerFilesystemDisk>)
            .collect()
    };
    let result: Result<()> = async {
        let seed = source.acquire(request.clone()).await?;
        let ordinary = source
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        drop(seed);
        let files = source.filesystem_snapshot_files(ordinary.clone()).await?;
        let old = files
            .disks
            .iter()
            .map(|path| SnapshotOnlyDisk::new(path, &store, None))
            .collect::<Result<Vec<_>>>()?;
        let old_generation = disk_sequence(&File::open(old[0].device_path())?)?;
        let alias_path = temp.path().join("alternate-device");
        std::os::unix::fs::symlink(old[0].device_path(), &alias_path)?;
        let alias: Arc<dyn FirecrackerFilesystemDisk> = Arc::new(DeviceAlias {
            path: alias_path,
            disk: Arc::clone(&old[0]),
        });
        let mut duplicate = owners(&old);
        duplicate[1] = Arc::clone(&alias);
        let error = source.register_filesystem_disks(request.sandbox_id.clone(), ordinary.clone(), duplicate)
            .await.err().context("aliased device accepted twice in one set")?;
        assert!(error.to_string().contains("duplicate devices"));
        let registration = source
            .register_filesystem_disks(request.sandbox_id.clone(), ordinary.clone(), owners(&old))
            .await?;
        let mut alternate_disks = owners(&old);
        alternate_disks[0] = alias;
        let mut alternate = FilesystemManifest::from_payload(&ordinary)?;
        alternate.metadata.sandbox_id = "alias".into();
        let error = source.register_filesystem_disks(alternate.metadata.sandbox_id.clone(), alternate.payload()?, alternate_disks.clone())
            .await.err().context("aliased device accepted across pending registrations")?;
        assert!(error.to_string().contains("already attached or registered"));
        let running = source
            .acquire_from_snapshot(request.clone(), ordinary.clone())
            .await?;
        drop(registration);
        let error = source.register_filesystem_disks(request.sandbox_id.clone(), ordinary, alternate_disks)
            .await.err().context("aliased device accepted while still active")?;
        assert!(error.to_string().contains("already attached or registered"));
        assert!(
            old.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 0)
        );
        shell(
            &running,
            "printf overlay > /tmp/overlay-proof; printf workspace > /workspace/proof; printf resource > /repo/proof",
        )
        .await?;
        let provider_references = |snapshot: &FirecrackerFilesystemSnapshot| {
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
                .collect::<Result<Vec<_>>>()
        };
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
                    error.to_string().contains("injected provider capture failure"),
                    "{error:#}"
                ),
                Failure::ManifestSize => assert!(
                    error.to_string().contains("capture manifest exceeds its limit"),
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
        assert!(source.shared.filesystem_teardown_pending(&record.machine_id));
        assert!(old.iter().all(|disk| disk.detaches.load(Ordering::SeqCst) == 0));
        {
            let _guard = source.shared.lifecycle_locks.lock_machine(&record.machine_id).await;
            *source.shared.stop_cgroup_override.lock().unwrap() = Some(broken_cgroup);
            let error = source.shared.finish_filesystem_teardown(&record.machine_id)
                .await.unwrap_err();
            assert!(error.to_string().contains("checking Firecracker cgroup"));
        }
        assert_eq!(
            observe_machine_process(&source.shared.pid_path(&record.machine_id))?,
            Some(false)
        );
        assert!(old.iter().all(|disk| disk.detaches.load(Ordering::SeqCst) == 0));
        let storage = source.filesystem_snapshot(suspended.clone()).await?;
        let references = provider_references(&storage)?;
        assert!(references.iter().all(|reference| snapshot_path(reference).is_file()));
        // The public acquisition path retries cleanup before admitting a new VM.
        let mut next_request = request.clone();
        next_request.sandbox_id = "after-suspend".into();
        next_request.spec.mounts.clear();
        next_request.spec.durable_file_systems.clear();
        next_request.spec.default_workdir = "/".into();
        let next = source.acquire(next_request).await?;
        assert!(!source.shared.filesystem_teardown_pending(&record.machine_id));
        next.stop().await?;
        drop(running);
        assert!(
            old.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 1)
        );

        let previous_storage = source.filesystem_snapshot(previous).await?;
        assert_eq!(provider_references(&previous_storage)?, previous_references);
        assert!(previous_references.iter().all(|reference| snapshot_path(reference).is_file()));

        let mut worker_local = FilesystemManifest::from_payload(&suspended)?;
        if let FirecrackerDiskCapture::ProviderSnapshot { reference } =
            &mut worker_local.disks[0].capture
        {
            reference.durability = FirecrackerSnapshotDurability::WorkerLocal;
        }
        assert!(
            destination
                .import_filesystem_snapshot_disks(
                    worker_local.payload()?,
                    storage.base_image.clone(),
                    references
                        .iter()
                        .map(|_| FirecrackerFilesystemImportDisk::ProviderReference)
                        .collect(),
                    FirecrackerFilesystemBaseVerification::Verify,
                )
                .await
                .err()
                .context("worker-local reference accepted")?
                .to_string()
                .contains("worker-local")
        );
        let imported = destination
            .import_filesystem_snapshot_disks(
                suspended,
                storage.base_image.clone(),
                references
                    .iter()
                    .map(|_| FirecrackerFilesystemImportDisk::ProviderReference)
                    .collect(),
                FirecrackerFilesystemBaseVerification::Verify,
            )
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
        let registration = destination
            .register_filesystem_disks(request.sandbox_id.clone(), imported.clone(), owners(&new))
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
            shell(&restored, "cat /tmp/overlay-proof /workspace/proof /repo/proof").await?,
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
        assert!(
            cleanup
                .err()
                .context("cleanup accepted unreadable PID")?
                .to_string()
                .contains("reading Firecracker pid")
        );
        assert!(
            new.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 0)
        );
        assert_eq!(shell(&restored, "cat /workspace/proof").await?, "workspace");
        destination.shutdown_external_filesystems().await?;
        assert!(
            new.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 1)
        );
        drop(registration);

        let failed = resolve()?;
        let _registration = destination
            .register_filesystem_disks(
                request.sandbox_id.clone(),
                imported.clone(),
                owners(&failed),
            )
            .await?;
        fs::remove_file(failed[0].device_path())?;
        assert!(
            destination
                .acquire_from_snapshot(request.clone(), imported)
                .await
                .is_err()
        );
        assert!(
            failed
                .iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 1)
        );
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
    let attached = Arc::new(AttachedDisks {
        key: new_capture_key(),
        disks: vec![AttachedDisk::open(disk.clone(), DiskRole::Overlay, size)?],
        claimed: false,
    });
    device.write_all_at(b"last write", 4096)?;
    let captured = root.path().join("captured");
    fs::create_dir(&captured)?;
    assert_eq!(
        attached.capture("attempt", &captured).await?,
        vec![DiskManifest {
            role: DiskRole::Overlay,
            capacity: size,
            capture: FirecrackerDiskCapture::CompleteFile
        }],
    );
    let destination = captured.join("overlay.ext4");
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
    assert!(AttachedDisk::open(disk.clone(), DiskRole::Overlay, size).is_err());
    Ok(())
}

#[test]
#[ignore = "requires root, XFS TMPDIR, loop devices and ext4 utilities"]
fn external_workspace_growth_uses_the_device_and_preserves_sparse_backing() -> Result<()> {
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
    assert!(AttachedDisk::open(disk.clone(), DiskRole::Overlay, size / 2).is_err());
    let identity = AttachedDisk::open(disk.clone(), DiskRole::Workspace, size / 2)?;
    let other = LoopDisk::new(root.path(), 1, &image)?;
    let node = disk.backing.with_extension("block");
    install_block_device(&other.device, &node, 65534)?;
    assert!(grow_workspace(&disk.backing, size, 65534, Some((size / 2, &identity))).is_err());
    fs::remove_file(&node)?;
    install_block_device(&disk.device, &disk.backing.with_extension("block"), 65534)?;
    grow_workspace(&disk.backing, size, 65534, Some((size / 2, &identity)))?;
    let mut count = [0; 4];
    File::open(&disk.device)?.read_exact_at(&mut count, 1028)?;
    assert_eq!(u64::from(u32::from_le_bytes(count)) * 4096, size);
    File::open(&disk.backing)?.read_exact_at(&mut count, 1028)?;
    assert_eq!(count, [0; 4]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Linux root, KVM, loop devices, Python guest image, and XFS TMPDIR"]
async fn native_external_disks_capture_and_recover() -> Result<()> {
    use std::num::NonZeroU64;

    let temp = tempfile::Builder::new().prefix("ext-").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = config(temp.path(), &image);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let mut request = native_request(&config, "external", &image)?;
    let workspace_size = 128 * 1024 * 1024;
    request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(workspace_size);
    let result: Result<()> = async {
        let source = backend.acquire(request.clone()).await?;
        shell(&source, "printf root > /tmp/overlay-proof; printf workspace > /workspace/proof; printf repository > /repo/proof").await?;
        request.provider_state = source.provider_state();
        let snapshot = backend.suspend(request.clone(), SnapshotKind::Filesystem).await?;
        drop(source);
        request.provider_state = None;
        let files = backend.filesystem_snapshot_files(snapshot.clone()).await?;
        // An unverified lazy base must never poison the shared digest cache.
        let mut wrong = FilesystemManifest::from_payload(&snapshot)?;
        wrong.metadata.base_image_sha256 = "0".repeat(64);
        for lazy in [true, false] {
            let result = if lazy {
                backend.import_filesystem_snapshot_disks(wrong.payload()?, files.base_image.clone(), files.disks.iter().cloned().map(FirecrackerFilesystemImportDisk::CallerManagedFile).collect(), FirecrackerFilesystemBaseVerification::Verify).await
            } else {
                backend.import_filesystem_snapshot(wrong.payload()?, files.base_image.clone(), files.disks.clone()).await
            };
            assert!(result.unwrap_err().to_string().contains("base image does not match"));
            assert!(!base_image_cache_path(&config, &wrong.metadata.base_image_sha256).exists());
        }
        let grown_workspace = temp.path().join("grown-workspace.ext4");
        copy_sparse_reflink(&files.disks[1], &grown_workspace)?;
        let grown_size = workspace_size * 2;
        File::options().write(true).open(&grown_workspace)?.set_len(grown_size)?;
        request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(grown_size);
        let disks = files.disks.iter().enumerate()
            .map(|(i, source)| {
                let source = if i == 1 { &grown_workspace } else { source };
                LoopDisk::new(temp.path(), i, source)
            }).collect::<Result<Vec<_>>>()?;
        let partial = backend.import_filesystem_snapshot_disks(
            snapshot,
            files.base_image.clone(),
            files.disks.iter().cloned().map(FirecrackerFilesystemImportDisk::CallerManagedFile).collect(),
            FirecrackerFilesystemBaseVerification::Verify,
        ).await?;
        let registration = backend.register_filesystem_disks(
            request.sandbox_id.clone(),
            partial.clone(),
            disks.iter().cloned().map(|disk| disk as Arc<dyn FirecrackerFilesystemDisk>).collect(),
        ).await?;
        let mut mismatched = FilesystemManifest::from_payload(&partial)?;
        mismatched.metadata.key = new_capture_key();
        let error = backend.acquire_from_snapshot(request.clone(), mismatched.payload()?).await
            .err().context("mismatched external disks accepted")?;
        assert!(error.to_string().contains("another filesystem snapshot"));
        let handle = backend.acquire_from_snapshot(request.clone(), partial).await?;
        let record = restored_machine(&backend, handle.as_ref()).await?;
        let names = FilesystemLayout::from_spec(&request.spec).disk_roles().map(|role| role.file_name(false)).collect::<Vec<_>>();
        for (name, disk) in names.iter().zip(&disks) {
            let jailed = jail_root(&config, &record.machine_id).join(name);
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
        assert_eq!(fs::metadata(workspace_disk(&config, workspace_id))?.len(), workspace_size);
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
        assert!(!backend.filesystem_snapshot_files(partial.clone()).await?.complete);
        assert!(backend.acquire_from_snapshot(request.clone(), partial).await.err()
            .context("partial restore accepted without registration")?.to_string().contains("requires external disks"));
        for disk in &weak { disk.upgrade().context("disk owner lost")?.complete.store(true, Ordering::SeqCst); }
        let full = handle.snapshot(SnapshotKind::Filesystem).await?;
        assert!(backend.filesystem_snapshot_files(full.clone()).await?.complete);
        handle.stop().await?;
        drop(handle);
        assert!(weak.iter().all(|disk| disk.upgrade().is_none()));
        let restored = backend.acquire_from_snapshot(request.clone(), full).await?;
        assert_eq!(shell(&restored, "cat /tmp/overlay-proof /workspace/proof /repo/proof").await?, "grownupdatedlatest");
        Ok(())
    }.await;
    let cleanup = backend.terminate_all().await;
    result?;
    cleanup?;
    Ok(())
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
        let files = backend.filesystem_snapshot_files(snapshot.clone()).await?;
        let disk = LoopDisk::new(temp.path(), 0, &files.disks[0])?;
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
        assert!(
            backend
                .acquire(resolved.clone())
                .await
                .err()
                .context("ownerless restart accepted")?
                .to_string()
                .contains("ownership is unavailable")
        );
        let error = backend
            .acquire(request.clone())
            .await
            .err()
            .context("ownerless sandbox accepted without provider state")?;
        assert!(
            error
                .to_string()
                .contains("external disks require filesystem suspend")
        );
        backend
            .shutdown_request(resolved.clone(), ShutdownMode::FailedAcquire)
            .await?;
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
        let other = LoopDisk::new(temp.path(), 1, &files.disks[0])?;
        let node = jail_root(&config, &id).join("overlay.block");
        fs::remove_file(&node)?;
        install_block_device(&other.device, &node, jailer_uid(&config, &record)?)?;
        assert!(
            backend
                .acquire(resolved.clone())
                .await
                .err()
                .context("stale node accepted")?
                .to_string()
                .contains("generation changed")
        );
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
    let files = backend.filesystem_snapshot_files(snapshot.clone()).await?;
    let disk = LoopDisk::new(temp.path(), 2, &files.disks[0])?;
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
    let error = backend
        .acquire_resolved(FirecrackerRequest {
            sandbox: request,
            egress_proxy: None,
        })
        .await
        .err()
        .context("external runtime replacement accepted")?;
    assert!(
        error
            .to_string()
            .contains("external disks require filesystem suspend")
    );
    assert!(
        backend
            .shared
            .load_machine_record(&id)
            .await?
            .context("allocation lost")?
            .external_disks
    );
    backend.terminate_all().await?;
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
