#![cfg(feature = "firecracker")]

use anyhow::Context;
use exoharness::{
    FirecrackerConfig, FirecrackerNetworkDevicePolicy, FirecrackerSandboxBackend,
    ManagedSandboxBackend, ManagedSandboxHandle, SandboxCommand, SandboxLifecycleConfig,
    SandboxNetworkPolicy, SandboxRequest, SandboxResourceShape, SandboxSpec, SnapshotKind,
};
use futures::io::{AsyncReadExt, AsyncWriteExt};
use std::time::Duration;

fn command(argv: &[&str]) -> SandboxCommand {
    SandboxCommand {
        argv: argv.iter().map(|arg| (*arg).into()).collect(),
        timeout: Some(Duration::from_secs(60)),
        env: Default::default(),
        cwd: None,
        display_argv: None,
    }
}

async fn assert_cpu_grant(
    handle: &dyn ManagedSandboxHandle,
    grant: SandboxResourceShape,
) -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct ProviderState {
        machine_id: String,
    }
    let state: ProviderState =
        serde_json::from_value(handle.provider_state().context("missing provider state")?)?;
    let binary = std::fs::canonicalize(std::env::var("EXO_FIRECRACKER_BINARY")?)?;
    let quota = std::path::Path::new("/sys/fs/cgroup")
        .join(binary.file_name().context("invalid Firecracker binary")?)
        .join(state.machine_id)
        .join("cpu.max");
    assert_eq!(
        std::fs::read_to_string(quota)?.trim(),
        format!("{} 100000", grant.cpu_millis() * 100)
    );
    let count = grant.vcpu_count;
    let output = handle
        .exec(&command(&[
            "python3",
            "-c",
            "import os; print(os.cpu_count()); print(len(os.sched_getaffinity(0)))",
        ]))
        .await?;
    anyhow::ensure!(
        output.ok && output.stdout == format!("{count}\n{count}\n"),
        "guest CPU count does not match the grant: {output:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires root, KVM, TMPDIR on XFS, and the Firecracker host artifact bundle"]
async fn firecracker_memory_growth_retries_and_restores() -> anyhow::Result<()> {
    let root = tempfile::TempDir::new()?;
    let backend = FirecrackerSandboxBackend::new(FirecrackerConfig {
        state_root: root.path().join("state"),
        firecracker_bin: std::env::var("EXO_FIRECRACKER_BINARY")?.into(),
        jailer_bin: std::env::var("EXO_FIRECRACKER_JAILER")?.into(),
        image_size_gib: 1,
        workspace_size_gib: 1,
        network_device_policy: FirecrackerNetworkDevicePolicy::AllSandboxes,
        allow_guest_root: false,
        live_resource_growth: true,
        allowed_registries: vec!["docker.io".into()],
        ..Default::default()
    })
    .await?;
    let mut request = SandboxRequest {
        policy: SandboxNetworkPolicy::Disabled.into(),
        sandbox_id: "resource-growth".into(),
        scope: exoharness::ResourceScope::Global,
        provider_state: None,
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(300)),
        },
        spec: SandboxSpec {
            image: "docker.io/library/python:3.14-alpine".into(),
            resources: SandboxResourceShape::new_with_cpu_millis(500, 512),
            default_workdir: "/workspace".into(),
            tcp_ports: vec![],
            mounts: vec![],
            durable_file_systems: vec![],
        },
    };
    let result = async {
        let mut handle = backend.acquire(request.clone()).await?;
        let initial = request.spec.resources.unwrap();
        assert_cpu_grant(handle.as_ref(), initial).await?;
        assert_eq!(
            backend
                .host_resource_reservation(initial, None)?
                .cpu_millis(),
            500
        );
        let mut process = handle
            .start_process(&command(&[
                "/bin/sh",
                "-ec",
                "printf ready; read line; printf '%s' \"$line\"",
            ]))
            .await?;
        let mut ready = [0; 5];
        process.stdout.read_exact(&mut ready).await?;
        assert_eq!(&ready, b"ready");
        let whole_core = SandboxResourceShape::new(1, 512).unwrap();
        assert!(matches!(handle.expand_resources(whole_core).await?,
            exoharness::SandboxResourceUpdate::Applied { grant } if grant == whole_core));
        assert_cpu_grant(handle.as_ref(), whole_core).await?;
        assert!(handle.expand_resources(initial).await.is_err());

        let expanded = SandboxResourceShape::new_with_cpu_millis(1500, 1024).unwrap();
        let expanded_reservation = backend.host_resource_reservation(expanded, None)?;
        assert!(
            expanded_reservation.memory_mib
                > backend
                    .host_resource_reservation(request.spec.resources.unwrap(), None)?
                    .memory_mib
        );
        for _ in 0..2 {
            assert!(matches!(handle.expand_resources(expanded).await?,
                exoharness::SandboxResourceUpdate::Applied { grant } if grant == expanded));
        }
        assert!(
            handle
                .expand_resources(request.spec.resources.unwrap())
                .await
                .is_err()
        );
        assert_eq!(handle.live_resource_grant().await?, Some(expanded));
        assert_cpu_grant(handle.as_ref(), expanded).await?;
        process.stdin.write_all(b"retained\n").await?;
        process.stdin.close().await?;
        let mut retained = String::new();
        process.stdout.read_to_string(&mut retained).await?;
        assert_eq!(retained, "retained");
        assert_eq!(process.wait.await?, 0);
        let output = handle
            .exec(&command(&[
                "python3",
                "-c",
                r#"
import mmap
from pathlib import Path
m = mmap.mmap(-1, 768 * 1024**2, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
for p in range(0, len(m), 4096):
    m[p] = 173
assert all(m[p] == 173 for p in range(0, len(m), 4096))
Path('/tmp/growth-proof').write_text('root')
Path('/workspace/growth-proof').write_text('workspace')
print('verified-768-MiB')
"#,
            ]))
            .await?;
        anyhow::ensure!(
            output.ok && output.stdout.trim() == "verified-768-MiB",
            "expanded memory was not writable: {output:?}"
        );
        let mut snapshots = Vec::new();
        for kind in [SnapshotKind::Filesystem, SnapshotKind::Full] {
            let snapshot = if kind == SnapshotKind::Full {
                let snapshot = handle.snapshot_template(kind).await?;
                backend.terminate(request.clone()).await?;
                snapshot
            } else {
                backend.suspend(request.clone(), kind).await?
            };
            assert_eq!(
                backend
                    .host_resource_reservation(request.spec.resources.unwrap(), Some(&snapshot))?,
                expanded_reservation,
                "{kind:?} restore must reserve the saved grant before boot"
            );
            handle = backend
                .acquire_from_snapshot(request.clone(), snapshot.clone())
                .await?;
            assert_eq!(handle.live_resource_grant().await?, Some(expanded));
            assert_cpu_grant(handle.as_ref(), expanded).await?;
            let output = handle
                .exec(&command(&[
                    "/bin/sh",
                    "-ec",
                    "cat /tmp/growth-proof /workspace/growth-proof",
                ]))
                .await?;
            anyhow::ensure!(
                output.ok && output.stdout == "rootworkspace",
                "{kind:?} restore lost files: {output:?}"
            );
            request.provider_state = handle.provider_state();
            request.spec.image = handle.effective_image().context("missing restored image")?;
            snapshots.push(snapshot);
        }
        handle.stop().await?;
        for snapshot in snapshots {
            backend.delete_snapshot(snapshot).await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let cleanup = backend.terminate(request).await;
    result?;
    cleanup?;
    Ok(())
}
