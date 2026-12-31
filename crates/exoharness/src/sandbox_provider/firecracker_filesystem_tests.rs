use super::*;

pub(super) fn captured_file(disk: &FirecrackerFilesystemSnapshotDisk) -> Result<&Path> {
    disk.file.as_deref().context("missing local capture")
}

#[cfg(target_os = "linux")]
pub(super) fn materialized_imports(
    snapshot: &FirecrackerFilesystemSnapshot,
) -> Result<Vec<(DiskRole, FirecrackerFilesystemImportDisk)>> {
    snapshot
        .disks
        .iter()
        .map(|disk| {
            Ok((
                disk.role,
                FirecrackerFilesystemImportDisk::CapturedFile(captured_file(disk)?.to_owned()),
            ))
        })
        .collect()
}

fn open_capture(
    config: &FirecrackerConfig,
    payload: SnapshotPayload,
) -> Result<FirecrackerFilesystemSnapshot> {
    open_capture_manifest(config, &FilesystemManifest::from_payload(&payload)?)
}

fn fixture(config: &FirecrackerConfig) -> Result<SnapshotPayload> {
    // The original wire format had a size per disk and no capture kinds.
    let payload = SnapshotPayload {
        format: SnapshotFormat::FirecrackerFilesystemRef,
        bytes: Bytes::from(format!(
            r#"{{"template":false,"key":"{}","sandbox_id":"filesystem-test","base_image_sha256":"{}","layout":{{"workdir":"/workspace","workspaces":[],"mounts":[]}},"disk_sizes":[4]}}"#,
            "a".repeat(64),
            "b".repeat(64)
        )),
    };
    let manifest = FilesystemManifest::from_payload(&payload)?;
    let directory = manifest.directory(config);
    fs::create_dir_all(&directory)?;
    File::create(directory.join("lease"))?;
    fs::write(directory.join("manifest.json"), &payload.bytes)?;
    for name in ["base.ext4", "overlay.ext4"] {
        fs::write(directory.join(name), b"disk")?;
        fs::set_permissions(directory.join(name), Permissions::from_mode(0o444))?;
    }
    Ok(payload)
}

#[test]
fn filesystem_purpose_decodes_legacy_checkpoints_and_rejects_conflicting_flags() -> Result<()> {
    let key = "a".repeat(64);
    for (fields, purpose) in [
        (
            serde_json::json!({"template": false}),
            FilesystemPurpose::Checkpoint { original_key: None },
        ),
        (
            serde_json::json!({"template": false, "original_checkpoint_key": key}),
            FilesystemPurpose::Checkpoint {
                original_key: Some(key.clone()),
            },
        ),
        (
            serde_json::json!({"template": true}),
            FilesystemPurpose::Template,
        ),
        (
            serde_json::json!({"template": false, "prepared_fork": true}),
            FilesystemPurpose::PreparedFork,
        ),
    ] {
        assert_eq!(
            serde_json::from_value::<FilesystemPurpose>(fields.clone())?,
            purpose
        );
        assert_eq!(serde_json::to_value(purpose)?, fields);
    }
    assert!(
        serde_json::from_value::<FilesystemPurpose>(
            serde_json::json!({"template": true, "prepared_fork": true})
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn duplicate_restore_destinations_are_rejected() -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("resource.ext4");
    fs::write(&target, b"existing disk")?;
    let targets = [
        (root.path().join("resource-0.ext4"), Some(target.clone())),
        (root.path().join("resource-1.ext4"), Some(target.clone())),
    ];
    let error = lock_restore_destinations(&targets)
        .err()
        .context("duplicate destinations must fail")?;
    assert!(
        error
            .to_string()
            .contains("duplicate filesystem restore destination")
    );
    assert_eq!(fs::read(&target)?, b"existing disk");
    assert!(!target.with_extension("lock").exists());
    Ok(())
}

#[test]
fn restore_reservation_reads_the_saved_grant_before_admission() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: root.path().into(),
        memory_overhead_percent: 25,
        ..Default::default()
    };
    let mut manifest = FilesystemManifest::from_payload(&fixture(&config)?)?;
    manifest.metadata.resource_grant = SandboxResourceShape::new(2, 8192);
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: super::super::tests::test_shared(config, HashMap::new())?,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    for partial in [false, true] {
        manifest.disks[0].capture = if partial {
            FirecrackerDiskCapture::CallerManagedFile
        } else {
            FirecrackerDiskCapture::CompleteFile
        };
        let payload = manifest.payload()?;
        for (request, expected) in [
            ((1, 512), (2, 10240)),
            ((4, 4096), (4, 10240)),
            ((1, 16384), (2, 20480)),
        ] {
            assert_eq!(
                backend.host_resource_reservation(
                    SandboxResourceShape::new(request.0, request.1).unwrap(),
                    Some(&payload),
                )?,
                SandboxResourceShape::new(expected.0, expected.1).unwrap()
            );
        }
    }
    Ok(())
}

#[test]
fn required_disks_are_validated_and_upload_lease_prevents_deletion() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let payload = fixture(&config)?;
    let capture = open_capture(&config, payload.clone())?;
    assert!(delete_capture(&config, payload.clone()).is_err());
    let disk = captured_file(&capture.disks[0])?.to_owned();
    assert!(disk.exists());
    drop(capture);
    fs::set_permissions(&disk, Permissions::from_mode(0o644))?;
    assert!(open_capture(&config, payload.clone()).is_err());
    fs::write(&disk, b"truncated")?;
    fs::set_permissions(&disk, Permissions::from_mode(0o444))?;
    assert!(open_capture(&config, payload.clone()).is_err());
    fs::remove_file(&disk)?;
    assert!(open_capture(&config, payload.clone()).is_err());
    delete_capture(&config, payload.clone())?;
    delete_capture(&config, payload)?;
    Ok(())
}

#[tokio::test]
async fn restored_base_stays_resolvable_after_capture_deletion_and_is_deduplicated() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let payload = fixture(&config)?;
    let capture = open_capture(&config, payload.clone())?;
    fs::set_permissions(&capture.base_image, Permissions::from_mode(0o644))?;
    let mut image = vec![0; 4096];
    image[1080..1082].copy_from_slice(&[0x53, 0xef]);
    fs::write(&capture.base_image, image)?;
    fs::set_permissions(&capture.base_image, Permissions::from_mode(0o444))?;
    let digest =
        crate::sandbox_provider::firecracker_image::sha256_hex_of_file(&capture.base_image)?;
    let cached = cache_base_image(&config, &capture.base_image, &digest)?;
    let duplicate = temp.path().join("another-base.ext4");
    fs::copy(&cached, &duplicate)?;
    assert_eq!(cache_base_image(&config, &duplicate, &digest)?, cached);
    assert_eq!(
        fs::metadata(&cached)?.ino(),
        fs::metadata(&capture.base_image)?.ino()
    );
    assert!(delete_capture(&config, payload.clone()).is_err());
    drop(capture);
    delete_capture(&config, payload)?;
    assert_eq!(
        crate::sandbox_provider::firecracker_image::resolve_image(
            &config.state_root,
            cached.to_str().context("image path is not UTF-8")?,
            1,
            &[],
            &[],
        )
        .await?,
        cached
    );
    Ok(())
}

#[test]
fn imported_base_cache_hit_does_not_read_the_supplied_image() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: root.path().into(),
        ..Default::default()
    };
    let source = root.path().join("source.ext4");
    fs::write(&source, b"immutable base")?;
    fs::set_permissions(&source, Permissions::from_mode(0o444))?;
    let digest = crate::sandbox_provider::firecracker_image::sha256_hex_of_file(&source)?;
    let cached = cache_base_image(&config, &source, &digest)?;
    fs::remove_file(&source)?;
    let imported = root.path().join("imported.ext4");
    prepare_imported_base(&config, &source, &digest, &imported)?;
    assert_eq!(fs::metadata(&cached)?.ino(), fs::metadata(&imported)?.ino());
    let rejected = root.path().join("rejected.ext4");
    fs::set_permissions(&cached, Permissions::from_mode(0o644))?;
    assert!(
        prepare_imported_base(&config, &source, &digest, &rejected)
            .unwrap_err()
            .to_string()
            .contains("cached filesystem base is invalid")
    );
    fs::set_permissions(&imported, Permissions::from_mode(0o444))?;
    fs::remove_file(&cached)?;
    std::os::unix::fs::symlink(&imported, &cached)?;
    assert!(
        link_cached_base(&cached, &rejected)
            .unwrap_err()
            .to_string()
            .contains("cached filesystem base is invalid")
    );
    assert!(!rejected.exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires root and TMPDIR on a reflink-capable filesystem"]
async fn filesystem_import_budget_rejection_cleans_up_and_allows_retry() -> Result<()> {
    let source = tempfile::tempdir()?;
    let source_config = FirecrackerConfig {
        state_root: source.path().into(),
        ..Default::default()
    };
    let payload = fixture(&source_config)?;
    let files = open_capture(&source_config, payload.clone())?;
    let mut manifest = FilesystemManifest::from_payload(&payload)?;
    manifest.metadata.base_image_sha256 =
        crate::sandbox_provider::firecracker_image::sha256_hex_of_file(&files.base_image)?;
    let payload = manifest.payload()?;

    let target = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: target.path().into(),
        snapshot_budget_bytes: 1,
        ..Default::default()
    };
    let captures = manifest.directory(&config).parent().unwrap().to_path_buf();
    let mut backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: super::super::tests::test_shared(config.clone(), HashMap::new())?,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    let error = backend
        .import_filesystem_snapshot_disks(
            payload.clone(),
            files.base_image.clone(),
            materialized_imports(&files)?,
        )
        .await
        .unwrap_err()
        .context("importing filesystem snapshot");
    let accounted_bytes = match error {
        crate::SandboxError::Failure {
            failure:
                crate::SandboxFailure::SnapshotBudgetExhausted {
                    limit_bytes,
                    accounted_bytes,
                },
            ..
        } => {
            assert_eq!(limit_bytes, 1);
            assert!(accounted_bytes > limit_bytes);
            accounted_bytes
        }
        other => panic!("expected snapshot capacity error, got {other:?}"),
    };
    // An empty namespace proves neither a published capture nor staging files remain.
    assert_eq!(fs::read_dir(&captures)?.count(), 0);
    assert_eq!(retained_snapshot_bytes(&config)?, 0);

    Arc::get_mut(&mut backend.shared)
        .context("import retained the backend state")?
        .config
        .snapshot_budget_bytes = accounted_bytes;
    let imported = backend
        .import_filesystem_snapshot_disks(
            payload,
            files.base_image.clone(),
            materialized_imports(&files)?,
        )
        .await?;
    let imported_manifest = FilesystemManifest::from_payload(&imported)?;
    assert_ne!(imported_manifest.metadata.key, manifest.metadata.key);
    assert_eq!(fs::read_dir(&captures)?.count(), 1);
    let imported_files = backend.filesystem_snapshot(imported.clone()).await?;
    assert_eq!(
        fs::read(&imported_files.base_image)?,
        fs::read(&files.base_image)?
    );
    assert_eq!(imported_files.disks.len(), files.disks.len());
    for (imported, source) in imported_files.disks.iter().zip(&files.disks) {
        assert_eq!(
            fs::read(captured_file(imported)?)?,
            fs::read(captured_file(source)?)?
        );
    }
    assert_eq!(retained_snapshot_bytes(&config)?, accounted_bytes);
    drop(imported_files);
    backend.delete_snapshot(imported).await?;
    assert_eq!(fs::read_dir(captures)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn prepared_fork_rejects_the_source_sandbox_as_a_target() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: root.path().into(),
        ..Default::default()
    };
    let payload = fixture(&config)?;
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: super::super::tests::test_shared(config, HashMap::new())?,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    let error = backend
        .import_prepared_filesystem_fork(
            "filesystem-test".into(),
            payload,
            root.path().join("missing"),
            Vec::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("new sandbox ID"));
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires root and TMPDIR on a reflink-capable filesystem"]
async fn prepared_fork_imports_into_its_own_capture_namespace() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: root.path().into(),
        ..Default::default()
    };
    let source = fixture(&config)?;
    let files = open_capture(&config, source.clone())?;
    let mut manifest = FilesystemManifest::from_payload(&source)?;
    manifest.metadata.base_image_sha256 =
        crate::sandbox_provider::firecracker_image::sha256_hex_of_file(&files.base_image)?;
    manifest.metadata.resource_grant = SandboxResourceShape::new(2, 8192);
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: super::super::tests::test_shared(config.clone(), HashMap::new())?,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    let first = backend
        .import_prepared_filesystem_fork(
            "first-fork".into(),
            manifest.payload()?,
            files.base_image.clone(),
            materialized_imports(&files)?,
        )
        .await?;
    let second = backend
        .import_prepared_filesystem_fork(
            "second-fork".into(),
            manifest.payload()?,
            files.base_image.clone(),
            materialized_imports(&files)?,
        )
        .await?;
    let first_manifest = FilesystemManifest::from_payload(&first)?;
    let second_manifest = FilesystemManifest::from_payload(&second)?;
    assert_ne!(
        first_manifest.directory(&config),
        second_manifest.directory(&config)
    );
    assert_eq!(first_manifest.metadata.sandbox_id, "first-fork");
    assert_eq!(
        first_manifest.metadata.purpose,
        FilesystemPurpose::PreparedFork
    );
    assert_eq!(first_manifest.metadata.resource_grant, None);
    backend.delete_snapshot(first).await?;
    assert_eq!(
        fs::read(captured_file(
            &backend.filesystem_snapshot(second).await?.disks[0]
        )?)?,
        b"disk",
    );
    assert!(open_capture(&config, source).is_ok());
    Ok(())
}

#[test]
fn restored_disks_leave_previous_contents_until_commit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let staged = temp.path().join("staged.ext4");
    let target = temp.path().join("workspace.ext4");
    fs::write(&staged, b"captured")?;
    fs::write(&target, b"previous")?;
    let install = || InstalledDisks {
        targets: vec![(staged.clone(), target.clone())],
        _locks: vec![],
    };
    drop(install());
    assert_eq!(fs::read(&target)?, b"previous");
    install().commit()?;
    assert_eq!(fs::read(&target)?, b"captured");
    assert_eq!(fs::metadata(&target)?.ino(), fs::metadata(&staged)?.ino());
    Ok(())
}

#[test]
fn malformed_references_fail_before_accessing_host_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let mut manifest = FilesystemManifest::from_payload(&fixture(&config)?)?;
    manifest.metadata.key = "../../outside".into();
    assert!(FilesystemManifest::from_payload(&manifest.payload()?).is_err());
    manifest.metadata.key = "a".repeat(64);
    manifest.disks.clear();
    assert!(FilesystemManifest::from_payload(&manifest.payload()?).is_err());
    Ok(())
}

#[test]
fn explicit_empty_capture_list_is_rejected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let payload = fixture(&FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    })?;
    let mut wire: StoredFilesystemManifest = serde_json::from_slice(&payload.bytes)?;
    wire.disk_captures = Some(vec![]);
    let payload = SnapshotPayload {
        bytes: serde_json::to_vec(&wire)?.into(),
        ..payload
    };
    let error = FilesystemManifest::from_payload(&payload)
        .err()
        .context("empty capture list was accepted")?;
    assert_eq!(
        error.to_string(),
        "filesystem snapshot disk types do not match the manifest"
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_captures_share_worker_slots() -> Result<()> {
    let slots = Arc::new(Semaphore::new(2));
    let first = reserve_capture_slots(&slots, 1).await?;
    let second = reserve_capture_slots(&slots, 3).await?;
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    let mut waiting = std::pin::pin!(reserve_capture_slots(&slots, 3));
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(first);
    let resumed = waiting.await?;
    assert_eq!(resumed.len(), 1);
    assert_eq!(slots.available_permits(), 0);
    drop((second, resumed));
    assert_eq!(slots.available_permits(), 2);
    Ok(())
}

#[cfg(target_os = "linux")]
pub(in super::super) fn native_request(
    config: &FirecrackerConfig,
    id: &str,
    image: &str,
) -> Result<SandboxRequest> {
    let agent_id = crate::Uuid7::now();
    let thread_id = crate::Uuid7::now();
    let directory = config
        .state_root
        .join("resources/threads")
        .join(agent_id.to_string())
        .join(thread_id.to_string())
        .join("repo");
    fs::create_dir_all(&directory)?;
    let volume = directory.join("volume.ext4");
    File::create(&volume)?.set_len(1024 * 1024 * 1024)?;
    run_checked("mkfs.ext4", &["-q", "-F", &volume.to_string_lossy()])?;
    for field in ["uid", "gid"] {
        run_checked(
            "debugfs",
            &[
                "-w",
                "-R",
                &format!("set_inode_field / {field} 10001"),
                &volume.to_string_lossy(),
            ],
        )?;
    }
    Ok(SandboxRequest {
        policy: SandboxNetworkPolicy::Disabled.into(),
        sandbox_id: id.into(),
        scope: crate::ResourceScope::Thread {
            agent_id,
            thread_id,
        },
        spec: SandboxSpec {
            image: image.into(),
            resources: Some(
                SandboxResourceShape::new(1, 1024).context("invalid test resource shape")?,
            ),
            default_workdir: "/workspace".into(),
            mounts: vec![crate::SandboxMount {
                host_path: directory,
                guest_path: "/repo".into(),
                access: crate::SandboxMountAccess::ReadWrite,
                internal: true,
            }],
            durable_file_systems: vec![crate::DurableFileSystem {
                name: "workspace".into(),
                mount_path: "/workspace".into(),
                mode: FileSystemMountMode::ReadWrite,
                size_bytes: None,
            }],
            tcp_ports: vec![],
        },
        lifecycle: crate::SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(600)),
        },
        provider_state: None,
    })
}

#[cfg(target_os = "linux")]
pub(in super::super) async fn shell(
    handle: &Arc<dyn ManagedSandboxHandle>,
    script: &str,
) -> Result<String> {
    let output = handle
        .exec(&SandboxCommand {
            argv: vec!["/bin/sh".into(), "-ec".into(), script.into()],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".into()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await?;
    ensure!(
        output.ok,
        "guest command failed: {}{}",
        output.stdout,
        output.stderr
    );
    Ok(output.stdout)
}

#[cfg(target_os = "linux")]
pub(super) fn native_config(state_root: PathBuf, image: &str) -> FirecrackerConfig {
    let mut config = FirecrackerConfig {
        state_root,
        allowed_local_images: vec![PathBuf::from(image)],
        image_size_gib: 1,
        workspace_size_gib: 1,
        max_machines: NonZeroUsize::new(1),
        ..Default::default()
    };
    if let Some(initramfs) = std::env::var_os("EXO_FIRECRACKER_INITRAMFS") {
        config.initramfs = PathBuf::from(initramfs);
    }
    if let Some(binary) = std::env::var_os("EXO_FIRECRACKER_BINARY") {
        config.firecracker_bin = binary.into();
    }
    if let Some(binary) = std::env::var_os("EXO_FIRECRACKER_JAILER") {
        config.jailer_bin = binary.into();
    }
    config
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires root, KVM, FIRECRACKER_IMAGE, and TMPDIR on XFS"]
async fn filesystem_snapshot_restore_grows_workspace() -> Result<()> {
    use std::num::NonZeroU64;

    const MIB: u64 = 1024 * 1024;
    let temp = tempfile::Builder::new().prefix("exo-fs-").tempdir()?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = FirecrackerConfig {
        allow_guest_root: false,
        ..native_config(temp.path().join("a"), &image)
    };
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let mut request = native_request(&config, "retained", &image)?;
    request.spec.default_workdir = "/tmp/home/workspace".into();
    request.spec.durable_file_systems[0].mount_path = "/tmp".into();
    request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(4096);
    assert!(backend.acquire(request.clone()).await.is_err());

    request.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(128 * MIB);
    let original = backend.acquire(request.clone()).await?;
    let workspace_name = &request.spec.durable_file_systems[0].name;
    assert!(
        backend
            .delete_detached_workspace(&request.sandbox_id, workspace_name)
            .await
            .is_err()
    );
    shell(
        &original,
        "printf repo > /repo/repo-marker; \
         printf workspace > /tmp/home/workspace/workspace-marker; \
         printf cache > /tmp/home/cache; printf scratch > /tmp/scratch; \
         dd if=/dev/zero of=/tmp/home/workspace/initial bs=1M count=32",
    )
    .await?;
    let free_kib = "df -Pk /tmp | awk 'NR == 2 {print $4}'";
    let before: u64 = shell(&original, free_kib).await?.trim().parse()?;
    assert!(
        before < 80 * 1024,
        "the new write must exceed old free space"
    );
    request.provider_state = original.provider_state();
    let mut target = request.clone();
    target.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(256 * MIB);
    let rejected = backend
        .acquire(target.clone())
        .await
        .err()
        .context("ordinary acquire must reject workspace growth")?;
    assert!(format!("{rejected:#}").contains("requires a filesystem checkpoint restore"));
    assert_eq!(shell(&original, "cat /tmp/home/cache").await?, "cache");

    let snapshot = backend
        .suspend(request.clone(), crate::SnapshotKind::Filesystem)
        .await?;
    drop(original);

    let workspace = workspace_disk(
        &config,
        &workspace_id(
            &request.sandbox_id,
            &request.spec.durable_file_systems[0].name,
        ),
    );
    assert!(workspace.is_file());
    let capture = backend.filesystem_snapshot(snapshot.clone()).await?;
    let file = captured_file(&capture.disks[1])?;
    let missing = file.with_extension("missing");
    fs::rename(file, &missing)?;
    let rejected = backend
        .reclaim_suspended_workspace(&request.sandbox_id, snapshot.clone())
        .await;
    fs::rename(missing, file)?;
    assert!(rejected.is_err());
    assert!(workspace.is_file());
    drop(capture);
    assert!(
        backend
            .reclaim_suspended_workspace(&request.sandbox_id, snapshot.clone())
            .await?
    );
    assert!(!workspace.exists());

    let grown = backend
        .acquire_from_snapshot(target.clone(), snapshot.clone())
        .await?;
    let after: u64 = shell(&grown, free_kib).await?.trim().parse()?;
    assert!(
        after > before + 100 * 1024,
        "workspace free space did not grow"
    );
    eprintln!("workspace free KiB before restore: {before}, after restore: {after}");
    assert_eq!(
        shell(
            &grown,
            "cat /repo/repo-marker /tmp/home/workspace/workspace-marker /tmp/home/cache /tmp/scratch"
        )
        .await?,
        "repoworkspacecachescratch"
    );
    shell(
        &grown,
        "test \"$(wc -c </tmp/home/workspace/initial)\" -eq 33554432; \
         dd if=/dev/zero of=/tmp/home/workspace/additional bs=1M count=80; \
         printf after-grow >>/tmp/home/workspace/additional",
    )
    .await?;

    let saved = backend.filesystem_snapshot(snapshot.clone()).await?;
    assert_eq!(
        fs::metadata(captured_file(&saved.disks[1])?)?.len(),
        128 * MIB
    );
    drop(saved);
    target.provider_state = grown.provider_state();
    let grown_snapshot = backend
        .suspend(target.clone(), crate::SnapshotKind::Filesystem)
        .await?;
    drop(grown);
    assert!(
        !backend
            .reclaim_suspended_workspace(&request.sandbox_id, snapshot.clone())
            .await?
    );
    assert!(workspace.is_file());
    // A smaller grant is a minimum and must leave the grown filesystem intact.
    target.spec.durable_file_systems[0].size_bytes = NonZeroU64::new(128 * MIB);
    let restored = backend
        .acquire_from_snapshot(target.clone(), grown_snapshot.clone())
        .await?;
    assert_eq!(
        shell(&restored, "tail -c 10 /tmp/home/workspace/additional").await?,
        "after-grow"
    );
    let final_free: u64 = shell(&restored, free_kib).await?.trim().parse()?;
    assert!(
        final_free > before,
        "the second restore must retain the grown filesystem"
    );
    backend.terminate(target).await?;
    drop(restored);
    assert!(workspace.is_file());
    for _ in 0..2 {
        backend
            .delete_detached_workspace(&request.sandbox_id, workspace_name)
            .await?;
        assert!(!workspace.exists());
    }
    backend.delete_snapshot(grown_snapshot).await?;
    backend.delete_snapshot(snapshot).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires root, KVM, FIRECRACKER_IMAGE, and TMPDIR on XFS"]
async fn filesystem_snapshot_suspend_restart_and_import_round_trip() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("exo-fs-").tempdir()?.keep();
    eprintln!("native test state: {}", temp.display());
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = native_config(temp.join("a"), &image);
    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let mut request = native_request(&config, "retained", &image)?;
    let handle = backend.acquire(request.clone()).await?;
    request.provider_state = handle.provider_state();
    shell(&handle, "printf '#!/bin/sh\nprintf root-installed:\ncat /repo/edit /workspace/state\n' > /tmp/retained-tool; chmod +x /tmp/retained-tool; printf captured > /repo/edit; printf workspace > /workspace/state").await?;
    assert!(handle.snapshot(crate::SnapshotKind::Full).await.is_err());
    let snapshot = handle.snapshot(crate::SnapshotKind::Filesystem).await?;
    shell(&handle, "printf mutated > /repo/edit")
        .await
        .context("mutating after capture")?;
    assert!(
        backend
            .acquire_from_snapshot(request.clone(), snapshot.clone())
            .await
            .is_err()
    );
    assert_eq!(
        shell(&handle, "/tmp/retained-tool")
            .await
            .context("reading after rejected restore")?,
        "root-installed:mutatedworkspace"
    );
    let suspended = backend
        .suspend(request.clone(), crate::SnapshotKind::Filesystem)
        .await?;
    assert_eq!(handle.is_running().await?, Some(false));
    drop(handle);
    drop(backend);

    let backend = FirecrackerSandboxBackend::new(config.clone()).await?;
    let restored = backend
        .acquire_from_snapshot(request.clone(), suspended.clone())
        .await?;
    assert_eq!(
        shell(&restored, "/tmp/retained-tool").await?,
        "root-installed:mutatedworkspace"
    );
    request.spec.image = restored
        .effective_image()
        .context("restored image is missing")?;
    request.provider_state = restored.provider_state();
    backend.delete_snapshot(suspended.clone()).await?;
    let reacquired = backend.acquire(request.clone()).await?;
    assert_eq!(
        shell(&reacquired, "/tmp/retained-tool").await?,
        "root-installed:mutatedworkspace"
    );
    drop(reacquired);
    backend.terminate(request.clone()).await?;
    drop(restored);
    let restored = backend
        .acquire_from_snapshot(request.clone(), snapshot.clone())
        .await?;
    assert_eq!(
        shell(&restored, "/tmp/retained-tool").await?,
        "root-installed:capturedworkspace"
    );
    backend.terminate(request.clone()).await?;
    drop(restored);

    let files = backend.filesystem_snapshot(snapshot.clone()).await?;
    let config_b = FirecrackerConfig {
        state_root: temp.join("b"),
        ..config.clone()
    };
    let worker_b = FirecrackerSandboxBackend::new(config_b.clone()).await?;
    let mismatched = config_b.state_root.join("mismatched-base.ext4");
    let wrong_digest = "0".repeat(64);
    let error = prepare_imported_base(&config_b, &files.base_image, &wrong_digest, &mismatched)
        .unwrap_err();
    assert!(error.to_string().contains("base image does not match"));
    assert!(!base_image_cache_path(&config_b, &wrong_digest).exists());
    fs::remove_file(mismatched)?;
    let imported = worker_b
        .import_filesystem_snapshot_disks(
            snapshot.clone(),
            files.base_image.clone(),
            materialized_imports(&files)?,
        )
        .await?;
    let target = native_request(&config_b, "imported", &image)?;
    let mut wrong_layout = target.clone();
    wrong_layout.spec.mounts[0].guest_path = "/wrong".into();
    assert!(
        worker_b
            .acquire_from_snapshot(wrong_layout, imported.clone())
            .await
            .is_err()
    );
    let restored = worker_b
        .acquire_from_snapshot(target.clone(), imported.clone())
        .await?;
    assert_eq!(
        shell(&restored, "/tmp/retained-tool").await?,
        "root-installed:capturedworkspace"
    );
    worker_b.terminate(target).await?;
    drop(restored);
    worker_b.delete_snapshot(imported).await?;
    drop(worker_b);
    drop(files);
    backend.delete_snapshot(snapshot).await?;
    backend.delete_snapshot(suspended).await?;
    let mut seed = native_request(&config, "seed", &image)?;
    seed.spec.mounts.clear();
    seed.spec.durable_file_systems.clear();
    let source = backend.acquire(seed.clone()).await?;
    shell(&source, "printf prebuilt > /tmp/prebuild-marker").await?;
    let seed_capture = source
        .snapshot_template(crate::SnapshotKind::Filesystem)
        .await?;
    backend.terminate(seed.clone()).await?;
    drop(source);
    let ca = rcgen::generate_simple_self_signed(vec!["proxy.test".into()])?;
    let placeholder = "exo_egress_0123456789abcdef0123456789abcdef";
    let proxied = backend.with_external_proxy(crate::egress::ExternalProxyConfig {
        url: url::Url::parse("http://127.0.0.1:9401")?,
        username: "filesystem-test".into(),
        password: "filesystem-proxy-authorization".into(),
        ca_pem: ca.cert.pem(),
        environment: HashMap::from([("TEST_TOKEN".into(), placeholder.into())]),
        credential_authorizations: HashMap::new(),
    })?;
    for id in ["seed-first", "seed-second"] {
        let mut target = native_request(&config, id, &image)?;
        target.policy = crate::EgressPolicy {
            networking: SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["github.com".into()],
            },
            allowed_tcp_ports: Some(vec![443]),
            credentials: vec![crate::EgressCredentialBinding {
                name: "test-token".into(),
                environment_variable: "TEST_TOKEN".into(),
                networking: crate::CredentialNetworkPolicy::Limited {
                    allowed_hosts: vec!["github.com".into()],
                },
                injection_location: crate::CredentialInjectionLocation { header: true },
            }],
        };
        let restored = tokio::time::timeout(
            Duration::from_secs(30),
            proxied.acquire_from_snapshot(target.clone(), seed_capture.clone()),
        )
        .await
        .context("protected filesystem template restore timed out")??;
        assert_eq!(
            restored.command_environment().await?["TEST_TOKEN"],
            placeholder
        );
        assert_eq!(
            shell(&restored, "cat /tmp/prebuild-marker").await?,
            "prebuilt"
        );
        shell(
            &restored,
            "printf private > /repo/edit; printf workspace > /workspace/state",
        )
        .await?;
        let retained = proxied
            .suspend(target.clone(), crate::SnapshotKind::Filesystem)
            .await?;
        drop(restored);
        let resumed = tokio::time::timeout(
            Duration::from_secs(30),
            proxied.acquire_from_snapshot(target.clone(), retained.clone()),
        )
        .await
        .context("protected filesystem resume timed out")??;
        assert_eq!(
            resumed.command_environment().await?["TEST_TOKEN"],
            placeholder
        );
        assert_eq!(shell(&resumed, "cat /repo/edit").await?, "private");
        proxied.terminate(target).await?;
        drop(resumed);
        backend.delete_snapshot(retained).await?;
    }
    backend.delete_snapshot(seed_capture).await?;
    drop(backend);
    fs::remove_dir_all(temp)?;
    Ok(())
}

#[test]
fn capture_rejects_runtimes_with_the_vsock_resume_bug() {
    assert!(validate_capture_runtime("v1.16.1").is_err());
    assert!(validate_capture_runtime("v1.16.2").is_ok());
    assert!(validate_capture_runtime("v1.17.0").is_ok());
}

#[test]
fn collection_preserves_cataloged_captures_and_checks_manifest_paths() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let kept = fixture(&config)?;
    let mut orphan = FilesystemManifest::from_payload(&kept)?;
    orphan.metadata.sandbox_id = "another-sandbox".into();
    let target = orphan.directory(&config);
    let orphan = orphan.payload()?;
    fs::create_dir_all(&target)?;
    fs::write(target.join("manifest.json"), &orphan.bytes)?;
    let mismatched = target.parent().unwrap().join("mismatched");
    fs::create_dir(&mismatched)?;
    fs::write(mismatched.join("manifest.json"), &orphan.bytes)?;
    assert_eq!(collect_captures(&config, vec![kept.clone()])?, 1);
    assert!(!target.exists());
    assert!(mismatched.exists());
    assert!(open_capture(&config, kept).is_ok());
    Ok(())
}

#[test]
fn filesystem_and_memory_captures_share_a_budget_without_charging_external_base_links() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let payload = fixture(&config)?;
    let mut manifest = FilesystemManifest::from_payload(&payload)?;
    let first = manifest.directory(&config);
    let cache = temp.path().join("images/rootfs.ext4");
    fs::create_dir_all(cache.parent().unwrap())?;
    fs::write(&cache, [7; 4096])?;
    File::open(&cache)?.sync_all()?;
    fs::remove_file(first.join("base.ext4"))?;
    fs::hard_link(&cache, first.join("base.ext4"))?;
    manifest.metadata.key = "d".repeat(64);
    let second = manifest.directory(&config);
    fs::create_dir_all(&second)?;
    fs::hard_link(&cache, second.join("base.ext4"))?;
    let snapshots = temp.path().join("snapshots");
    fs::create_dir(&snapshots)?;
    fs::write(snapshots.join("memory"), [9; 4096])?;
    File::open(snapshots.join("memory"))?.sync_all()?;
    let base_bytes = fs::metadata(&cache)?.blocks() * 512;
    let pool_bytes = snapshot_directory_bytes(
        &config.state_root.join("filesystem-snapshots"),
        &mut HashSet::new(),
    )?;
    let memory_bytes = snapshot_directory_bytes(&snapshots, &mut HashSet::new())?;
    assert!(base_bytes > 0 && memory_bytes > 0);
    assert_eq!(
        retained_snapshot_bytes(&config)?,
        pool_bytes + memory_bytes - base_bytes
    );
    fs::remove_file(cache)?;
    assert_eq!(retained_snapshot_bytes(&config)?, pool_bytes + memory_bytes);
    Ok(())
}

#[test]
fn partial_capture_format_and_completeness_round_trip() -> Result<()> {
    let root = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: root.path().into(),
        ..Default::default()
    };
    let mut payload = fixture(&config)?;
    let mut manifest = FilesystemManifest::from_payload(&payload)?;
    assert!(
        open_capture(&config, payload.clone())?.disks[0]
            .capture
            .is_complete()
    );
    payload.format = SnapshotFormat::FirecrackerLazyFilesystemRef;
    assert!(FilesystemManifest::from_payload(&payload).is_err());
    manifest.disks[0].capture = FirecrackerDiskCapture::CallerManagedFile;
    fs::write(
        manifest.directory(&config).join("manifest.json"),
        manifest.payload()?.bytes,
    )?;
    let mut partial = manifest.payload()?;
    assert_eq!(partial.format, SnapshotFormat::FirecrackerLazyFilesystemRef);
    assert!(
        !open_capture(&config, partial.clone())?.disks[0]
            .capture
            .is_complete()
    );
    partial.format = SnapshotFormat::FirecrackerFilesystemRef;
    assert!(FilesystemManifest::from_payload(&partial).is_err());
    Ok(())
}
