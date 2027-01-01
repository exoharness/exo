use super::*;
use crate::egress::{EgressTransport, LocalEgressTransport};
use tokio::net::UnixListener;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use super::filesystem::tests::{native_request, shell};

pub(super) fn read_api_request(stream: &mut StdUnixStream) -> Result<(String, Vec<u8>)> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = StdBufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;
    loop {
        let mut header = String::new();
        ensure!(
            reader.read_line(&mut header)? > 0,
            "missing API request headers"
        );
        if header == "\r\n" {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length: ") {
            length = value.trim().parse::<usize>()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok((request, body))
}

pub(super) fn test_growth_capacity(vcpu_count: u8, memory_mib: u32) -> FirecrackerGrowthCapacity {
    FirecrackerGrowthCapacity {
        resources: SandboxResourceShape::new(vcpu_count, memory_mib).unwrap(),
        memory_slot_size_mib: 128,
    }
}

fn test_host_runtime() -> FirecrackerHostFingerprint {
    FirecrackerHostFingerprint {
        growth_capacity: None,
        architecture: "x86_64".to_string(),
        protocol_version: PROTOCOL_VERSION,
        firecracker_version: "v1.16.1".to_string(),
        firecracker_sha256: "firecracker".to_string(),
        jailer_sha256: "jailer".to_string(),
        kernel_sha256: "kernel".to_string(),
        initramfs_sha256: "initramfs".to_string(),
        network_device_policy: FirecrackerNetworkDevicePolicy::default(),
        template_resource_slots: 0,
        allow_guest_root: false,
    }
}

pub(super) fn test_runtime() -> FirecrackerRuntimeFingerprint {
    test_host_runtime().for_resources(SandboxResourceShape::default())
}

pub(super) fn test_request(id: &str, memory_mib: u32) -> SandboxRequest {
    SandboxRequest {
        policy: SandboxNetworkPolicy::Disabled.into(),
        sandbox_id: id.into(),
        scope: crate::ResourceScope::Global,
        provider_state: None,
        lifecycle: Default::default(),
        spec: SandboxSpec {
            image: "/unused.ext4".into(),
            resources: SandboxResourceShape::new(1, memory_mib),
            mounts: vec![],
            durable_file_systems: vec![],
            tcp_ports: vec![],
            default_workdir: "/".into(),
        },
    }
}

#[test]
fn ordinary_launch_relinks_durable_disks_after_an_uncommitted_restore() -> Result<()> {
    let root = tempfile::tempdir()?;
    let durable = root.path().join("durable.ext4");
    let jailed = root.path().join("workspace.ext4");
    fs::write(&durable, b"previous")?;
    fs::write(&jailed, b"restored")?;
    link_durable_disk(&durable, &jailed, DiskPreparation::Staged)?;
    assert_eq!(fs::read(&jailed)?, b"restored");
    assert_eq!(fs::read(&durable)?, b"previous");
    link_durable_disk(&durable, &jailed, DiskPreparation::Fresh)?;
    assert_eq!(fs::read(&jailed)?, b"previous");
    assert_eq!(fs::metadata(&durable)?.ino(), fs::metadata(&jailed)?.ino());
    fs::remove_file(&jailed)?;
    assert!(link_durable_disk(&durable, &jailed, DiskPreparation::Staged).is_err());
    Ok(())
}

#[test]
fn runtime_fingerprint_uses_requested_resources() {
    let resources = SandboxResourceShape::new(8, 16_384).unwrap();
    let runtime = test_host_runtime().for_resources(resources);
    assert_eq!(runtime.vcpu_count, 8);
    assert_eq!(runtime.memory_mib, 16_384);
}

#[test]
fn ordinary_odd_memory_is_not_rounded_for_capture() {
    let runtime = test_host_runtime().for_resources(SandboxResourceShape::new(1, 513).unwrap());
    assert_eq!(runtime.physical_memory_mib(513), 513);
}

#[test]
fn guest_root_policy_changes_runtime_and_snapshot_identity() {
    assert!(FirecrackerConfig::default().allow_guest_root);
    let restricted = test_runtime();
    let mut host = test_host_runtime();
    host.allow_guest_root = true;
    let privileged = host.for_resources(SandboxResourceShape::default());
    assert_ne!(restricted, privileged);
    let hash = |runtime: &FirecrackerRuntimeFingerprint| {
        let mut hasher = Sha256::new();
        hash_runtime_fingerprint(&mut hasher, runtime);
        hasher.finalize()
    };
    assert_ne!(hash(&restricted), hash(&privileged));
}

#[test]
fn firecracker_validates_provider_specific_resource_limits() {
    validate_resource_shape(SandboxResourceShape::new(1, 128).unwrap()).unwrap();
    let mut fractional = SandboxResourceShape::new_with_cpu_millis(500, 128).unwrap();
    validate_resource_shape(fractional).unwrap();
    fractional.vcpu_count = SandboxResourceShape::new(2, 128).unwrap().vcpu_count;
    assert!(validate_resource_shape(fractional).is_err());
    assert!(validate_resource_shape(SandboxResourceShape::new(33, 4096).unwrap()).is_err());
    assert!(validate_resource_shape(SandboxResourceShape::new(1, 127).unwrap()).is_err());
}

#[test]
fn network_device_policy_can_keep_disabled_sandboxes_host_reachable() {
    let mut config = FirecrackerConfig::default();
    assert!(network_device_enabled(
        &config,
        &SandboxNetworkPolicy::Unrestricted
    ));
    assert!(!network_device_enabled(
        &config,
        &SandboxNetworkPolicy::Disabled
    ));

    config.network_device_policy = FirecrackerNetworkDevicePolicy::AllSandboxes;
    assert!(network_device_enabled(
        &config,
        &SandboxNetworkPolicy::Unrestricted
    ));
    assert!(network_device_enabled(
        &config,
        &SandboxNetworkPolicy::Disabled
    ));
}

#[test]
fn disabled_sandbox_network_rejects_unconfigured_egress() {
    let config = FirecrackerConfig {
        allowed_egress_cidrs: vec!["192.0.2.0/24".parse().unwrap()],
        ..Default::default()
    };
    let network = network_config(1);
    let rules = network_firewall_rules(
        &config,
        &network,
        &SandboxNetworkPolicy::Disabled.into(),
        None,
    )
    .unwrap();

    assert!(rules.contains("ip daddr 192.0.2.0/24 counter accept"));
    assert!(rules.contains(&format!(
        "forward iifname {} counter reject",
        network.host_veth
    )));
    assert!(!rules.contains(&format!(
        "forward iifname {} counter accept\n",
        network.host_veth
    )));
}

#[test]
fn enabled_sandbox_network_accepts_public_egress() {
    let config = FirecrackerConfig::default();
    let network = network_config(1);
    let rules = network_firewall_rules(
        &config,
        &network,
        &SandboxNetworkPolicy::Unrestricted.into(),
        None,
    )
    .unwrap();

    assert!(rules.contains(&format!(
        "forward iifname {} counter accept\n",
        network.host_veth
    )));
}

#[test]
fn proxy_transport_enforces_egress_independently_of_network_policy() {
    let config = FirecrackerConfig {
        allowed_egress_cidrs: vec!["0.0.0.0/0".parse().unwrap()],
        ..Default::default()
    };
    let network = network_config(1);
    let proxy = crate::SandboxEgressProxy {
        http: "192.0.2.10:18080".parse().unwrap(),
        https: "192.0.2.10:18443".parse().unwrap(),
        dns: "192.0.2.10:1053".parse().unwrap(),
    };
    let limited = SandboxNetworkPolicy::Limited {
        allowed_hosts: vec!["api.notion.com".into()],
    };
    let request = |networking, egress_proxy| FirecrackerRequest {
        sandbox: SandboxRequest {
            policy: crate::EgressPolicy::from(networking),
            sandbox_id: "policy-validation".into(),
            scope: crate::ResourceScope::Global,
            provider_state: None,
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: String::new(),
                resources: Default::default(),
                mounts: vec![],
                durable_file_systems: vec![],
                default_workdir: "/home/exo/workspace".into(),
            },
            lifecycle: Default::default(),
        },
        egress_proxy,
    };
    let error = prepare_request(request(limited.clone(), None)).unwrap_err();
    assert!(matches!(
        error.failure(),
        Some(crate::SandboxFailure::InvalidRequest { .. })
    ));
    assert!(prepare_request(request(SandboxNetworkPolicy::Disabled, Some(proxy))).is_ok());
    for policy in [limited, SandboxNetworkPolicy::Unrestricted] {
        let rules = network_firewall_rules(&config, &network, &policy.into(), Some(proxy)).unwrap();
        assert!(rules.contains("tcp dport 443 counter dnat ip to 192.0.2.10:18443"));
        assert!(rules.contains(&format!(
            "forward iifname {} counter reject",
            network.host_veth
        )));
        assert!(!rules.contains("ip daddr 0.0.0.0/0 counter accept"));
    }
}

#[test]
fn sparse_copy_modes_never_allow_automatic_reflink_fallback() {
    assert_eq!(
        SparseCopyMode::Full.cp_args(),
        ["--sparse=always", "--reflink=never"]
    );
    assert_eq!(
        SparseCopyMode::ReflinkRequired.cp_args(),
        ["--sparse=auto", "--reflink=always"]
    );
}

#[test]
fn resource_names_and_addresses_are_distinct() {
    let first = network_config(1);
    let second = network_config(2);
    assert_ne!(first.namespace, second.namespace);
    assert_ne!(first.host_veth, second.host_veth);
    assert_ne!(first.nft_table, second.nft_table);
    assert_ne!(first.guest_ip, second.guest_ip);
    assert_ne!(first.guest_cidr, second.guest_cidr);
}

#[test]
fn validates_machine_ids() {
    assert!(valid_machine_id("fc-0123456789abcdef-01234567"));
    assert!(!valid_machine_id("../firecracker"));
    let one_shot = one_shot_machine_id("sandbox", "0123456789abcdef", u64::MAX);
    assert!(valid_machine_id(&one_shot));
    assert_eq!(one_shot.len(), MAX_MACHINE_ID.len());
}

#[tokio::test]
async fn lifecycle_locks_serialize_a_machine_family_but_not_other_machines() {
    let locks = MachineLifecycleLocks::default();
    let first = "fc-0123456789abcdef-aaaaaaaa";
    let same_sandbox_new_spec = "fc-0123456789abcdef-bbbbbbbb";
    let other = "fc-fedcba9876543210-aaaaaaaa";

    let first_guard = locks.lock_machine(first).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(20),
            locks.lock_machine(same_sandbox_new_spec)
        )
        .await
        .is_err()
    );
    let other_guard = tokio::time::timeout(Duration::from_millis(20), locks.lock_machine(other))
        .await
        .expect("an unrelated machine lifecycle must not be serialized");
    drop(other_guard);
    drop(first_guard);

    tokio::time::timeout(
        Duration::from_millis(20),
        locks.lock_machine(same_sandbox_new_spec),
    )
    .await
    .expect("the machine-family lock must be released with its guard");

    let key = "sandbox";
    let machine_id = machine_id(key, "0123456789abcdef");
    let sandbox_guard = locks.lock_sandbox(key).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(20), locks.lock_machine(&machine_id))
            .await
            .is_err()
    );
    drop(sandbox_guard);

    let other_key = "other";
    let (first_pair_guard, second_pair_guard) = locks.lock_sandbox_pair(key, other_key).await;
    assert!(second_pair_guard.is_some());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), locks.lock_sandbox(key))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(20), locks.lock_sandbox(other_key))
            .await
            .is_err()
    );
    drop(first_pair_guard);
    drop(second_pair_guard);
}

// Caught live: growing machine ids from 16 to 32 hash characters pushed
// the jailed API socket past sun_path's 108 bytes and made the backend
// reject the README's default state root outright.
#[test]
fn default_state_root_fits_all_jailed_socket_paths() {
    #[cfg_attr(target_os = "linux", allow(unused_mut))]
    let mut config = FirecrackerConfig::default();
    #[cfg(target_os = "macos")]
    {
        config.state_root = short_state_root(&config.state_root).unwrap();
    }
    validate_jailed_socket_paths(&config)
        .expect("default state root must fit the jailed socket path budget");
}

#[test]
fn validates_ext4_magic() {
    let directory = tempfile::tempdir().unwrap();
    let image_path = directory.path().join("rootfs.ext4");
    let mut image = File::create(&image_path).unwrap();
    image.set_len(2048).unwrap();
    image.seek(SeekFrom::Start(1024 + 0x38)).unwrap();
    image.write_all(&[0x53, 0xef]).unwrap();
    image.flush().unwrap();
    assert!(validate_ext4_image(&image_path).is_ok());

    image.seek(SeekFrom::Start(1024 + 0x38)).unwrap();
    image.write_all(&[0, 0]).unwrap();
    image.flush().unwrap();
    assert!(validate_ext4_image(&image_path).is_err());
}

#[test]
fn resource_slot_claims_are_atomic_and_owner_checked() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("slots")).unwrap();
    let (first, _) = allocate_resource_slot(directory.path(), "fc-first").unwrap();
    let (second, _) = allocate_resource_slot(directory.path(), "fc-second").unwrap();
    assert_ne!(first, second);
    assert!(release_resource_slot(directory.path(), first, "fc-second").is_err());
    release_resource_slot(directory.path(), first, "fc-first").unwrap();
    assert!(!resource_slot_path(directory.path(), first).exists());
}

#[test]
fn invalid_snapshot_payloads_preserve_failure_categories() {
    let error = |format| {
        FirecrackerSnapshotManifest::from_payload(SnapshotPayload {
            format,
            bytes: Bytes::from_static(b"invalid snapshot"),
        })
        .unwrap_err()
    };
    assert!(matches!(
        error(SnapshotFormat::FirecrackerHostRef).failure(),
        Some(crate::SandboxFailure::SnapshotUnavailable { .. })
    ));
    assert!(matches!(
        error(SnapshotFormat::from_static("unknown-format")).failure(),
        Some(crate::SandboxFailure::InvalidRequest { .. })
    ));
}

#[test]
fn machine_capacity_allows_reuse_but_rejects_an_additional_vm() {
    let max_machines = NonZeroUsize::new(2).unwrap();
    ensure_machine_capacity(max_machines, 1, false).unwrap();
    ensure_machine_capacity(max_machines, 2, true).unwrap();
    let error = ensure_machine_capacity(max_machines, 2, false).unwrap_err();
    assert!(matches!(
        error.failure(),
        Some(crate::SandboxFailure::VmCapacityExhausted {
            limit: 2,
            occupied: 2
        })
    ));
}

#[test]
fn machine_capacity_counts_launch_reservations() {
    let max_machines = NonZeroUsize::new(1).unwrap();
    let mut starting = HashSet::new();

    admit_machine_capacity(max_machines, &[], &mut starting, "fc-first").unwrap();
    assert!(admit_machine_capacity(max_machines, &[], &mut starting, "fc-second").is_err());
    assert!(starting.remove("fc-first"));
    admit_machine_capacity(max_machines, &[], &mut starting, "fc-second").unwrap();
}

#[test]
fn machine_capacity_does_not_double_count_a_live_relaunch() {
    let max_machines = NonZeroUsize::new(1).unwrap();
    let live = vec!["fc-first".to_string()];
    let mut starting = HashSet::new();

    admit_machine_capacity(max_machines, &live, &mut starting, "fc-first").unwrap();
    assert_eq!(starting, HashSet::from(["fc-first".to_string()]));
}

#[test]
fn state_root_lock_is_exclusive() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("backend.lock");
    let first = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .unwrap();
    let second = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    flock(&first, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert!(flock(&second, FlockOperation::NonBlockingLockExclusive).is_err());
}

#[test]
fn capacity_scan_fails_closed_on_invalid_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let manifests = directory.path().join("manifests");
    fs::create_dir(&manifests).unwrap();
    fs::write(manifests.join("fc-invalid.json"), b"not json").unwrap();
    assert!(machine_capacity_state(directory.path(), |_| false).is_err());
}

#[test]
fn capacity_scan_counts_processes_instead_of_manifests() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let live = MachineRecord {
        machine_id: "fc-live".to_string(),
        spec_hash: "live".to_string(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/base.ext4".to_string(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(60),
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    let dead = MachineRecord {
        machine_id: "fc-dead".to_string(),
        spec_hash: "dead".to_string(),
        slot: 2,
        ..live.clone()
    };
    write_manifest(directory.path(), &live).unwrap();
    write_manifest(directory.path(), &dead).unwrap();

    let capacity =
        machine_capacity_state(directory.path(), |machine_id| machine_id == live.machine_id)
            .unwrap();
    assert_eq!(capacity.live_machine_ids, vec![live.machine_id]);
    assert_eq!(capacity.dead_machine_ids, vec![dead.machine_id]);
}

#[test]
fn snapshot_resource_slots_form_a_reusable_dense_pool() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("slots")).unwrap();
    let (first, _) = allocate_resource_slot_from(directory.path(), "fc-first", 0).unwrap();
    let (second, _) = allocate_resource_slot_from(directory.path(), "fc-second", 0).unwrap();
    assert_eq!(first, 0);
    assert_eq!(second, 1);
    release_resource_slot(directory.path(), first, "fc-first").unwrap();
    let (reused, _) = allocate_resource_slot_from(directory.path(), "fc-third", 0).unwrap();
    assert_eq!(reused, 0);
}

#[test]
fn manifest_publish_does_not_replace_an_existing_machine() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let first = MachineRecord {
        machine_id: "fc-machine".to_string(),
        spec_hash: "first".to_string(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/base.ext4".to_string(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(60),
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    let second = MachineRecord {
        spec_hash: "second".to_string(),
        ..first.clone()
    };
    write_manifest(directory.path(), &first).unwrap();
    assert!(write_manifest(directory.path(), &second).is_err());
    let stored = serde_json::from_slice::<MachineRecord>(
        &fs::read(manifest_path(directory.path(), &first.machine_id)).unwrap(),
    )
    .unwrap();
    assert_eq!(stored.spec_hash, "first");
}

#[test]
fn persisted_lease_expires_machine_after_idle_ttl() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("leases")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let record = MachineRecord {
        machine_id: "fc-machine".to_string(),
        spec_hash: "spec".to_string(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/base.ext4".to_string(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(60),
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    write_manifest(directory.path(), &record).unwrap();
    touch_machine_lease(directory.path(), &record.machine_id).unwrap();
    let last_used = fs::metadata(lease_path(directory.path(), &record.machine_id))
        .unwrap()
        .modified()
        .unwrap();

    assert!(
        expired_machine_ids(directory.path(), last_used + Duration::from_secs(59))
            .unwrap()
            .is_empty()
    );
    assert!(
        expired_machine_record(
            directory.path(),
            &record.machine_id,
            last_used + Duration::from_secs(59)
        )
        .unwrap()
        .is_none()
    );
    assert!(
        expired_machine_record(
            directory.path(),
            &record.machine_id,
            last_used + Duration::from_secs(60)
        )
        .unwrap()
        .is_some()
    );
    assert_eq!(
        expired_machine_ids(directory.path(), last_used + Duration::from_secs(60)).unwrap(),
        vec![record.machine_id]
    );
}

fn create_snapshot_template(
    state_root: &Path,
    key: &str,
    lifecycle: SnapshotTemplateLifecycle,
) -> PathBuf {
    let directory = state_root.join("snapshots").join(key);
    fs::create_dir(&directory).unwrap();
    File::create(directory.join("complete")).unwrap();
    File::create(directory.join(SNAPSHOT_LEASE_FILE)).unwrap();
    if lifecycle == SnapshotTemplateLifecycle::Machine {
        File::create(directory.join(SNAPSHOT_FORK_TEMPLATE_FILE)).unwrap();
    }
    directory
}

#[test]
fn snapshot_gc_reaps_only_unreferenced_fork_templates() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..FirecrackerConfig::default()
    };
    let orphaned_fork_key = "a".repeat(64);
    let explicit_key = "b".repeat(64);
    let referenced_key = "c".repeat(64);
    let orphaned_fork = create_snapshot_template(
        directory.path(),
        &orphaned_fork_key,
        SnapshotTemplateLifecycle::Machine,
    );
    let explicit = create_snapshot_template(
        directory.path(),
        &explicit_key,
        SnapshotTemplateLifecycle::Snapshot,
    );
    let referenced = create_snapshot_template(
        directory.path(),
        &referenced_key,
        SnapshotTemplateLifecycle::Machine,
    );
    write_manifest(
        directory.path(),
        &MachineRecord {
            machine_id: "fc-0123456789abcdef-01234567".to_string(),
            spec_hash: "spec".to_string(),
            runtime: test_runtime(),
            resource_grant: None,
            external_disks: Vec::new(),
            resolved_image: "/images/base.ext4".to_string(),
            slot: 1,
            network_enabled: false,
            workspace_id: None,
            resource_paths: Vec::new(),
            idle_ttl_seconds: Some(60),
            snapshot_template: Some(SnapshotTemplateReference {
                key: referenced_key.clone(),
                lifecycle: SnapshotTemplateLifecycle::Machine,
            }),
            snapshot_network_slot: Some(0),
            workspace_recovery: None,
        },
    )
    .unwrap();

    assert_eq!(
        reap_orphaned_fork_snapshot_templates_blocking(&config).unwrap(),
        vec![orphaned_fork_key]
    );
    assert!(!orphaned_fork.exists());
    assert!(explicit.exists());
    assert!(referenced.exists());
    File::create(referenced.join(SNAPSHOT_DELETE_FILE)).unwrap();
    assert!(
        reap_orphaned_fork_snapshot_templates_blocking(&config)
            .unwrap()
            .is_empty()
    );
    fs::remove_file(manifest_path(
        directory.path(),
        "fc-0123456789abcdef-01234567",
    ))
    .unwrap();
    assert_eq!(
        reap_orphaned_fork_snapshot_templates_blocking(&config).unwrap(),
        vec![referenced_key]
    );
    assert!(!referenced.exists());
}

#[test]
fn snapshot_gc_does_not_delete_fork_between_capture_and_manifest_publish() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..FirecrackerConfig::default()
    };
    let key = "d".repeat(64);
    let snapshot =
        create_snapshot_template(directory.path(), &key, SnapshotTemplateLifecycle::Machine);
    let lease = open_snapshot_template_lease(&config, &key).unwrap();

    assert!(
        reap_orphaned_fork_snapshot_templates_blocking(&config)
            .unwrap()
            .is_empty()
    );
    assert!(snapshot.exists());
    write_manifest(
        directory.path(),
        &MachineRecord {
            machine_id: "fc-0123456789abcdef-01234567".to_string(),
            spec_hash: "spec".to_string(),
            runtime: test_runtime(),
            resource_grant: None,
            external_disks: Vec::new(),
            resolved_image: "/images/base.ext4".to_string(),
            slot: 1,
            network_enabled: false,
            workspace_id: None,
            resource_paths: Vec::new(),
            idle_ttl_seconds: Some(60),
            snapshot_template: Some(SnapshotTemplateReference {
                key,
                lifecycle: SnapshotTemplateLifecycle::Machine,
            }),
            snapshot_network_slot: Some(0),
            workspace_recovery: None,
        },
    )
    .unwrap();
    drop(lease);
    assert!(
        reap_orphaned_fork_snapshot_templates_blocking(&config)
            .unwrap()
            .is_empty()
    );
    assert!(snapshot.exists());
}

#[test]
fn snapshot_gc_preserves_templates_when_manifest_scan_fails() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..FirecrackerConfig::default()
    };
    let key = "e".repeat(64);
    let snapshot =
        create_snapshot_template(directory.path(), &key, SnapshotTemplateLifecycle::Machine);
    fs::write(directory.path().join("manifests/corrupt.json"), b"{").unwrap();

    assert!(reap_orphaned_fork_snapshot_templates_blocking(&config).is_err());
    assert!(snapshot.exists());
}

#[test]
fn fork_snapshots_are_unique_per_target() {
    let source = MachineRecord {
        machine_id: "fc-source".to_string(),
        spec_hash: "spec".to_string(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/base.ext4".to_string(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(60),
        snapshot_template: Some(SnapshotTemplateReference {
            key: "a".repeat(64),
            lifecycle: SnapshotTemplateLifecycle::Machine,
        }),
        snapshot_network_slot: None,
        workspace_recovery: None,
    };

    let first = fork_snapshot_template_key(&source, "fc-target-1");
    assert_eq!(first, fork_snapshot_template_key(&source, "fc-target-1"));
    assert_ne!(first, fork_snapshot_template_key(&source, "fc-target-2"));

    let mut second_source = source;
    second_source.machine_id = "fc-source-2".to_string();
    assert_ne!(
        first,
        fork_snapshot_template_key(&second_source, "fc-target-1")
    );
}

#[test]
fn explicit_snapshots_are_unique_and_reusable() {
    let source = MachineRecord {
        machine_id: "fc-source".to_string(),
        spec_hash: "spec".to_string(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/base.ext4".to_string(),
        slot: 7,
        network_enabled: true,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(60),
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    let first_id = Uuid::from_u128(1);
    let second_id = Uuid::from_u128(2);
    let first = explicit_snapshot_template_key(&source, first_id);
    assert_eq!(first, explicit_snapshot_template_key(&source, first_id));
    assert_ne!(first, explicit_snapshot_template_key(&source, second_id));

    let manifest = FirecrackerSnapshotManifest {
        format_version: SNAPSHOT_FORMAT_VERSION,
        resource_grant: None,
        template: false,
        template_key: first,
        spec_hash: source.spec_hash,
        source_network_slot: source.slot,
        runtime: source.runtime,
    };
    let encoded = serde_json::to_vec(&manifest).unwrap();
    let decoded: FirecrackerSnapshotManifest = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.format_version, SNAPSHOT_FORMAT_VERSION);
    assert_eq!(decoded.source_network_slot, 7);
    validate_snapshot_key(&decoded.template_key).unwrap();
}

#[tokio::test]
async fn ram_capture_rejects_external_disks_before_touching_the_source() -> Result<()> {
    let fixture = DurableStopFixture::new().await?;
    let shared = &fixture.backend.shared;
    let mut source = fixture.machine.record.clone();
    source.external_disks = vec![filesystem::DiskRole::Overlay];
    replace_manifest(&shared.config.state_root, &source)?;
    let error = FirecrackerSandboxBackend::capture_snapshot_locked(
        shared,
        &FirecrackerRequest {
            sandbox: fixture.request.clone(),
            egress_proxy: None,
        },
        &source.machine_id,
        &source.spec_hash,
        "a".repeat(64),
        SnapshotTemplateLifecycle::Snapshot,
    )
    .await
    .err()
    .context("external RAM capture accepted")?;
    assert_eq!(
        error.to_string(),
        "Firecracker RAM snapshots do not support external disks; use filesystem snapshots"
    );
    assert!(!shared.config.state_root.join("snapshots").exists());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn guest_liveness_probe_fails_a_stalled_operation_when_the_guest_is_gone() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let delay_ms = 25;
    let shared = test_shared(
        FirecrackerConfig {
            state_root: directory.path().into(),
            timeouts: FirecrackerTimeouts {
                guest_liveness_probe_delay_ms: delay_ms,
                ..Default::default()
            },
            ..Default::default()
        },
        HashMap::new(),
    )?;
    let guest = GuestClient::new(shared, directory.path().join("missing.vsock"));
    let started = tokio::time::Instant::now();

    let error = guest
        .with_liveness_probe(std::future::pending::<Result<()>>())
        .await
        .unwrap_err();

    assert_eq!(
        error.failure(),
        Some(&crate::SandboxFailure::GuestUnresponsive)
    );
    assert_eq!(started.elapsed(), Duration::from_millis(delay_ms));
    Ok(())
}

#[tokio::test]
async fn guest_liveness_probe_preserves_a_slow_command_when_ping_succeeds() -> Result<()> {
    async fn reply(stream: &mut tokio::net::UnixStream, response: GuestResponse) -> Result<()> {
        let payload = serde_json::to_vec(&Message::new(response))?;
        stream.write_u32(u32::try_from(payload.len())?).await?;
        stream.write_all(&payload).await?;
        Ok(())
    }

    let directory = tempfile::tempdir_in("/tmp")?;
    let shared = test_shared(
        FirecrackerConfig {
            state_root: directory.path().into(),
            ..Default::default()
        },
        HashMap::new(),
    )?;
    let socket = directory.path().join("vsock");
    let listener = UnixListener::bind(&socket)?;
    let guest = GuestClient::new(shared, socket);
    let request = test_request("slow-readiness", 512);
    let command = SandboxCommand {
        argv: vec!["/bin/true".into()],
        env: HashMap::new(),
        display_argv: None,
        cwd: None,
        timeout: Some(Duration::from_secs(5)),
    };

    let receive = || async {
        let (stream, _) = listener.accept().await?;
        let mut reader = AsyncBufReader::new(stream);
        let mut handshake = String::new();
        reader.read_line(&mut handshake).await?;
        assert_eq!(handshake, "CONNECT 10052\n");
        reader.get_mut().write_all(b"OK 1073741824\n").await?;
        let length = reader.read_u32().await? as usize;
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).await?;
        let request: Message<ProtocolGuestRequest<()>> = serde_json::from_slice(&payload)?;
        Ok::<_, anyhow::Error>((reader.into_inner(), request.payload))
    };
    let respond = async {
        let (mut exec, request) = receive().await?;
        assert!(matches!(request, ProtocolGuestRequest::Exec { .. }));
        let (mut ping, request) = receive().await?;
        assert!(matches!(request, ProtocolGuestRequest::Ping));
        reply(
            &mut ping,
            GuestResponse {
                identity: Some(exo_firecracker_protocol::GuestIdentity {
                    implementation_version: "test".into(),
                    build_id: "test".into(),
                }),
                ..GuestResponse::ok()
            },
        )
        .await?;
        assert_eq!(ping.read(&mut [0]).await?, 0);
        reply(
            &mut exec,
            GuestResponse {
                stdout: Some("ready".into()),
                exit_code: Some(0),
                ..GuestResponse::ok()
            },
        )
        .await
    };

    let (output, response) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(
            guest.with_liveness_probe(guest.exec(&request.spec, &command)),
            respond
        )
    })
    .await?;
    response?;
    let output = output?;
    assert!(output.ok);
    assert_eq!(output.stdout, "ready");
    Ok(())
}

#[tokio::test]
async fn vsock_request_uses_firecracker_handshake_and_framing() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("exo.vsock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = AsyncBufReader::new(stream);
        let mut handshake = String::new();
        stream.read_line(&mut handshake).await.unwrap();
        assert_eq!(handshake, "CONNECT 10052\n");
        stream
            .get_mut()
            .write_all(b"OK 1073741824\n")
            .await
            .unwrap();
        stream.get_mut().flush().await.unwrap();
        let mut stream = stream.into_inner();
        let length = stream.read_u32().await.unwrap() as usize;
        let mut request = vec![0; length];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, br#"{"type":"ping"}"#);
        let response = br#"{"ok":true}"#;
        stream
            .write_all(&(response.len() as u32).to_be_bytes())
            .await
            .unwrap();
        stream.write_all(response).await.unwrap();
    });

    let response = vsock_request(&socket, br#"{"type":"ping"}"#).await.unwrap();
    assert_eq!(response, br#"{"ok":true}"#);
    server.await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "Firecracker sandbox execution is only supported on Linux"
)]
async fn process_termination_survives_wait_cleanup_and_one_shot_shutdown() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        for completed in [false, true] {
            for one_shot in [false, true] {
                let directory = tempfile::tempdir()?;
                let socket = directory.path().join("guest.vsock");
                let listener = UnixListener::bind(&socket)?;
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await?;
                    let mut stream = AsyncBufReader::new(stream);
                    let mut handshake = String::new();
                    stream.read_line(&mut handshake).await?;
                    assert_eq!(handshake, "CONNECT 10052\n");
                    stream.get_mut().write_all(b"OK 1073741824\n").await?;
                    let mut stream = stream.into_inner();
                    let length = stream.read_u32().await? as usize;
                    let mut payload = vec![0; length];
                    stream.read_exact(&mut payload).await?;
                    let request: Message<ProtocolGuestRequest<()>> =
                        serde_json::from_slice(&payload)?;
                    assert!(matches!(
                        request.payload,
                        ProtocolGuestRequest::KillProcess { process_id }
                            if process_id == "test-process"
                    ));
                    let response = serde_json::to_vec(&Message::new(GuestResponse::ok()))?;
                    stream.write_u32(response.len() as u32).await?;
                    stream.write_all(&response).await?;
                    Ok::<(), anyhow::Error>(())
                });
                let shared = test_shared(
                    FirecrackerConfig {
                        state_root: directory.path().into(),
                        ..Default::default()
                    },
                    HashMap::new(),
                )?;
                let cleanup = Arc::new(ProcessCleanup {
                    guest: GuestClient::new(shared, socket),
                    process_id: "test-process".into(),
                    machine_id: one_shot.then(|| "fc-termination-test".into()),
                    terminated: tokio::sync::Mutex::new(false),
                });
                let wait: futures::future::BoxFuture<'static, Result<i32>> = if completed {
                    Box::pin(async { Ok(0) })
                } else {
                    Box::pin(std::future::pending())
                };
                let waiter = ProcessWait {
                    wait,
                    cleanup: Some(cleanup.clone()),
                };
                if completed {
                    assert_eq!(waiter.await?, 0);
                } else {
                    drop(waiter);
                }
                crate::SandboxProcessControl::terminate(cleanup.as_ref()).await?;
                server.await??;
                crate::SandboxProcessControl::terminate(cleanup.as_ref()).await?;
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await?
}

#[test]
fn deleted_snapshot_waits_for_restore_lease_and_refuses_new_restores() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..Default::default()
    };
    let key = "f".repeat(64);
    let snapshot =
        create_snapshot_template(directory.path(), &key, SnapshotTemplateLifecycle::Snapshot);
    let lease = open_snapshot_template_lease(&config, &key).unwrap();
    File::create(snapshot.join(SNAPSHOT_DELETE_FILE)).unwrap();
    assert!(open_snapshot_template_lease(&config, &key).is_err());
    assert!(
        reap_orphaned_fork_snapshot_templates_blocking(&config)
            .unwrap()
            .is_empty()
    );
    assert!(snapshot.exists());
    lease.unlock().unwrap();
    drop(lease);
    assert_eq!(
        reap_orphaned_fork_snapshot_templates_blocking(&config).unwrap(),
        vec![key]
    );
    assert!(!snapshot.exists());
}

#[test]
fn persistent_snapshot_expiry_reclaims_files() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    fs::create_dir(directory.path().join("manifests")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..Default::default()
    };
    let key = "f".repeat(64);
    let snapshot =
        create_snapshot_template(directory.path(), &key, SnapshotTemplateLifecycle::Snapshot);
    let lease = File::open(snapshot.join(SNAPSHOT_LEASE_FILE)).unwrap();
    lease
        .set_times(std::fs::FileTimes::new().set_modified(SystemTime::now() - SNAPSHOT_MAX_AGE))
        .unwrap();
    assert!(open_snapshot_template_lease(&config, &key).is_err());
    assert_eq!(
        reap_orphaned_fork_snapshot_templates_blocking(&config).unwrap(),
        vec![key]
    );
    assert!(!snapshot.exists());
}

#[test]
fn firecracker_config_preserves_defaults_and_serializes_overrides() {
    let json = r#"{
        "firecracker_bin": "/usr/local/bin/firecracker",
        "jailer_bin": "/usr/local/bin/jailer",
        "kernel": "/kernel",
        "initramfs": "/initramfs",
        "state_root": "/state",
        "image_size_gib": 8,
        "workspace_size_gib": 20,
        "jailer_uid_base": 100000,
        "dns_server": "1.1.1.1",
        "allowed_egress_cidrs": [],
        "allowed_local_images": [],
        "allowed_registries": [],
        "network_bytes_per_second": 104857600
    }"#;
    let mut config: FirecrackerConfig = serde_json::from_str(json).unwrap();
    assert_eq!(
        config.timeouts,
        FirecrackerTimeouts {
            guest_ready_timeout_ms: 30_000,
            pid_file_startup_timeout_ms: 5_000,
            process_stop_timeout_ms: 5_000,
            guest_request_timeout_ms: 40_000,
            guest_liveness_probe_delay_ms: 2_000,
        }
    );
    config.timeouts = serde_json::from_str(r#"{"guest_liveness_probe_delay_ms":250}"#).unwrap();
    assert_eq!(
        config.timeouts,
        FirecrackerTimeouts {
            guest_liveness_probe_delay_ms: 250,
            ..Default::default()
        }
    );
    assert_eq!(config.snapshot_budget_bytes, 64 * 1024 * 1024 * 1024);
    assert_eq!(
        config.snapshot_budget_bytes,
        FirecrackerConfig::default().snapshot_budget_bytes
    );
    assert_eq!(config.memory_footprint_mib(2048), 2253);
    config.memory_overhead_percent = 20;
    config.snapshot_budget_bytes = 128 * 1024 * 1024 * 1024;
    let round_trip: FirecrackerConfig =
        serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    assert_eq!(round_trip, config);
}

#[test]
fn snapshot_budget_is_shared_and_uses_the_configured_limit() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..Default::default()
    };
    let mut allocated = 0;
    for path in [
        config.state_root.join("snapshots/template/memory"),
        config
            .state_root
            .join("filesystem-snapshots/sandbox/capture/overlay.ext4"),
        jail_dir(&config, "fc-0000000000000000-00000000").join("snapshot-memory"),
    ] {
        fs::create_dir_all(path.parent().unwrap())?;
        let mut file = File::create(path)?;
        file.write_all(&[1; 4096])?;
        file.sync_all()?;
        allocated += file.metadata()?.blocks() * 512;
    }
    assert!(allocated > 0);
    assert_eq!(retained_snapshot_bytes(&config)?, allocated);
    config.snapshot_budget_bytes = allocated - 1;
    let error = enforce_snapshot_budget(&config).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Firecracker snapshot storage budget exhausted; delete unused snapshots"
    );
    let error = error
        .context("capturing a snapshot")
        .context("outer operation");
    match error {
        crate::SandboxError::Failure {
            failure:
                crate::SandboxFailure::SnapshotBudgetExhausted {
                    limit_bytes,
                    accounted_bytes,
                },
            ..
        } => {
            assert_eq!(limit_bytes, allocated - 1);
            assert_eq!(accounted_bytes, allocated);
        }
        other => panic!("expected snapshot capacity error, got {other:?}"),
    }
    config.snapshot_budget_bytes = allocated;
    enforce_snapshot_budget(&config)?;
    Ok(())
}

#[test]
fn snapshot_budget_preserves_accounting_io_errors() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: directory.path().into(),
        snapshot_budget_bytes: 0,
        ..Default::default()
    };
    fs::write(
        config.state_root.join("filesystem-snapshots"),
        b"not a directory",
    )?;
    let error = enforce_snapshot_budget(&config).unwrap_err();
    match error {
        crate::SandboxError::Internal(error) => {
            assert!(error.downcast_ref::<std::io::Error>().is_some())
        }
        other => panic!("expected internal accounting error, got {other:?}"),
    }
    Ok(())
}

#[test]
fn snapshot_budget_counts_allocated_blocks_once_per_inode() {
    let directory = tempfile::tempdir().unwrap();
    fs::create_dir(directory.path().join("snapshots")).unwrap();
    let config = FirecrackerConfig {
        state_root: directory.path().to_path_buf(),
        ..Default::default()
    };
    let snapshot = create_snapshot_template(
        directory.path(),
        &"a".repeat(64),
        SnapshotTemplateLifecycle::Snapshot,
    );
    let mut memory = File::create(snapshot.join("memory")).unwrap();
    memory.set_len(32 * 1024 * 1024 * 1024).unwrap();
    memory.write_all(&[1; 4096]).unwrap();
    memory.sync_all().unwrap();
    let allocated = memory.metadata().unwrap().blocks() * 512;
    assert!(allocated >= 4096 && allocated < memory.metadata().unwrap().len());
    assert_eq!(
        snapshot_directory_bytes(&snapshot, &mut HashSet::new()).unwrap(),
        allocated,
    );

    let second = config.state_root.join("snapshots").join("second");
    fs::create_dir(&second).unwrap();
    let mut second_memory = File::create(second.join("memory")).unwrap();
    second_memory
        .set_len(DEFAULT_SNAPSHOT_BUDGET_BYTES)
        .unwrap();
    second_memory.write_all(&[2; 4096]).unwrap();
    second_memory.sync_all().unwrap();
    assert!(enforce_snapshot_budget(&config).is_ok());

    let machine = jail_dir(&config, "fc-0000000000000000-00000000");
    fs::create_dir_all(&machine).unwrap();
    fs::hard_link(snapshot.join("memory"), machine.join("snapshot-memory")).unwrap();
    let mut inodes = HashSet::new();
    assert_eq!(
        snapshot_directory_bytes(&snapshot, &mut inodes).unwrap(),
        allocated
    );
    assert_eq!(snapshot_directory_bytes(&machine, &mut inodes).unwrap(), 0);
    fs::remove_dir_all(snapshot).unwrap();
    assert_eq!(
        snapshot_directory_bytes(&machine, &mut HashSet::new()).unwrap(),
        allocated,
    );
    assert!(enforce_snapshot_budget(&config).is_ok());
}

pub(super) fn test_shared(
    config: FirecrackerConfig,
    warm_machines: HashMap<SandboxId, WarmMachineEntry>,
) -> Result<Arc<Shared>> {
    let state_lock = File::create(config.state_root.join("backend.lock"))?;
    Ok(Arc::new(Shared {
        config,
        host_fingerprint: test_host_runtime(),
        _state_lock: state_lock,
        warm_machines: Mutex::new(warm_machines),
        egress_transports: StdMutex::new(HashMap::new()),
        lifecycle_locks: MachineLifecycleLocks::default(),
        capacity_gate: Mutex::new(()),
        starting_machines: Arc::new(StdMutex::new(HashSet::new())),
        filesystem_disks: StdMutex::new(HashMap::new()),
        active_filesystem_disks: StdMutex::new(HashMap::new()),
        uncommitted_allocations: StdMutex::default(),
        pending_machine_teardowns: StdMutex::default(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        stop_cgroup_override: StdMutex::default(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        stop_pid_override: StdMutex::default(),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        egress_init_fault: StdMutex::default(),
        #[cfg(target_os = "linux")]
        remove_disk_before_restore_commit: AtomicBool::default(),
    }))
}

#[tokio::test]
async fn snapshot_grant_is_part_of_the_allocation_without_changing_its_identity() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for name in ["manifests", "slots"] {
        fs::create_dir(directory.path().join(name))?;
    }
    let mut shared = test_shared(
        FirecrackerConfig {
            state_root: directory.path().into(),
            ..Default::default()
        },
        HashMap::new(),
    )?;
    Arc::get_mut(&mut shared)
        .unwrap()
        .host_fingerprint
        .growth_capacity = Some(test_growth_capacity(8, 8192));
    let request = FirecrackerRequest::from(test_request("grant", 4096));
    let error = shared
        .new_machine_record(
            &request,
            "fc-grant",
            "spec",
            None,
            SandboxResourceShape::new(1, 8193),
            Vec::new(),
        )
        .await
        .unwrap_err();
    let error = error.to_string();
    assert!(error.contains("8193 MiB"), "{error}");
    assert!(error.contains("capacity 8192 MiB"), "{error}");
    assert!(error.contains("restore"), "{error}");
    let mut oversized = request.clone();
    oversized.spec.resources = SandboxResourceShape::new(1, 8193);
    assert!(
        shared
            .new_machine_record(&oversized, "fc-oversized", "spec", None, None, Vec::new())
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(directory.path().join("manifests"))?.count(), 0);
    assert_eq!(fs::read_dir(directory.path().join("slots"))?.count(), 0);
    let (record, _) = shared
        .new_machine_record(
            &request,
            "fc-grant",
            "spec",
            None,
            SandboxResourceShape::new(1, 8192),
            Vec::new(),
        )
        .await?;
    let persisted = shared
        .load_machine_record(&record.machine_id)
        .await?
        .unwrap();
    assert_eq!(persisted.runtime.memory_mib, 4096);
    assert_eq!(persisted.spec_hash, "spec");
    assert_eq!(balloon::grant(&persisted)?, 8192);
    let payload = FirecrackerSnapshotManifest {
        format_version: SNAPSHOT_FORMAT_VERSION,
        resource_grant: persisted.resource_grant,
        template: false,
        template_key: "a".repeat(64),
        spec_hash: persisted.spec_hash.clone(),
        source_network_slot: persisted.slot,
        runtime: persisted.runtime.clone(),
    }
    .into_payload()?;
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    assert_eq!(
        backend.host_resource_reservation(request.spec.resources.unwrap(), Some(&payload))?,
        backend.host_resource_reservation(balloon::resources(&persisted)?, None)?,
    );
    assert_eq!(
        fs::metadata(manifest_path(directory.path(), &record.machine_id))?.mode() & 0o777,
        0o600
    );
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "Firecracker sandbox execution is only supported on Linux"
)]
async fn reapers_skip_busy_families_and_revisit_them_after_release() -> Result<()> {
    for stale in [false, true] {
        let directory = tempfile::tempdir()?;
        for name in ["manifests", "leases", "slots"] {
            fs::create_dir(directory.path().join(name))?;
        }
        let shared = test_shared(
            FirecrackerConfig {
                state_root: directory.path().into(),
                max_machines: NonZeroUsize::new(4),
                ..Default::default()
            },
            HashMap::new(),
        )?;
        let mut ids = Vec::new();
        for sandbox in ["busy", "idle"] {
            let mut request = FirecrackerRequest::from(test_request(sandbox, 512));
            request.lifecycle.idle_ttl = Some(Duration::ZERO);
            let hash = sandbox_spec_hash(&request.spec);
            let id = machine_id(sandbox, &hash);
            shared
                .new_machine_record(&request, &id, &hash, None, None, Vec::new())
                .await?;
            ids.push(id);
        }
        let backend = FirecrackerSandboxBackend {
            external_proxy: None,
            shared,
            egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
        };
        let busy = backend.shared.lifecycle_locks.lock_sandbox("busy").await;
        let reap = || async {
            if stale {
                backend.reap_stale_machines().await
            } else {
                backend.reap_expired_machines().await
            }
        };
        tokio::time::timeout(Duration::from_secs(2), reap()).await??;
        assert!(backend.shared.load_machine_record(&ids[0]).await?.is_some());
        assert!(backend.shared.load_machine_record(&ids[1]).await?.is_none());
        drop(busy);
        reap().await?;
        assert!(backend.shared.load_machine_record(&ids[0]).await?.is_none());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn lifecycle_backend(root: &Path) -> Result<FirecrackerSandboxBackend> {
    for name in ["manifests", "leases", "slots"] {
        fs::create_dir_all(root.join(name))?;
    }
    let shared = test_shared(
        FirecrackerConfig {
            state_root: root.into(),
            ..Default::default()
        },
        HashMap::new(),
    )?;
    Ok(FirecrackerSandboxBackend {
        external_proxy: None,
        shared,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn workspace_request(id: &str) -> FirecrackerRequest {
    let mut request = test_request(id, 512);
    request.lifecycle.idle_ttl = Some(Duration::from_secs(600));
    request
        .spec
        .durable_file_systems
        .push(crate::DurableFileSystem {
            name: "workspace".into(),
            mount_path: "/workspace".into(),
            mode: FileSystemMountMode::ReadWrite,
            size_bytes: None,
        });
    FirecrackerRequest::from(request)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn expired_external_workspace_still_requires_restore() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let backend = lifecycle_backend(directory.path())?;
    let shared = &backend.shared;
    let mut request = workspace_request("expired-workspace");
    request.lifecycle.idle_ttl = Some(Duration::ZERO);
    let hash = sandbox_spec_hash(&request.spec);
    let id = machine_id(&request.sandbox_id, &hash);
    let role = FirecrackerFilesystemDiskRole::Workspace;
    let (record, _) = shared
        .new_machine_record(&request, &id, &hash, None, None, vec![role])
        .await?;
    shared.touch_machine_lease(&id).await?;
    request.sandbox.provider_state = Some(serde_json::to_value(FirecrackerProviderState {
        machine_id: id.clone(),
        spec_hash: hash,
        guest_ip: None,
    })?);

    backend.reap_expired_machines().await?;
    assert!(!resource_slot_path(directory.path(), record.slot).try_exists()?);
    drop(backend);
    let backend = lifecycle_backend(directory.path())?;
    let marker = workspace_restore_marker(
        directory.path(),
        &sandbox_lifecycle_key(&request.sandbox_id),
    );

    // Check before rollback removes the allocation. The fixture has no boot image,
    // so even a fresh local launch would eventually return an error.
    let result = backend
        .with_acquisition(async |guard| {
            let acquired = backend
                .acquire_resolved_guarded(request.clone(), Arc::clone(&guard))
                .await;
            assert!(
                !guard.is_armed(),
                "allocated a fresh workspace without restoring the external disk"
            );
            acquired
        })
        .await;
    assert!(result.is_err());
    backend.stop_request(request.sandbox.clone()).await?;
    assert!(marker.is_file());
    backend.terminate(request.sandbox).await?;
    assert!(!marker.exists());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn expired_external_allocation_releases_slot_and_backing_file() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let backend = lifecycle_backend(root)?;
    let mut request = FirecrackerRequest::from(test_request("expired-external", 512));
    request.lifecycle.idle_ttl = Some(Duration::ZERO);
    let hash = sandbox_spec_hash(&request.spec);
    let id = machine_id(&request.sandbox_id, &hash);
    let role = FirecrackerFilesystemDiskRole::Overlay;
    let (record, _) = backend
        .shared
        .new_machine_record(&request, &id, &hash, None, None, vec![role])
        .await?;
    let jail = jail_root(&backend.shared.config, &id);
    fs::create_dir_all(&jail)?;
    let backing = root.join("backing.ext4");
    fs::write(&backing, b"overlay")?;
    fs::hard_link(&backing, jail.join(role.file_name(false)))?;
    backend.shared.touch_machine_lease(&id).await?;
    assert!(expired_machine_record(root, &id, SystemTime::now())?.is_some());

    backend.reap_expired_machines().await?;

    let slot_claimed = resource_slot_path(root, record.slot).try_exists()?;
    let backing_links = fs::metadata(backing)?.nlink();
    assert_eq!((slot_claimed, backing_links), (false, 1));
    Ok(())
}

#[tokio::test]
async fn guest_clock_sync_uses_host_time_and_propagates_errors() -> Result<()> {
    for succeeds in [true, false] {
        let directory = tempfile::tempdir()?;
        let shared = test_shared(
            FirecrackerConfig {
                state_root: directory.path().into(),
                ..Default::default()
            },
            HashMap::new(),
        )?;
        let socket = directory.path().join("vsock");
        let listener = UnixListener::bind(&socket)?;
        let guest = GuestClient::new(shared, socket);
        let before = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
        let respond = async {
            let (stream, _) = listener.accept().await?;
            let mut stream = AsyncBufReader::new(stream);
            let mut handshake = String::new();
            stream.read_line(&mut handshake).await?;
            assert_eq!(handshake, "CONNECT 10052\n");
            stream.get_mut().write_all(b"OK 1073741824\n").await?;
            let mut stream = stream.into_inner();
            let length = stream.read_u32().await? as usize;
            let mut payload = vec![0; length];
            stream.read_exact(&mut payload).await?;
            let request: Message<ProtocolGuestRequest<()>> = serde_json::from_slice(&payload)?;
            assert_eq!(request.protocol_version, PROTOCOL_VERSION);
            let ProtocolGuestRequest::SyncClock {
                unix_seconds,
                nanoseconds,
            } = request.payload
            else {
                panic!("expected clock synchronization");
            };
            let time = Duration::new(unix_seconds, nanoseconds);
            assert!(time >= before);
            assert!(time <= SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?);
            let response = if succeeds {
                GuestResponse::ok()
            } else {
                GuestResponse::error("clock_settime denied")
            };
            let payload = serde_json::to_vec(&Message::new(response))?;
            stream.write_u32(payload.len() as u32).await?;
            stream.write_all(&payload).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (result, response) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(guest.sync_clock(), respond)
        })
        .await?;
        response?;
        if succeeds {
            result?;
        } else {
            assert!(format!("{:#}", result.unwrap_err()).contains("clock_settime denied"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn template_restore_with_restricted_egress_still_validates_mounts() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: directory.path().into(),
        ..Default::default()
    };
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: test_shared(config, HashMap::new())?,
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    let ca = rcgen::generate_simple_self_signed(vec!["proxy.test".into()])?;
    let backend = backend.with_external_proxy(crate::egress::ExternalProxyConfig {
        url: url::Url::parse("http://127.0.0.1:9401")?,
        username: "template-test".into(),
        password: "template-test-password".into(),
        ca_pem: ca.cert.pem(),
        environment: HashMap::new(),
        credential_authorizations: HashMap::new(),
    })?;
    let request = SandboxRequest {
        policy: crate::EgressPolicy {
            proxy_authorizes_https: false,
            networking: SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["github.com".into()],
            },
            allowed_tcp_ports: Some(vec![443]),
            credentials: vec![],
        },
        sandbox_id: "restricted-template".into(),
        scope: crate::ResourceScope::Global,
        provider_state: None,
        lifecycle: crate::SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(60)),
        },
        spec: SandboxSpec {
            image: "/unused.ext4".into(),
            resources: None,
            mounts: vec![crate::SandboxMount {
                host_path: directory.path().join("repo"),
                guest_path: "/repo".into(),
                access: crate::SandboxMountAccess::ReadWrite,
                internal: false,
            }],
            durable_file_systems: vec![],
            tcp_ports: vec![],
            default_workdir: "/workspace".into(),
        },
    };
    let payload = FirecrackerSnapshotManifest {
        format_version: SNAPSHOT_FORMAT_VERSION,
        resource_grant: None,
        template: true,
        template_key: "a".repeat(64),
        spec_hash: template_spec_hash(&request.spec),
        source_network_slot: 1,
        runtime: test_runtime(),
    }
    .into_payload()?;
    let error = backend
        .acquire_from_snapshot(request, payload)
        .await
        .err()
        .context("host bind mounts must not restore")?;
    assert_eq!(
        error.failure(),
        Some(&crate::SandboxFailure::InvalidRequest {
            message: "Firecracker does not support host bind mounts; declare a filesystem resource instead"
                .into(),
        })
    );
    Ok(())
}

#[tokio::test]
async fn idle_reap_closes_egress_before_machine_cleanup_can_fail() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for name in ["manifests", "leases"] {
        fs::create_dir(directory.path().join(name))?;
    }
    let config = FirecrackerConfig {
        state_root: directory.path().into(),
        ..Default::default()
    };
    let record = MachineRecord {
        machine_id: "fc-egress-reaped".into(),
        spec_hash: "test".into(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/images/test.ext4".into(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: Vec::new(),
        idle_ttl_seconds: Some(0),
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    write_manifest(directory.path(), &record)?;
    let shared = test_shared(config, HashMap::new())?;
    let pid_path = shared.pid_path(&record.machine_id);
    fs::create_dir_all(pid_path.parent().unwrap())?;
    fs::write(&pid_path, "invalid-pid")?;
    let listener = Arc::new(LocalEgressTransport::for_hosts(&["api.test".into()]).await?);
    shared
        .egress_transports
        .lock()
        .unwrap()
        .insert(record.machine_id.clone(), listener.clone());
    let backend = FirecrackerSandboxBackend {
        external_proxy: None,
        shared: shared.clone(),
        egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
    };
    assert_eq!(shared.is_running(&record.machine_id).await?, Some(false));
    assert!(backend.reap_expired_machines().await.is_err());
    assert!(listener.is_closed());
    assert!(shared.egress_transports.lock().unwrap().is_empty());
    let endpoints = listener.endpoints();
    let replacement = LocalEgressTransport::with_config(
        crate::EgressListenConfig {
            bind_address: *endpoints.http.ip(),
            advertised_address: *endpoints.http.ip(),
            http_port: endpoints.http.port(),
            https_port: endpoints.https.port(),
            dns_port: endpoints.dns.port(),
        },
        &[],
    )
    .await?;
    replacement.close();
    Ok(())
}

struct DurableStopFixture {
    _directory: tempfile::TempDir,
    backend: FirecrackerSandboxBackend,
    request: SandboxRequest,
    machine: Machine,
    listener: UnixListener,
    handle: Arc<FirecrackerSandboxHandle>,
    egress_transport: Arc<LocalEgressTransport>,
}

impl DurableStopFixture {
    async fn new() -> Result<Self> {
        let directory = tempfile::tempdir_in("/tmp")?;
        for name in ["manifests", "leases", "slots"] {
            fs::create_dir(directory.path().join(name))?;
        }
        let config = FirecrackerConfig {
            state_root: directory.path().into(),
            ..Default::default()
        };
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Limited {
                allowed_hosts: vec!["api.test".into()],
            }
            .into(),
            sandbox_id: "durable".into(),
            scope: crate::ResourceScope::Global,
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "/images/test.ext4".into(),
                resources: Default::default(),
                mounts: vec![],
                durable_file_systems: vec![],
                default_workdir: "/workspace".into(),
            },
            lifecycle: crate::SandboxLifecycleConfig {
                idle_ttl: Some(Duration::from_secs(60)),
            },
            provider_state: None,
        };
        let record = MachineRecord {
            machine_id: machine_id(&request.sandbox_id, &sandbox_spec_hash(&request.spec)),
            spec_hash: sandbox_spec_hash(&request.spec),
            runtime: test_runtime(),
            resource_grant: None,
            external_disks: Vec::new(),
            resolved_image: request.spec.image.clone(),
            slot: 1,
            network_enabled: false,
            workspace_id: Some("workspace".into()),
            resource_paths: Vec::new(),
            idle_ttl_seconds: None,
            snapshot_template: None,
            snapshot_network_slot: None,
            workspace_recovery: None,
        };
        write_manifest(directory.path(), &record)?;
        let shared = test_shared(
            config,
            HashMap::from([(
                request.sandbox_id.clone(),
                WarmMachineEntry {
                    egress_proxy: None,
                    networking: SandboxNetworkPolicy::Disabled,
                    machine_id: record.machine_id.clone(),
                    spec_hash: record.spec_hash.clone(),
                    idle_ttl: None,
                    last_used_at: Instant::now(),
                },
            )]),
        )?;
        let machine = machine_from_record(&shared.config, record);
        fs::create_dir_all(machine.vsock_path.parent().unwrap())?;
        let listener = UnixListener::bind(&machine.vsock_path)?;
        // Only liveness reads this PID. The fake guest removes it before a
        // reply that permits cleanup so it never signals the test process.
        fs::write(
            shared.pid_path(&machine.record.machine_id),
            std::process::id().to_string(),
        )?;
        let backend = FirecrackerSandboxBackend {
            external_proxy: None,
            shared,
            egress: Arc::new(EgressRuntime::new(None, Arc::new(PublicUpstreamResolver))),
        };
        let egress_transport =
            Arc::new(LocalEgressTransport::for_hosts(&["api.test".into()]).await?);
        backend
            .shared
            .egress_transports
            .lock()
            .unwrap()
            .insert(machine.record.machine_id.clone(), egress_transport.clone());
        let handle = backend
            .egress
            .acquire(
                crate::egress::AcquisitionMode::Acquire,
                request.clone(),
                None,
                |_| async { Ok(egress_transport.clone() as Arc<dyn EgressTransport>) },
                |egress| async {
                    Ok(FirecrackerSandboxHandle {
                        egress,
                        id: request.sandbox_id.clone(),
                        machine: machine.clone(),
                        request: request.clone().into(),
                        spec_hash: machine.record.spec_hash.clone(),
                        shared: backend.shared.clone(),
                        one_shot: false,
                    })
                },
                async { panic!("successful acquisition must not terminate the sandbox") },
            )
            .await?;
        Ok(Self {
            _directory: directory,
            backend,
            request,
            machine,
            listener,
            handle,
            egress_transport,
        })
    }

    async fn sync_request(&self) -> Result<UnixStream> {
        let (stream, _) = self.listener.accept().await?;
        let mut stream = AsyncBufReader::new(stream);
        let mut handshake = String::new();
        stream.read_line(&mut handshake).await?;
        assert_eq!(handshake, "CONNECT 10052\n");
        stream.get_mut().write_all(b"OK 1073741824\n").await?;
        let mut stream = stream.into_inner();
        let length = stream.read_u32().await? as usize;
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload).await?;
        let request: Message<ProtocolGuestRequest<()>> = serde_json::from_slice(&payload)?;
        assert!(
            matches!(request.payload, ProtocolGuestRequest::SyncFilesystem { path } if path == "/workspace")
        );
        Ok(stream)
    }

    async fn sync_reply(&self, response: GuestResponse, exit_guest: bool) -> Result<()> {
        let mut stream = self.sync_request().await?;
        if exit_guest {
            fs::remove_file(
                self.backend
                    .shared
                    .pid_path(&self.machine.record.machine_id),
            )?;
        }
        let payload = serde_json::to_vec(&Message::new(response))?;
        stream.write_u32(payload.len() as u32).await?;
        stream.write_all(&payload).await?;
        Ok(())
    }
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "uses Linux process liveness; no VM required"
)]
async fn terminate_flushes_durable_guest_without_acquiring_a_vm() -> Result<()> {
    let fixture = DurableStopFixture::new().await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            fixture.backend.terminate(fixture.request.clone()),
            fixture.sync_reply(GuestResponse::ok(), true),
        )
    })
    .await??;
    assert!(
        !fixture
            .backend
            .shared
            .manifest_path(&fixture.machine.record.machine_id)
            .exists()
    );
    assert!(fixture.backend.shared.warm_machines.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "uses Linux process liveness; no VM required"
)]
async fn failed_stop_keeps_the_vm_and_egress_usable_until_retry() -> Result<()> {
    let fixture = DurableStopFixture::new().await?;
    let (stop, reply) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            fixture.handle.stop(),
            fixture.sync_reply(GuestResponse::error("sync failed"), false),
        )
    })
    .await?;
    reply?;
    assert!(format!("{:#}", stop.unwrap_err()).contains("sync failed"));
    assert!(!fixture.egress_transport.is_closed());
    assert!(
        fixture
            .backend
            .shared
            .pid_path(&fixture.machine.record.machine_id)
            .exists()
    );
    assert!(
        fixture
            .backend
            .shared
            .manifest_path(&fixture.machine.record.machine_id)
            .exists()
    );
    assert!(
        fixture
            .backend
            .shared
            .warm_machines
            .lock()
            .await
            .contains_key(&fixture.request.sandbox_id)
    );
    // The non-booting request path must preserve the same state.
    let (stop, reply) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            fixture.backend.stop_request(fixture.request.clone()),
            fixture.sync_reply(GuestResponse::error("sync failed"), false),
        )
    })
    .await?;
    reply?;
    assert!(format!("{:#}", stop.unwrap_err()).contains("sync failed"));
    assert!(!fixture.egress_transport.is_closed());
    // A subsequent successful stop closes egress even while the handle is retained.
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            fixture.handle.stop(),
            fixture.sync_reply(GuestResponse::ok(), true)
        )
    })
    .await??;
    assert!(fixture.egress_transport.is_closed());
    assert!(
        !fixture
            .backend
            .shared
            .manifest_path(&fixture.machine.record.machine_id)
            .exists()
    );
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "uses Linux process liveness; no VM required"
)]
async fn terminate_cleans_up_after_a_failed_durable_sync() -> Result<()> {
    let fixture = DurableStopFixture::new().await?;
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::try_join!(
            fixture.backend.terminate(fixture.request.clone()),
            fixture.sync_reply(GuestResponse::error("sync failed"), true),
        )
    })
    .await??;
    assert!(fixture.egress_transport.is_closed());
    assert!(
        !fixture
            .backend
            .shared
            .manifest_path(&fixture.machine.record.machine_id)
            .exists()
    );
    assert!(fixture.backend.shared.warm_machines.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    ignore = "uses Linux process liveness; no VM required"
)]
async fn terminate_cleans_up_when_the_guest_never_answers_sync() -> Result<()> {
    let fixture = DurableStopFixture::new().await?;
    let timeout = Duration::from_millis(
        fixture
            .backend
            .shared
            .config
            .timeouts
            .guest_request_timeout_ms,
    );
    let (finished, completion) = tokio::sync::oneshot::channel();
    let terminate = async {
        let result = fixture.backend.terminate(fixture.request.clone()).await;
        finished.send(()).unwrap();
        result
    };
    let silent_guest = async {
        let stream = fixture.sync_request().await?;
        // Simulate VM exit so cleanup can run without signaling the test process,
        // but hold its connection open to exercise the sync timeout, not EOF.
        fs::remove_file(
            fixture
                .backend
                .shared
                .pid_path(&fixture.machine.record.machine_id),
        )?;
        tokio::time::pause();
        tokio::time::advance(timeout + Duration::from_secs(1)).await;
        tokio::time::resume();
        completion.await?;
        drop(stream);
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(timeout * 2, async {
        tokio::try_join!(terminate, silent_guest)
    })
    .await??;
    assert!(fixture.egress_transport.is_closed());
    assert!(
        !fixture
            .backend
            .shared
            .manifest_path(&fixture.machine.record.machine_id)
            .exists()
    );
    assert!(fixture.backend.shared.warm_machines.lock().await.is_empty());
    Ok(())
}

#[test]
fn resource_disks_have_independent_guest_mounts_and_read_only_drives() -> Result<()> {
    use base64::Engine;
    let mut request = FirecrackerRequest {
        sandbox: SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "resources".into(),
            scope: crate::ResourceScope::Global,
            provider_state: None,
            lifecycle: Default::default(),
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "/base.ext4".into(),
                resources: None,
                mounts: vec![
                    crate::SandboxMount {
                        host_path: "/state/resources/threads/code".into(),
                        guest_path: "/workspace".into(),
                        access: crate::SandboxMountAccess::ReadWrite,
                        internal: true,
                    },
                    crate::SandboxMount {
                        host_path: "/state/resources/threads/fixtures".into(),
                        guest_path: "/fixtures with spaces".into(),
                        access: crate::SandboxMountAccess::ReadOnly,
                        internal: true,
                    },
                ],
                durable_file_systems: vec![],
                default_workdir: "/workspace".into(),
            },
        },
        egress_proxy: None,
    };
    request = prepare_request(request)?;
    let record = MachineRecord {
        machine_id: "fc-resources".into(),
        spec_hash: "resources".into(),
        runtime: test_runtime(),
        resource_grant: None,
        external_disks: Vec::new(),
        resolved_image: "/base.ext4".into(),
        slot: 1,
        network_enabled: false,
        workspace_id: None,
        resource_paths: vec!["/workspace".into(), "/fixtures with spaces".into()],
        idle_ttl_seconds: None,
        snapshot_template: None,
        snapshot_network_slot: None,
        workspace_recovery: None,
    };
    let configuration =
        firecracker_vm_configuration(&FirecrackerConfig::default(), &request, &record)?;
    assert!(
        !configuration
            .boot_source
            .boot_args
            .contains("exo_allow_guest_root")
    );
    let mut privileged_record = record.clone();
    privileged_record.runtime.allow_guest_root = true;
    let privileged =
        firecracker_vm_configuration(&FirecrackerConfig::default(), &request, &privileged_record)?;
    assert!(
        privileged
            .boot_source
            .boot_args
            .contains(" exo_allow_guest_root=1")
    );
    assert!(
        configuration
            .boot_source
            .boot_args
            .contains(" exo_workdir=/workspace")
    );
    assert_eq!(configuration.drives.len(), 4);
    assert!(!configuration.drives[2].is_read_only);
    assert!(configuration.drives[3].is_read_only);
    let encoded = configuration
        .boot_source
        .boot_args
        .split_whitespace()
        .find_map(|arg| arg.strip_prefix("exo_resource_mounts="))
        .unwrap();
    let mounts: Vec<exo_firecracker_protocol::GuestResourceMount> =
        serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(encoded)?)?;
    assert_eq!(mounts[0].device, "/dev/vdc");
    assert_eq!(mounts[0].path, "/workspace");
    assert_eq!(mounts[1].device, "/dev/vdd");
    assert_eq!(mounts[1].path, "/fixtures with spaces");
    assert!(mounts[1].read_only);
    request.spec.mounts[1].guest_path = "/workspace/nested".into();
    assert!(prepare_request(request.clone()).is_err());
    request.spec.mounts.pop();
    request.spec.mounts[0].internal = false;
    assert!(prepare_request(request).is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires root, KVM, FIRECRACKER_CONFIG, and FIRECRACKER_IMAGE with passwordless sudo"]
async fn guest_root_permission_live() -> Result<()> {
    let config: FirecrackerConfig = serde_json::from_str(&std::env::var("FIRECRACKER_CONFIG")?)?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    for allow_guest_root in [false, true] {
        let temp = tempfile::Builder::new()
            .prefix("r")
            .tempdir_in(&config.state_root)?;
        let backend = FirecrackerSandboxBackend::new(FirecrackerConfig {
            state_root: temp.path().join("s"),
            allowed_local_images: vec![image.clone().into()],
            allow_guest_root,
            workspace_size_gib: 1,
            ..config.clone()
        })
        .await?;
        let request = SandboxRequest {
            policy: SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "root-policy".into(),
            scope: crate::ResourceScope::Global,
            provider_state: None,
            spec: SandboxSpec {
                image: image.clone(),
                resources: SandboxResourceShape::new(1, 512),
                default_workdir: "/home/exo/workspace".into(),
                tcp_ports: vec![],
                mounts: vec![],
                durable_file_systems: vec![],
            },
            lifecycle: crate::SandboxLifecycleConfig::default(),
        };
        let result: Result<()> = async {
            let handle = backend.acquire(request.clone()).await?;
            let output = handle
                .exec(&SandboxCommand {
                    argv: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "test -x /usr/bin/sudo || exit 99; id -u; awk '/^NoNewPrivs:/ {print $2}' /proc/self/status; sudo -n id -u".into(),
                    ],
                    timeout: Some(Duration::from_secs(10)),
                    env: Default::default(),
                    cwd: None,
                    display_argv: None,
                })
                .await?;
            let expected = if allow_guest_root { "10001\n0\n0\n" } else { "10001\n1\n" };
            ensure!(output.stdout == expected && output.ok == allow_guest_root,
                "guest root policy {allow_guest_root}: {output:?}");
            Ok(())
        }.await;
        let cleanup = backend.terminate(request).await;
        result?;
        cleanup?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires root, KVM, TMPDIR on XFS, and access to docker.io"]
async fn registry_image_keeps_owners_and_modes_live() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("i").tempdir()?;
    let image = "docker.io/library/debian:bookworm-slim";
    let backend = FirecrackerSandboxBackend::new(FirecrackerConfig {
        state_root: temp.path().join("s"),
        allowed_registries: vec!["docker.io".into()],
        image_size_gib: 1,
        workspace_size_gib: 1,
        ..live_test_config()
    })
    .await?;
    let mut request = test_request("registry-image", 512);
    request.spec.image = image.into();
    // The guest agent gives this directory to the workload, so it must not be the root.
    request.spec.default_workdir = "/home/exo/workspace".into();
    let result: Result<()> = async {
        let handle = backend.acquire(request.clone()).await?;
        assert_eq!(
            shell(
                &handle,
                "mkdir /world 2>/dev/null || echo denied
                 stat -c '%u %g %a %n' / /etc/shadow /usr/bin/passwd /usr/bin/chage /tmp /home/exo"
            )
            .await?,
            "denied\n0 0 755 /\n0 42 640 /etc/shadow\n0 0 4755 /usr/bin/passwd\n0 42 2755 /usr/bin/chage\n\
             0 0 1777 /tmp\n10001 10001 755 /home/exo\n"
        );
        Ok(())
    }
    .await;
    backend.terminate_all().await?;
    result
}

#[tokio::test]
#[ignore = "requires root, KVM, TMPDIR on XFS, and FIRECRACKER_IMAGE"]
async fn resource_disks_live_isolate_resume_and_enforce_read_only() -> Result<()> {
    let temp = tempfile::Builder::new().prefix("r").tempdir()?;
    let source = temp.path().join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("file"), "baseline")?;
    let image = std::env::var("FIRECRACKER_IMAGE")?;
    let config = FirecrackerConfig {
        state_root: temp.path().join("s"),
        workspace_size_gib: 1,
        allowed_local_images: vec![image.clone().into()],
        ..live_test_config()
    };
    let store =
        crate::resources::ResourceStore::image_store(&config.state_root, 1024 * 1024 * 1024)?;
    let native = crate::resources::ResourceStore::new(&temp.path().join("native"))?;
    let resources = native.prepare(
        [
            ("code", "/workspace", FileSystemMountMode::ReadWrite),
            ("reference", "/reference", FileSystemMountMode::ReadOnly),
        ]
        .into_iter()
        .map(|(name, path, mode)| crate::resources::ResourceDefinition {
            name: name.into(),
            mount_path: Some(path.into()),
            mode,
            source: crate::resources::ResourceSource::Directory {
                path: source.clone(),
            },
        })
        .collect(),
    )?;
    let backend = FirecrackerSandboxBackend::new(config).await?;
    let agent = crate::Uuid7::now();
    let threads = [crate::Uuid7::now(), crate::Uuid7::now()];
    let request = |thread, mounts: Vec<crate::FileSystemMount>| SandboxRequest {
        policy: SandboxNetworkPolicy::Disabled.into(),
        sandbox_id: format!("resource-{thread}"),
        scope: crate::ResourceScope::Thread {
            agent_id: agent,
            thread_id: thread,
        },
        spec: SandboxSpec {
            tcp_ports: vec![],
            image: image.clone(),
            resources: SandboxResourceShape::new(2, 1024),
            mounts: mounts
                .into_iter()
                .map(|mount| crate::SandboxMount {
                    host_path: mount.host_path.into(),
                    guest_path: mount.mount_path,
                    access: match mount.mode {
                        FileSystemMountMode::ReadOnly => crate::SandboxMountAccess::ReadOnly,
                        FileSystemMountMode::ReadWrite => crate::SandboxMountAccess::ReadWrite,
                    },
                    internal: true,
                })
                .collect(),
            durable_file_systems: vec![],
            default_workdir: "/workspace".into(),
        },
        lifecycle: crate::SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(60)),
        },
        provider_state: None,
    };
    let command = |script: &str| SandboxCommand {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Default::default(),
        cwd: Some("/workspace".into()),
        timeout: Some(Duration::from_secs(10)),
        display_argv: None,
    };
    let materialize = |thread, resume| {
        native.with_image_sources(&resources, |archives| {
            store.materialize_images(crate::resources::MaterializeResourcesRequest {
                agent,
                thread,
                resources: resources.clone(),
                archives,
                credentials: vec![None, None],
                resume,
            })
        })
    };
    let result = async {
        let first_mounts = materialize(threads[0], false)?;
        let first_request = request(threads[0], first_mounts);
        let first = backend.acquire(first_request.clone()).await?;
        let output = first.exec(&command("printf private > file")).await?;
        ensure!(output.ok, "write failed: {}", output.stderr);
        let readonly = first
            .exec(&command("printf forbidden > /reference/file"))
            .await?;
        ensure!(
            !readonly.ok && readonly.stderr.contains("Read-only file system"),
            "read-only disk was writable: {readonly:?}"
        );
        let second_mounts = materialize(threads[1], false)?;
        let second = backend.acquire(request(threads[1], second_mounts)).await?;
        let output = second.exec(&command("cat file /reference/file")).await?;
        ensure!(
            output.ok && output.stdout == "baselinebaseline",
            "thread isolation failed: {output:?}"
        );
        first.stop().await?;
        fs::remove_dir_all(&source)?;
        let resumed_mounts = materialize(threads[0], true)?;
        let resumed = backend.acquire(request(threads[0], resumed_mounts)).await?;
        let output = resumed.exec(&command("cat file /reference/file")).await?;
        ensure!(
            output.ok && output.stdout == "privatebaseline",
            "resource edits were lost after restart: {output:?}"
        );
        Ok(())
    }
    .await;
    backend.terminate_all().await?;
    for thread in threads {
        backend.remove_thread_resources(agent, thread).await?;
    }
    result
}

#[test]
fn resource_backing_disks_are_private_to_the_thread() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let config = FirecrackerConfig {
        state_root: temp.path().into(),
        ..Default::default()
    };
    let agent_id = crate::Uuid7::now();
    let thread_id = crate::Uuid7::now();
    let scope = crate::ResourceScope::Thread {
        agent_id,
        thread_id,
    };
    let directory = temp
        .path()
        .join("resources/threads")
        .join(agent_id.to_string())
        .join(thread_id.to_string())
        .join("code");
    fs::create_dir_all(&directory)?;
    let disk = directory.join("volume.ext4");
    fs::write(&disk, [])?;
    assert_eq!(
        resource_disk(&config, scope, &directory)?,
        disk.canonicalize()?
    );
    assert!(resource_disk(&config, crate::ResourceScope::Global, &directory).is_err());
    assert!(resource_disk(&config, scope, temp.path()).is_err());
    let other_thread = crate::Uuid7::now();
    let other_directory = temp
        .path()
        .join("resources/threads")
        .join(agent_id.to_string())
        .join(other_thread.to_string());
    fs::create_dir(&other_directory)?;
    assert!(
        resource_disk(
            &config,
            crate::ResourceScope::Thread {
                agent_id,
                thread_id: other_thread
            },
            &directory
        )
        .is_err()
    );
    fs::remove_file(&disk)?;
    std::os::unix::fs::symlink(temp.path().join("outside"), &disk)?;
    assert!(resource_disk(&config, scope, &directory).is_err());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn spawn_readiness_guest(
    guest: UnixListener,
    requests: usize,
) -> tokio::task::JoinHandle<Result<()>> {
    tokio::spawn(async move {
        for _ in 0..requests {
            let (stream, _) = guest.accept().await?;
            let mut reader = AsyncBufReader::new(stream);
            let mut handshake = String::new();
            reader.read_line(&mut handshake).await?;
            assert_eq!(handshake, "CONNECT 10052\n");
            reader.get_mut().write_all(b"OK 1073741824\n").await?;
            let mut stream = reader.into_inner();
            let length = stream.read_u32().await? as usize;
            let mut payload = vec![0; length];
            stream.read_exact(&mut payload).await?;
            let request: Message<ProtocolGuestRequest<()>> = serde_json::from_slice(&payload)?;
            let online_vcpu_count = match request.payload {
                ProtocolGuestRequest::Ping => None,
                ProtocolGuestRequest::EnsureOnlineCpus { vcpu_count } => Some(vcpu_count),
                other => panic!("unexpected readiness request: {other:?}"),
            };
            let response = GuestResponse {
                online_vcpu_count,
                identity: Some(exo_firecracker_protocol::GuestIdentity {
                    implementation_version: "test".into(),
                    build_id: "test".into(),
                }),
                ..GuestResponse::ok()
            };
            let payload = serde_json::to_vec(&Message::new(response))?;
            stream.write_u32(payload.len() as u32).await?;
            stream.write_all(&payload).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn cancelled_acquisition_preserves_a_successful_retry() -> Result<()> {
    let directory = tempfile::tempdir_in("/tmp")?;
    let backend = lifecycle_backend(directory.path())?;
    let shared = &backend.shared;
    let mut request = FirecrackerRequest::from(test_request("cancelled-launch", 512));
    request.lifecycle.idle_ttl = Some(Duration::from_secs(600));
    let hash = sandbox_spec_hash(&request.spec);
    let id = machine_id(&request.sandbox_id, &hash);
    let launch = shared.lifecycle_locks.lock_machine(&id).await;
    let (record, claim) = shared
        .new_machine_record(&request, &id, &hash, None, None, Vec::new())
        .await?;
    let machine = machine_from_record(&shared.config, record);
    fs::create_dir_all(machine.vsock_path.parent().unwrap())?;
    fs::write(shared.pid_path(&id), std::process::id().to_string())?;
    *shared.stop_pid_override.lock().unwrap() = Some(directory.path().join("no-vmm"));
    let guest = spawn_readiness_guest(UnixListener::bind(&machine.vsock_path)?, 1);

    // Queue the retry behind the launch lock before cancellation schedules rollback.
    let mut first = Box::pin(backend.with_acquisition(async |guard| {
        guard.arm(&machine.record, claim, None);
        std::future::pending::<SandboxResult<()>>().await
    }));
    assert!(futures::poll!(&mut first).is_pending());
    let mut retry = Box::pin(backend.acquire_resolved(request));
    assert!(futures::poll!(&mut retry).is_pending());
    drop(first);
    drop(launch);

    let handle = tokio::time::timeout(Duration::from_secs(2), retry).await??;
    tokio::time::timeout(Duration::from_secs(2), guest).await???;
    let _after_rollback = shared.lifecycle_locks.lock_machine(&id).await;
    assert_eq!(handle.is_running().await?, Some(true));
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn cancelled_acquisition_retains_balloon_readiness_lock() -> Result<()> {
    let directory = tempfile::tempdir_in("/tmp")?;
    let mut backend = lifecycle_backend(directory.path())?;
    let shared = &mut backend.shared;
    Arc::get_mut(shared)
        .unwrap()
        .host_fingerprint
        .growth_capacity = Some(test_growth_capacity(1, 1024));
    let mut request = FirecrackerRequest::from(test_request("initial-balloon", 512));
    request.lifecycle.idle_ttl = Some(Duration::from_secs(600));
    let spec_hash = sandbox_spec_hash(&request.spec);
    let id = machine_id(&request.sandbox_id, &spec_hash);
    let (record, _) = shared
        .new_machine_record(&request, &id, &spec_hash, None, None, Vec::new())
        .await?;
    let machine = machine_from_record(&shared.config, record);
    fs::create_dir_all(machine.vsock_path.parent().unwrap())?;
    fs::write(shared.pid_path(&id), std::process::id().to_string())?;
    let guest = UnixListener::bind(&machine.vsock_path)?;
    let guest_peer = spawn_readiness_guest(guest, 4);
    let api = StdUnixListener::bind(jail_root(&shared.config, &id).join("run/firecracker.socket"))?;
    let (waiting, inflation_waiting) = tokio::sync::oneshot::channel();
    let (release, inflated) = tokio::sync::oneshot::channel();
    let api_peer = std::thread::spawn(move || {
        let mut waiting = Some(waiting);
        let mut inflated = Some(inflated);
        for index in 0..8 {
            let (mut stream, _) = api.accept()?;
            let (request, _) = read_api_request(&mut stream)?;
            let path = match index % 4 {
                0 => "PATCH /hotplug/memory ",
                1 => "GET /hotplug/memory ",
                2 => "PATCH /balloon ",
                _ => "GET /balloon/statistics ",
            };
            assert!(request.starts_with(path), "{request}");
            if index == 3 {
                waiting.take().unwrap().send(()).unwrap();
                inflated.take().unwrap().blocking_recv()?;
            }
            let body = match index % 4 {
                1 => r#"{"requested_size_mib":0,"plugged_size_mib":0}"#,
                3 => r#"{"target_pages":0,"actual_pages":0}"#,
                _ => "",
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes())?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let acquiring = {
        let backend = backend.clone();
        let request = request.clone();
        tokio::spawn(async move { backend.acquire_resolved(request).await })
    };
    tokio::time::timeout(Duration::from_secs(2), inflation_waiting).await??;
    acquiring.abort();
    assert!(matches!(acquiring.await, Err(error) if error.is_cancelled()));
    let mut ownership = Box::pin(backend.shared.lifecycle_locks.lock_machine(&id));
    assert!(futures::poll!(&mut ownership).is_pending());
    drop(ownership);
    let mut retry = Box::pin(backend.acquire_resolved(request));
    assert!(futures::poll!(&mut retry).is_pending());
    release.send(()).unwrap();
    let handle = tokio::time::timeout(Duration::from_secs(2), retry).await??;
    assert_eq!(
        handle.live_resource_grant().await?,
        SandboxResourceShape::new(1, 512)
    );
    guest_peer.await??;
    api_peer.join().unwrap()?;
    Ok(())
}

#[tokio::test]
async fn lease_renewal_does_not_wait_for_growth_or_recreate_deleted_leases() -> Result<()> {
    let directory = tempfile::tempdir()?;
    fs::create_dir(directory.path().join("leases"))?;
    let id = "fc-0123456789abcdef-01234567";
    let shared = test_shared(
        FirecrackerConfig {
            state_root: directory.path().into(),
            ..Default::default()
        },
        HashMap::from([(
            "lease".into(),
            WarmMachineEntry {
                machine_id: id.into(),
                spec_hash: "spec".into(),
                egress_proxy: None,
                networking: SandboxNetworkPolicy::Disabled,
                idle_ttl: Some(Duration::from_secs(60)),
                last_used_at: Instant::now(),
            },
        )]),
    )?;
    touch_machine_lease(directory.path(), id)?;
    let path = lease_path(directory.path(), id);
    let old = SystemTime::now() - Duration::from_secs(60);
    File::open(&path)?.set_modified(old)?;
    let _growth = shared.lifecycle_locks.lock_machine(id).await;
    tokio::time::timeout(
        Duration::from_secs(1),
        touch_machine(&shared, &shared.warm_machines, "lease", id),
    )
    .await??;
    assert!(fs::metadata(&path)?.modified()? > old);
    fs::remove_file(&path)?;
    touch_machine(&shared, &shared.warm_machines, "lease", id).await?;
    assert!(!path.exists());
    Ok(())
}

#[test]
fn api_deadline_covers_partial_response_progress() -> Result<()> {
    let root = tempfile::tempdir_in("/tmp")?;
    let path = root.path().join("api");
    let listener = StdUnixListener::bind(&path)?;
    let peer = std::thread::spawn(move || -> Result<()> {
        let (mut stream, _) = listener.accept()?;
        read_api_request(&mut stream)?;
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n")?;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(50));
            if let Err(error) = stream.write_all(b"x") {
                assert!(matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ));
                break;
            }
        }
        Ok(())
    });
    let started = Instant::now();
    assert!(
        firecracker_api_response(
            &path,
            "GET",
            "/balloon/statistics",
            &[],
            Duration::from_millis(250)
        )
        .is_err()
    );
    assert!(started.elapsed() < Duration::from_millis(900));
    peer.join().unwrap()?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn api_deadline_bounds_a_full_unix_socket_backlog() -> Result<()> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let root = tempfile::tempdir_in("/tmp")?;
    let path = root.path().join("api");
    let fd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    rustix::net::bind(&fd, &SocketAddrUnix::new(&path)?)?;
    rustix::net::listen(&fd, 0)?;
    let listener = StdUnixListener::from(fd);
    let queued = StdUnixStream::connect(&path)?;
    let peer = std::thread::spawn(move || -> Result<()> {
        std::thread::sleep(Duration::from_millis(1500));
        let (stream, _) = listener.accept()?;
        drop(stream);
        Ok(())
    });
    let started = Instant::now();
    assert!(
        firecracker_api_response(
            &path,
            "GET",
            "/balloon/statistics",
            &[],
            Duration::from_millis(250)
        )
        .is_err()
    );
    let elapsed = started.elapsed();
    drop(queued);
    peer.join().unwrap()?;
    assert!(
        elapsed < Duration::from_secs(1),
        "connect ignored the API deadline: {elapsed:?}"
    );
    Ok(())
}
