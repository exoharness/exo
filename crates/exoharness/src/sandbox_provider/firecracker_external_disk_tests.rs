use super::super::tests::{native_request, shell};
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

    fn capture(&self, _destination: &Path) -> Result<FirecrackerDiskCapture> {
        let id = new_capture_key();
        let snapshot = self.store.join(&id);
        copy_sparse_reflink(&self.image, &snapshot)?;
        fs::set_permissions(&snapshot, Permissions::from_mode(0o444))?;
        Ok(FirecrackerDiskCapture::ProviderSnapshot {
            reference: FirecrackerProviderSnapshot {
                provider: "test".into(),
                id,
                durability: FirecrackerSnapshotDurability::CrossWorker,
            },
        })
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
    fn capture(&self, destination: &Path) -> Result<FirecrackerDiskCapture> {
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
    FirecrackerConfig {
        state_root: root.join("s"),
        allowed_local_images: vec![image.into()],
        image_size_gib: 1,
        workspace_size_gib: 1,
        ..Default::default()
    }
}

async fn register_loop_disks(
    backend: &FirecrackerSandboxBackend,
    sandbox_id: &SandboxId,
    snapshot: SnapshotPayload,
    base_image: PathBuf,
    disks: &[Arc<LoopDisk>],
) -> Result<(SnapshotPayload, FirecrackerFilesystemDisks)> {
    let partial = backend
        .import_lazy_filesystem_snapshot(
            snapshot,
            base_image,
            disks.iter().map(|disk| disk.backing.clone()).collect(),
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
    let source_config = config(&temp.path().join("a"), &image);
    let destination_config = config(&temp.path().join("b"), &image);
    let store = temp.path().join("provider");
    fs::create_dir(&store)?;
    let source = FirecrackerSandboxBackend::new(source_config.clone()).await?;
    let destination = FirecrackerSandboxBackend::new(destination_config.clone()).await?;
    let mut request = native_request(&source_config, "provider", &image)?;
    request.spec.mounts.clear();
    let owners = |disks: &[Arc<SnapshotOnlyDisk>]| {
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
        let registration = source
            .register_filesystem_disks(request.sandbox_id.clone(), ordinary.clone(), owners(&old))
            .await?;
        let running = source
            .acquire_from_snapshot(request.clone(), ordinary)
            .await?;
        drop(registration);
        assert!(
            old.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 0)
        );
        shell(
            &running,
            "printf overlay > /tmp/overlay-proof; printf workspace > /workspace/proof",
        )
        .await?;
        let snapshot = source
            .suspend(request.clone(), SnapshotKind::Filesystem)
            .await?;
        drop(running);
        assert!(
            old.iter()
                .all(|disk| disk.detaches.load(Ordering::SeqCst) == 1)
        );

        let storage = source.filesystem_snapshot_storage(snapshot.clone()).await?;
        assert!(storage.disks.iter().all(|disk| disk.file.is_none()));
        let descriptions = FirecrackerSandboxBackend::filesystem_snapshot_disk_captures(&snapshot)?;
        let references = descriptions
            .into_iter()
            .map(|capture| match capture {
                FirecrackerDiskCapture::ProviderSnapshot { reference } => Ok(reference),
                _ => bail!("provider capture produced a file"),
            })
            .collect::<Result<Vec<_>>>()?;
        assert!(
            references
                .iter()
                .all(|reference| store.join(&reference.id).is_file())
        );
        let mut worker_local = FilesystemManifest::from_payload(&snapshot)?;
        if let FirecrackerDiskCapture::ProviderSnapshot { reference } =
            &mut worker_local.disk_captures[0]
        {
            reference.durability = FirecrackerSnapshotDurability::WorkerLocal;
        }
        assert!(
            destination
                .import_external_filesystem_snapshot(
                    worker_local.payload()?,
                    storage.base_image.clone(),
                    vec![None; references.len()],
                )
                .await
                .err()
                .context("worker-local reference accepted")?
                .to_string()
                .contains("worker-local")
        );
        let imported = destination
            .import_external_filesystem_snapshot(
                snapshot,
                storage.base_image.clone(),
                vec![None; references.len()],
            )
            .await?;
        let resolve = || {
            references
                .iter()
                .map(|reference| {
                    SnapshotOnlyDisk::new(
                        &store.join(&reference.id),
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
            shell(&restored, "cat /tmp/overlay-proof /workspace/proof").await?,
            "overlayworkspace"
        );
        restored.stop().await?;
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
                .all(|reference| store.join(&reference.id).is_file())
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

#[test]
#[ignore = "requires root, XFS TMPDIR and loop devices"]
fn external_capture_and_detach_flush_buffered_host_writes() -> Result<()> {
    use std::os::unix::fs::FileExt;

    let root = tempfile::tempdir()?;
    let source = root.path().join("source");
    let size = 32 * 1024 * 1024;
    File::create(&source)?.set_len(size)?;
    let disk = LoopDisk::new(root.path(), 0, &source)?;
    disk.complete.store(true, Ordering::SeqCst);
    let device = OpenOptions::new().write(true).open(&disk.device)?;
    let attached = AttachedDisks {
        key: new_capture_key(),
        disks: vec![AttachedDisk::open(
            disk.clone(),
            "overlay.ext4".into(),
            size,
        )?],
    };
    device.write_all_at(b"last write", 4096)?;
    let destination = root.path().join("captured");
    assert_eq!(
        attached.disks[0].capture(&destination)?,
        FirecrackerDiskCapture::CompleteFile
    );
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
    assert!(AttachedDisk::open(disk.clone(), "overlay.ext4".into(), size).is_err());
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
    assert!(AttachedDisk::open(disk.clone(), "overlay.ext4".into(), size / 2).is_err());
    let identity = AttachedDisk::open(disk.clone(), "workspace.ext4".into(), size / 2)?;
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
    let temp = tempfile::Builder::new().prefix("ext-").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = config(temp.path(), &image);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let mut request = native_request(&config, "external", &image)?;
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
        wrong.base_image_sha256 = "0".repeat(64);
        for lazy in [true, false] {
            let result = if lazy {
                backend.import_lazy_filesystem_snapshot(wrong.payload()?, files.base_image.clone(), files.disks.clone()).await
            } else {
                backend.import_filesystem_snapshot(wrong.payload()?, files.base_image.clone(), files.disks.clone()).await
            };
            assert!(result.unwrap_err().to_string().contains("base image does not match"));
            assert!(!base_image_cache_path(&config, &wrong.base_image_sha256).exists());
        }
        let disks = files.disks.iter().enumerate()
            .map(|(i, source)| LoopDisk::new(temp.path(), i, source)).collect::<Result<Vec<_>>>()?;
        let (partial, registration) = register_loop_disks(&backend, &request.sandbox_id, snapshot, files.base_image.clone(), &disks).await?;
        let mut mismatched = FilesystemManifest::from_payload(&partial)?;
        mismatched.key = new_capture_key();
        let error = backend.acquire_from_snapshot(request.clone(), mismatched.payload()?).await
            .err().context("mismatched external disks accepted")?;
        assert!(error.to_string().contains("another filesystem snapshot"));
        let handle = backend.acquire_from_snapshot(request.clone(), partial).await?;
        let record = restored_machine(&backend, handle.as_ref()).await?;
        let names = FilesystemLayout::from_spec(&request.spec).disk_names();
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
        let mut resumed = request.clone();
        resumed.spec.image = record.resolved_image.clone();
        resumed.provider_state = handle.provider_state();
        backend.shared.stop_machine_process(&record.machine_id).await?;
        let handle: Arc<dyn ManagedSandboxHandle> = Arc::new(backend.acquire_resolved(
            FirecrackerRequest { sandbox: resumed, egress_proxy: None }).await?);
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
        let record = restored_machine(&backend, handle.as_ref()).await?;
        let id = record.machine_id.clone();
        let mut resolved = request.clone();
        resolved.spec.image = record.resolved_image.clone();
        resolved.provider_state = handle.provider_state();
        let resolved = FirecrackerRequest {
            sandbox: resolved,
            egress_proxy: None,
        };
        backend.shared.stop_machine_process(&id).await?;
        let ownership = backend
            .shared
            .active_filesystem_disks
            .lock()
            .expect("disk owners")
            .remove(&id)
            .context("active ownership")?;
        assert!(
            backend
                .acquire_resolved(resolved.clone())
                .await
                .err()
                .context("ownerless restart accepted")?
                .to_string()
                .contains("ownership is unavailable")
        );
        assert!(!process_running(&backend.shared.pid_path(&id)));
        backend
            .shared
            .active_filesystem_disks
            .lock()
            .expect("disk owners")
            .insert(id.clone(), ownership);
        let restarted: Arc<dyn ManagedSandboxHandle> =
            Arc::new(backend.acquire_resolved(resolved.clone()).await?);
        assert_eq!(
            shell(&restarted, "cat /tmp/overlay-proof").await?,
            "external"
        );
        backend.shared.stop_machine_process(&id).await?;
        // A node pointing to another live block device cannot be reused on restart.
        let other = LoopDisk::new(temp.path(), 1, &files.disks[0])?;
        let node = jail_root(&config, &id).join("overlay.block");
        fs::remove_file(&node)?;
        install_block_device(&other.device, &node, jailer_uid(&config, &record)?)?;
        assert!(
            backend
                .acquire_resolved(resolved.clone())
                .await
                .err()
                .context("stale node accepted")?
                .to_string()
                .contains("generation changed")
        );
        assert!(!process_running(&backend.shared.pid_path(&id)));
        fs::remove_file(&node)?;
        install_block_device(&disk.device, &node, jailer_uid(&config, &record)?)?;
        let restarted: Arc<dyn ManagedSandboxHandle> =
            Arc::new(backend.acquire_resolved(resolved).await?);
        assert_eq!(
            shell(&restarted, "cat /tmp/overlay-proof").await?,
            "external"
        );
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
    let mut child = Command::new("/bin/true").spawn()?;
    fs::write(&pid_path, child.id().to_string())?;
    let pid = Pid::from_raw(child.id().try_into()?).context("missing child PID")?;
    let descriptor = pidfd_open(pid, PidfdFlags::empty())?;
    let exited = wait_for_pidfd(&descriptor, Duration::from_secs(2))?;
    let result = stop_machine_process_blocking("already-stopped", &pid_path, Duration::ZERO);
    child.wait()?;
    assert!(exited);
    result
}
