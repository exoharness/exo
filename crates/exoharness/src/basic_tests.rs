#[cfg(feature = "firecracker")]
use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::bail;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, Cursor};
use lingua::Message;
use lingua::universal::{AssistantContent, UserContent};
use serde_json::Value;
use tempfile::TempDir;
use tokio::fs;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::time::{sleep, timeout};

use crate::test_support::{local_test_config, local_test_config_with_daytona};
use crate::{
    Artifact, ArtifactVersion, BasicExoHarness, BeginTurnRequest, Binding, BoxAsyncRead,
    BoxAsyncWrite, CloseSandboxProcessInputRequest, CreateSandboxRequest, DurableFileSystem,
    EventData, EventKind, EventQuery, EventQueryDirection, ExoHarness, FileSystemMountMode,
    ManagedSandboxBackend, ManagedSandboxHandle, NewAgentRequest, NewConversationRequest,
    PutSecretRequest, ResourceScope, RestoreSandboxRequest, RunInSandboxRequest, SandboxAttachment,
    SandboxBackendRegistration, SandboxCommand, SandboxCommandOutput, SandboxLifecycleConfig,
    SandboxNetworkPolicy, SandboxProcessEvent, SandboxProcessEventQuery, SandboxProcessParts,
    SandboxProcessStatus, SandboxProcessStdin, SandboxProvider, SandboxProviderConfig,
    SandboxRequest, SandboxResult, SandboxSpec, Secret, SnapshotFormat, SnapshotPayload,
    StartSandboxProcessRequest, StartSandboxRequest, Uuid7, WaitSandboxProcessRequest,
    WriteArtifactRequest, WriteSandboxProcessInputRequest,
};

const DEFAULT_DURABLE_CONTRACT_MOUNT_PATH: &str = "/home/exo/workspace";

#[tokio::test]
async fn slow_watch_replays_batch_cursor_and_lagged_appends_without_loss() -> crate::Result<()> {
    use futures::StreamExt;
    use std::ops::Bound;
    let harness = BasicExoHarness::in_memory(local_test_config("unused-watch-test")).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "watch".into(),
            name: "Watch".into(),
            vaults: vec![],
        })
        .await?;
    let thread = agent.new_conversation(Default::default()).await?;
    let first = thread
        .add_events(crate::AddEventsRequest {
            session_id: None,
            turn_id: None,
            data: (0..32)
                .map(|i| EventData::Error {
                    message: i.to_string(),
                    metadata: None,
                })
                .collect(),
        })
        .await?;
    let mut watch = thread
        .watch_events(Bound::Excluded(first.event_ids[15]))
        .await?;
    let mut expected = first.event_ids[16..].to_vec();
    // Exceed the live buffer before reading: lagged observers must replay all
    // persisted events without dropping or duplicating any batch.
    for i in 32..128 {
        let added = thread
            .add_events(crate::AddEventsRequest {
                session_id: None,
                turn_id: None,
                data: vec![EventData::Error {
                    message: i.to_string(),
                    metadata: None,
                }],
            })
            .await?;
        expected.extend(added.event_ids);
    }
    for id in expected {
        assert_eq!(
            timeout(Duration::from_secs(5), watch.next())
                .await?
                .expect("event")?
                .id,
            id
        );
    }
    let added = thread
        .add_events(crate::AddEventsRequest {
            session_id: None,
            turn_id: None,
            data: vec![EventData::Error {
                message: "last".into(),
                metadata: None,
            }],
        })
        .await?;
    assert_eq!(
        timeout(Duration::from_secs(5), watch.next())
            .await?
            .expect("event")?
            .id,
        added.latest_event_id
    );
    Ok(())
}

#[tokio::test]
async fn in_memory_state_does_not_create_files_or_survive_reopening() -> crate::Result<()> {
    let temp = TempDir::new()?;
    let root = temp.path().join("unused");
    let harness = BasicExoHarness::in_memory(local_test_config(&root)).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "temporary".to_string(),
            name: "Temporary".to_string(),
        })
        .await?;
    let thread = agent
        .new_conversation(NewConversationRequest::default())
        .await?;
    let turn = thread
        .begin_turn(BeginTurnRequest {
            turn: crate::test_support::new_test_turn_record(),
            new_session: true,
            input: vec![user_message("remember this")],
            initial_events: Vec::new(),
        })
        .await?;
    turn.write_artifact(WriteArtifactRequest {
        path: "report.md".to_string(),
        contents: b"temporary report".to_vec(),
    })
    .await?;
    turn.finish().await?;
    assert!(!thread.get_events(None).await?.events.is_empty());
    assert_eq!(thread.list_artifacts().await?.len(), 1);
    assert!(!root.exists());
    let reopened = BasicExoHarness::in_memory(local_test_config(&root)).await?;
    assert!(reopened.get_agent(&agent.record().id).await?.is_none());
    assert!(reopened.list_agents().await?.is_empty());
    assert!(!root.exists());
    Ok(())
}

#[cfg(feature = "aws-agentcore")]
const DEFAULT_AGENTCORE_DURABLE_CONTRACT_MOUNT_PATH: &str = "/mnt/workspace";

#[test]
fn sandbox_backend_registration_uses_backend_locality() {
    assert!(SandboxBackendRegistration::apple_container().is_local());
    assert!(SandboxBackendRegistration::docker().is_local());
    assert_eq!(
        SandboxBackendRegistration::firecracker(Default::default()).is_local(),
        cfg!(all(
            any(target_os = "linux", target_os = "macos"),
            feature = "firecracker"
        ))
    );
    assert!(SandboxBackendRegistration::local_process().is_local());
    assert!(!SandboxBackendRegistration::daytona(crate::DaytonaBackendSpec::default()).is_local());
}

#[test]
fn sandbox_backend_registration_resolves_builtin_providers() {
    for provider in [
        SandboxProvider::AppleContainer,
        SandboxProvider::AwsAgentCore,
        SandboxProvider::Daytona,
        SandboxProvider::Docker,
        SandboxProvider::E2b,
        SandboxProvider::Firecracker,
        SandboxProvider::LocalProcess,
        SandboxProvider::Sprites,
        SandboxProvider::Vercel,
    ] {
        let registration =
            SandboxBackendRegistration::from_builtin_provider(provider.clone()).unwrap();
        assert_eq!(registration.provider(), provider);
    }

    assert!(
        SandboxBackendRegistration::from_builtin_provider(SandboxProvider::from_static("custom"))
            .is_err()
    );
}

#[tokio::test]
async fn unsupported_backend_fork_is_an_error() {
    let backend = TestProviderStateBackend::new(Value::Null);
    let source = provider_contract_request("test", "fork-source", "test-image".to_string(), "/");
    let target = provider_contract_request("test", "fork-target", "test-image".to_string(), "/");

    let error = match backend.fork_sandbox(source, target).await {
        Ok(_) => panic!("unsupported fork unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("does not support forking"));
    assert!(backend.requests.lock().await.is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn test_basic_coordinator() -> crate::Result<()> {
    use crate::turn_coordinator::{TurnThread, contract_tests};

    let tempdir = TempDir::new()?;
    let harness = BasicExoHarness::new(local_test_config(tempdir.path())).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "queue-contracts".into(),
            name: "Queue contracts".into(),
        })
        .await?;
    let thread = agent.new_thread(crate::NewThreadRequest::default()).await?;
    contract_tests::test_turn_coordinator(
        harness.turn_coordinator(),
        TurnThread {
            agent_id: agent.record().id,
            thread_id: thread.record().id,
        },
        42,
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_supports_agent_and_conversation_crud() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness: std::sync::Arc<dyn ExoHarness> = std::sync::Arc::new(
        BasicExoHarness::new(local_test_config(tempdir.path()))
            .await
            .expect("harness should initialize"),
    );
    crate::contract_tests::supports_agent_and_conversation_crud(harness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_supports_thread_and_conversation_apis() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness: std::sync::Arc<dyn ExoHarness> = std::sync::Arc::new(
        BasicExoHarness::new(local_test_config(tempdir.path()))
            .await
            .expect("harness should initialize"),
    );
    crate::contract_tests::supports_thread_api_and_conversation_compatibility(harness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_lists_conversations_recent_first_and_paginates() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness: std::sync::Arc<dyn ExoHarness> = std::sync::Arc::new(
        BasicExoHarness::new(local_test_config(tempdir.path()))
            .await
            .expect("harness should initialize"),
    );
    crate::contract_tests::list_conversations_returns_recent_first_and_paginates(harness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_contract_begin_turn_tracks_events_through_finish() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness: std::sync::Arc<dyn ExoHarness> = std::sync::Arc::new(
        BasicExoHarness::new(local_test_config(tempdir.path()))
            .await
            .expect("harness should initialize"),
    );
    crate::contract_tests::begin_turn_tracks_events_through_finish(harness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_contract_turn_events_continue_after_artifact_writes() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness: std::sync::Arc<dyn ExoHarness> = std::sync::Arc::new(
        BasicExoHarness::new(local_test_config(tempdir.path()))
            .await
            .expect("harness should initialize"),
    );
    crate::contract_tests::turn_events_continue_after_artifact_writes(harness).await;
}

#[tokio::test(flavor = "current_thread")]
async fn local_process_sandbox_contract_start_process_stdio_and_env() {
    let tempdir = TempDir::new().expect("tempdir");
    let handle = local_process_contract_handle(&tempdir, "stdio-and-env").await;
    crate::contract_tests::sandbox_handle_start_process_supports_interactive_stdio_and_env(handle)
        .await
        .expect("sandbox start_process contract");
}

#[tokio::test(flavor = "current_thread")]
async fn local_process_sandbox_contract_start_process_long_running_protocol() {
    let tempdir = TempDir::new().expect("tempdir");
    let handle = local_process_contract_handle(&tempdir, "long-running-protocol").await;
    crate::contract_tests::sandbox_handle_start_process_supports_long_running_request_response_protocol(
        handle,
    )
    .await
    .expect("sandbox long-running protocol contract");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_sandbox_contract_start_process_stdio_and_env() {
    let handle = firecracker_contract_handle("stdio-and-env").await;
    crate::contract_tests::sandbox_handle_start_process_supports_interactive_stdio_and_env(
        Arc::clone(&handle),
    )
    .await
    .expect("Firecracker sandbox start_process contract");
    assert!(handle.supports_tcp());
    let mut server = handle
        .start_process(&SandboxCommand {
            argv: vec![
                "/usr/bin/python3".to_string(),
                "-u".to_string(),
                "-c".to_string(),
                "import socket; server = socket.create_server(('0.0.0.0', 18080)); print('ready', flush=True); client, _ = server.accept(); client.sendall(client.recv(4))".to_string(),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("start Firecracker TCP echo server");
    let mut ready = [0; 6];
    server
        .stdout
        .read_exact(&mut ready)
        .await
        .expect("wait for Firecracker TCP echo server");
    assert_eq!(&ready, b"ready\n");
    let mut stream = handle
        .connect_tcp(18080)
        .await
        .expect("connect to Firecracker TCP echo server")
        .expect("Firecracker TCP support disappeared");
    tokio::io::AsyncWriteExt::write_all(&mut stream, b"ping")
        .await
        .expect("write Firecracker TCP payload");
    let mut echoed = [0; 4];
    tokio::io::AsyncReadExt::read_exact(&mut stream, &mut echoed)
        .await
        .expect("read Firecracker TCP payload");
    assert_eq!(&echoed, b"ping");
    assert_eq!(server.wait.await.expect("wait for TCP echo server"), 0);
    let status = handle
        .exec(&SandboxCommand {
            argv: vec!["/bin/cat".to_string(), "/proc/self/status".to_string()],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("read Firecracker workload process status");
    assert!(status.ok, "{}{}", status.stdout, status.stderr);
    assert!(status.stdout.contains("Uid:\t10001\t10001\t10001\t10001"));
    assert!(status.stdout.contains("Gid:\t10001\t10001\t10001\t10001"));
    assert!(status.stdout.contains("NoNewPrivs:\t1"));
    handle
        .stop()
        .await
        .expect("stop Firecracker sandbox after status checks");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_sandbox_contract_start_process_long_running_protocol() {
    let handle = firecracker_contract_handle("long-running-protocol").await;
    crate::contract_tests::sandbox_handle_start_process_supports_long_running_request_response_protocol(
        handle,
    )
    .await
    .expect("Firecracker sandbox long-running protocol contract");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_fork_captures_current_source_state() {
    let config = firecracker_test_config();
    let backend = crate::sandbox_provider::firecracker_backend_for_test(config)
        .await
        .expect("Firecracker backend");
    let image = env_or("FIRECRACKER_IMAGE", &crate::default_firecracker_image());
    let source_request =
        provider_contract_request("firecracker", "point-in-time-source", image.clone(), "/tmp");
    let source = backend
        .acquire(source_request.clone())
        .await
        .expect("acquire fork source");

    for (sample, expected) in ["first", "second"].into_iter().enumerate() {
        let write = source
            .exec(&SandboxCommand {
                argv: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    format!("printf %s {expected} > /tmp/exo-fork-state"),
                ],
                env: HashMap::new(),
                display_argv: None,
                cwd: Some("/".to_string()),
                timeout: Some(Duration::from_secs(10)),
            })
            .await
            .expect("mutate fork source");
        assert!(write.ok, "{}{}", write.stdout, write.stderr);

        let target_request = provider_contract_request(
            "firecracker",
            &format!("point-in-time-target-{sample}"),
            image.clone(),
            "/tmp",
        );
        let target = backend
            .fork_sandbox(source_request.clone(), target_request.clone())
            .await
            .expect("fork current source state");
        let read = target
            .exec(&SandboxCommand {
                argv: vec!["/bin/cat".to_string(), "/tmp/exo-fork-state".to_string()],
                env: HashMap::new(),
                display_argv: None,
                cwd: Some("/".to_string()),
                timeout: Some(Duration::from_secs(10)),
            })
            .await
            .expect("read forked state");
        assert!(read.ok, "{}{}", read.stdout, read.stderr);
        assert_eq!(read.stdout, expected);
        backend
            .terminate(target_request)
            .await
            .expect("terminate fork target");
    }

    backend
        .terminate(source_request)
        .await
        .expect("terminate fork source");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_snapshot_restores_multiple_independent_targets() {
    let config = firecracker_test_config();
    let backend = crate::sandbox_provider::firecracker_backend_for_test(config)
        .await
        .expect("Firecracker backend");
    let image = env_or("FIRECRACKER_IMAGE", &crate::default_firecracker_image());
    let source_request =
        provider_contract_request("firecracker", "snapshot-source", image.clone(), "/tmp");
    let source = backend
        .acquire(source_request.clone())
        .await
        .expect("acquire snapshot source");
    let write = source
        .exec(&SandboxCommand {
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf %s captured > /tmp/exo-snapshot-state".to_string(),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("write snapshot source state");
    assert!(write.ok, "{}{}", write.stdout, write.stderr);
    let snapshot = source
        .snapshot(crate::SnapshotKind::Full)
        .await
        .expect("snapshot source");

    let mutate = source
        .exec(&SandboxCommand {
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf %s mutated > /tmp/exo-snapshot-state".to_string(),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("mutate source after snapshot");
    assert!(mutate.ok, "{}{}", mutate.stdout, mutate.stderr);

    for target in ["snapshot-target-1", "snapshot-target-2"] {
        let target_request =
            provider_contract_request("firecracker", target, image.clone(), "/tmp");
        let restored = backend
            .acquire_from_snapshot(target_request.clone(), snapshot.clone())
            .await
            .expect("restore snapshot target");
        let read = restored
            .exec(&SandboxCommand {
                argv: vec![
                    "/bin/cat".to_string(),
                    "/tmp/exo-snapshot-state".to_string(),
                ],
                env: HashMap::new(),
                display_argv: None,
                cwd: Some("/".to_string()),
                timeout: Some(Duration::from_secs(10)),
            })
            .await
            .expect("read restored snapshot state");
        assert!(read.ok, "{}{}", read.stdout, read.stderr);
        assert_eq!(read.stdout, "captured");
        backend
            .terminate(target_request)
            .await
            .expect("terminate restored target");
    }

    backend
        .terminate(source_request)
        .await
        .expect("terminate snapshot source");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_adopts_running_machine_after_backend_restart() {
    let config = firecracker_test_config();
    let mut request = provider_contract_request(
        "firecracker",
        "backend-restart",
        env_or("FIRECRACKER_IMAGE", &crate::default_firecracker_image()),
        "/tmp",
    );
    let token = format!("exo-reattach-{}", Uuid7::now());

    let backend = crate::sandbox_provider::firecracker_backend_for_test(config.clone())
        .await
        .expect("first Firecracker backend");
    let machine = backend
        .acquire(request.clone())
        .await
        .expect("acquire Firecracker machine");
    let launch = machine
        .exec(&SandboxCommand {
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!(
                    "/usr/bin/python3 -c 'import time; time.sleep(300)' {token} >/dev/null 2>&1 & echo $!"
                ),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("start process that must survive controller restart");
    assert!(launch.ok, "{}{}", launch.stdout, launch.stderr);
    let pid = launch
        .stdout
        .trim()
        .parse::<u32>()
        .expect("guest process pid");
    request.provider_state = machine.provider_state();
    drop(machine);
    drop(backend);

    // On macOS the first Lima bridge exits asynchronously after its final
    // client is dropped. A new CLI process naturally incurs this delay too.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let backend = crate::sandbox_provider::firecracker_backend_for_test(config)
        .await
        .expect("replacement Firecracker backend");
    let machine = backend
        .acquire(request.clone())
        .await
        .expect("adopt running Firecracker machine");
    let probe = machine
        .exec(&SandboxCommand {
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!("tr '\\0' '\\n' </proc/{pid}/cmdline | grep -Fx -- {token}"),
            ],
            env: HashMap::new(),
            display_argv: None,
            cwd: Some("/".to_string()),
            timeout: Some(Duration::from_secs(10)),
        })
        .await
        .expect("probe process after controller restart");
    assert!(probe.ok, "{}{}", probe.stdout, probe.stderr);
    backend
        .terminate(request)
        .await
        .expect("terminate adopted Firecracker machine");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_sandbox_contract_durable_file_system_survives_stop_and_reacquire() {
    crate::contract_tests::sandbox_backend_durable_file_system_survives_stop_and_reacquire(
        firecracker_contract_backend().await,
        firecracker_durable_contract_request("durable-file-system"),
    )
    .await
    .expect("Firecracker sandbox durable filesystem contract");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_sandbox_contract_workdir_survives_stop_and_reacquire() {
    crate::contract_tests::sandbox_backend_workdir_survives_stop_and_reacquire(
        firecracker_contract_backend().await,
        firecracker_durable_contract_request("workdir"),
    )
    .await
    .expect("Firecracker sandbox workdir contract");
}

#[tokio::test(flavor = "current_thread")]
#[cfg(feature = "firecracker")]
#[ignore = "uses a real Firecracker sandbox; requires Linux KVM or nested virtualization through Lima on macOS"]
async fn firecracker_sandbox_contract_long_running_process_and_workdir_survive_stop_and_reacquire()
{
    crate::contract_tests::sandbox_backend_long_running_process_and_workdir_survive_stop_and_reacquire(
        firecracker_contract_backend().await,
        firecracker_durable_contract_request("long-running-process-and-workdir"),
    )
    .await
    .expect("Firecracker sandbox long-running process and workdir contract");
}

const DOCKER_NODE_IMAGE: &str = "docker.io/library/node:22-slim";

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Docker sandbox whose image provides node; run this test explicitly"]
async fn docker_sandbox_contract_connect_tcp_round_trip() {
    let backend: Arc<dyn ManagedSandboxBackend> =
        Arc::new(crate::CliContainerSandboxBackend::docker());
    let handle = backend
        .acquire(provider_contract_request(
            "docker",
            "connect-tcp",
            env_or("DOCKER_NODE_IMAGE", DOCKER_NODE_IMAGE),
            "/tmp",
        ))
        .await
        .expect("acquire Docker sandbox");
    crate::contract_tests::sandbox_handle_connect_tcp_round_trip(handle)
        .await
        .expect("Docker connect_tcp contract");
}

#[tokio::test(flavor = "current_thread")]
async fn local_process_sandbox_reaches_loopback_websockets() {
    use anyhow::Context as _;
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind echo listener");
    let port = listener.local_addr().expect("listener address").port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut socket = tokio_tungstenite::accept_async(stream).await?;
        let message = socket.next().await.context("client message")??;
        socket.send(message).await?;
        Ok::<_, anyhow::Error>(())
    });
    let tempdir = TempDir::new().expect("tempdir");
    let backend: Arc<dyn ManagedSandboxBackend> =
        Arc::new(crate::LocalProcessSandboxBackend::new());
    let handle = backend
        .acquire(provider_contract_request(
            "local-process",
            "loopback-websocket",
            "local-process".to_string(),
            &tempdir.path().display().to_string(),
        ))
        .await
        .expect("acquire local process sandbox");
    assert!(handle.supports_tcp());
    let mut socket = handle
        .connect_websocket(port, "/echo")
        .await
        .expect("connect websocket")
        .expect("local process sandboxes reach loopback ports");
    socket
        .send(WsMessage::Text("ping".into()))
        .await
        .expect("send ping");
    let echoed = timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("echo before timeout")
        .expect("echo message")
        .expect("echo frame");
    assert_eq!(echoed, WsMessage::Text("ping".into()));
    server.await.expect("server task").expect("server echo");
}

#[tokio::test(flavor = "current_thread")]
async fn local_process_sandbox_contract_connect_tcp_round_trip() {
    if tokio::process::Command::new("node")
        .arg("--version")
        .output()
        .await
        .is_err()
    {
        return;
    }
    let tempdir = TempDir::new().expect("tempdir");
    let backend: Arc<dyn ManagedSandboxBackend> =
        Arc::new(crate::LocalProcessSandboxBackend::new());
    let handle = backend
        .acquire(provider_contract_request(
            "local-process",
            "connect-tcp",
            "local-process".to_string(),
            &tempdir.path().display().to_string(),
        ))
        .await
        .expect("acquire local process sandbox");
    crate::contract_tests::sandbox_handle_connect_tcp_round_trip(handle)
        .await
        .expect("local process connect_tcp contract");
}

#[tokio::test(flavor = "current_thread")]
async fn local_process_sandbox_rejects_durable_file_systems() {
    let tempdir = TempDir::new().expect("tempdir");
    let backend: Arc<dyn ManagedSandboxBackend> =
        Arc::new(crate::LocalProcessSandboxBackend::new());
    let result = backend
        .acquire(durable_provider_contract_request(
            "local-process",
            "durable-file-system",
            "local-process".to_string(),
            &tempdir.path().display().to_string(),
        ))
        .await;
    match result {
        Ok(handle) => panic!(
            "local-process unexpectedly acquired durable filesystem sandbox {}",
            handle.id()
        ),
        Err(error) => assert!(
            error
                .to_string()
                .contains("does not support durable file systems")
        ),
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Daytona sandbox; source sandbox-vars.sh and run this test explicitly"]
async fn daytona_sandbox_contract_start_process_stdio_and_env() {
    let Some(handle) = daytona_contract_handle("stdio-and-env").await else {
        return;
    };
    crate::contract_tests::sandbox_handle_start_process_supports_interactive_stdio_and_env(handle)
        .await
        .expect("Daytona sandbox start_process contract");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Daytona sandbox; source sandbox-vars.sh and run this test explicitly"]
async fn daytona_sandbox_contract_start_process_long_running_protocol() {
    let Some(handle) = daytona_contract_handle("long-running-protocol").await else {
        return;
    };
    crate::contract_tests::sandbox_handle_start_process_supports_long_running_request_response_protocol(
        handle,
    )
    .await
    .expect("Daytona sandbox long-running protocol contract");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Vercel sandbox; source sandbox-vars.sh and run this test explicitly"]
async fn vercel_sandbox_contract_start_process_stdio_and_env() {
    let Some(handle) = vercel_contract_handle("stdio-and-env").await else {
        return;
    };
    crate::contract_tests::sandbox_handle_start_process_supports_interactive_stdio_and_env(handle)
        .await
        .expect("Vercel sandbox start_process contract");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Vercel sandbox; source sandbox-vars.sh and run this test explicitly"]
async fn vercel_sandbox_contract_start_process_long_running_protocol() {
    let Some(handle) = vercel_contract_handle("long-running-protocol").await else {
        return;
    };
    crate::contract_tests::sandbox_handle_start_process_supports_long_running_request_response_protocol(
        handle,
    )
    .await
    .expect("Vercel sandbox long-running protocol contract");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Docker sandbox; run this test explicitly"]
async fn docker_sandbox_contract_durable_file_system_survives_stop_and_reacquire() {
    let tempdir = TempDir::new().expect("tempdir");
    let backend: Arc<dyn ManagedSandboxBackend> = Arc::new(
        crate::CliContainerSandboxBackend::docker()
            .with_durable_file_system_root(tempdir.path().join("durable-filesystems")),
    );
    let mount_path = durable_contract_mount_path();
    crate::contract_tests::sandbox_backend_durable_file_system_survives_stop_and_reacquire(
        backend,
        durable_provider_contract_request(
            "docker",
            "durable-file-system",
            env_or("DOCKER_IMAGE", &crate::default_docker_image()),
            &mount_path,
        ),
    )
    .await
    .expect("Docker sandbox durable filesystem contract");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real Apple container sandbox; run this test explicitly"]
async fn apple_container_sandbox_contract_durable_file_system_survives_stop_and_reacquire() {
    let tempdir = TempDir::new().expect("tempdir");
    let backend: Arc<dyn ManagedSandboxBackend> = Arc::new(
        crate::CliContainerSandboxBackend::apple_container()
            .with_durable_file_system_root(tempdir.path().join("durable-filesystems")),
    );
    let mount_path = durable_contract_mount_path();
    crate::contract_tests::sandbox_backend_durable_file_system_survives_stop_and_reacquire(
        backend,
        durable_provider_contract_request(
            "apple-container",
            "durable-file-system",
            env_or("APPLE_CONTAINER_IMAGE", &crate::default_docker_image()),
            &mount_path,
        ),
    )
    .await
    .expect("Apple container sandbox durable filesystem contract");
}

#[cfg(feature = "aws-agentcore")]
#[tokio::test(flavor = "current_thread")]
#[ignore = "uses a real AgentCore runtime configured with managed session storage at EXO_AGENTCORE_DURABLE_CONTRACT_MOUNT_PATH or /mnt/workspace; run this test explicitly"]
async fn aws_agentcore_sandbox_contract_durable_file_system_survives_stop_and_reacquire() {
    let Some(backend) = aws_agentcore_contract_backend().await else {
        return;
    };
    let mount_path = agentcore_durable_contract_mount_path();
    crate::contract_tests::sandbox_backend_durable_file_system_survives_stop_and_reacquire(
        backend,
        durable_provider_contract_request(
            "aws-agentcore",
            "durable-file-system",
            env_or("AGENTCORE_IMAGE", &crate::default_aws_agentcore_image()),
            &mount_path,
        ),
    )
    .await
    .expect("AgentCore sandbox durable filesystem contract");
}

async fn local_process_contract_handle(
    tempdir: &TempDir,
    sandbox_id: &str,
) -> Arc<dyn ManagedSandboxHandle> {
    let backend: Arc<dyn ManagedSandboxBackend> =
        Arc::new(crate::LocalProcessSandboxBackend::new());
    backend
        .acquire(SandboxRequest {
            policy: SandboxNetworkPolicy::Unrestricted.into(),
            sandbox_id: sandbox_id.to_string(),
            scope: ResourceScope::Thread {
                agent_id: crate::Uuid7::now(),
                thread_id: Uuid7::now(),
            },
            spec: SandboxSpec {
                tcp_ports: vec![],
                image: "local-process".to_string(),
                resources: Default::default(),
                mounts: Vec::new(),
                durable_file_systems: Vec::new(),
                default_workdir: tempdir.path().display().to_string(),
            },
            lifecycle: SandboxLifecycleConfig::default(),
            provider_state: None,
        })
        .await
        .expect("acquire sandbox")
}

#[cfg(feature = "firecracker")]
async fn firecracker_contract_backend() -> Arc<dyn ManagedSandboxBackend> {
    drop(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init(),
    );
    crate::sandbox_provider::firecracker_backend_for_test(firecracker_test_config())
        .await
        .expect("Firecracker backend from environment")
}

#[cfg(feature = "firecracker")]
fn firecracker_test_config() -> crate::FirecrackerConfig {
    let mut config = crate::FirecrackerConfig::default();
    if let Some(image) = nonempty_env("FIRECRACKER_IMAGE") {
        config.allowed_local_images.push(image.into());
    }
    config
}

#[cfg(feature = "firecracker")]
async fn firecracker_contract_handle(contract: &str) -> Arc<dyn ManagedSandboxHandle> {
    firecracker_contract_backend()
        .await
        .acquire(provider_contract_request(
            "firecracker",
            contract,
            env_or("FIRECRACKER_IMAGE", &crate::default_firecracker_image()),
            "/",
        ))
        .await
        .expect("acquire Firecracker sandbox")
}

#[cfg(feature = "firecracker")]
fn firecracker_durable_contract_request(contract: &str) -> SandboxRequest {
    let mount_path = durable_contract_mount_path();
    durable_provider_contract_request(
        "firecracker",
        contract,
        env_or("FIRECRACKER_IMAGE", &crate::default_firecracker_image()),
        &mount_path,
    )
}

async fn daytona_contract_handle(contract: &str) -> Option<Arc<dyn ManagedSandboxHandle>> {
    let Some(api_key) = nonempty_env("DAYTONA_API_KEY") else {
        eprintln!("skipping real Daytona sandbox contract: DAYTONA_API_KEY is not set");
        return None;
    };
    let backend: Arc<dyn ManagedSandboxBackend> = Arc::new(
        crate::DaytonaSandboxBackend::new(crate::DaytonaConfig {
            api_key,
            api_url: env_or("DAYTONA_API_URL", crate::DEFAULT_DAYTONA_API_URL),
            toolbox_url: env_or("DAYTONA_TOOLBOX_URL", crate::DEFAULT_DAYTONA_TOOLBOX_URL),
            target: nonempty_env("DAYTONA_TARGET"),
            organization_id: nonempty_env("DAYTONA_ORGANIZATION_ID"),
        })
        .expect("DaytonaSandboxBackend::new"),
    );
    Some(
        backend
            .acquire(provider_contract_request(
                "daytona",
                contract,
                env_or("DAYTONA_IMAGE", &crate::default_daytona_image()),
                "/",
            ))
            .await
            .expect("acquire Daytona sandbox"),
    )
}

async fn vercel_contract_handle(contract: &str) -> Option<Arc<dyn ManagedSandboxHandle>> {
    let Some(api_token) = nonempty_env("VERCEL_API_TOKEN").or_else(|| nonempty_env("VERCEL_TOKEN"))
    else {
        eprintln!(
            "skipping real Vercel sandbox contract: VERCEL_API_TOKEN or VERCEL_TOKEN is not set"
        );
        return None;
    };
    let Some(team_id) = nonempty_env("VERCEL_TEAM_ID") else {
        eprintln!("skipping real Vercel sandbox contract: VERCEL_TEAM_ID is not set");
        return None;
    };
    let Some(project_id) = nonempty_env("VERCEL_PROJECT_ID") else {
        eprintln!("skipping real Vercel sandbox contract: VERCEL_PROJECT_ID is not set");
        return None;
    };
    let backend: Arc<dyn ManagedSandboxBackend> = Arc::new(
        crate::VercelSandboxBackend::new(crate::VercelConfig {
            api_token,
            api_url: env_or("VERCEL_API_URL", crate::DEFAULT_VERCEL_API_URL),
            team_id,
            project_id,
        })
        .expect("VercelSandboxBackend::new"),
    );
    Some(
        backend
            .acquire(provider_contract_request(
                "vercel",
                contract,
                env_or("VERCEL_IMAGE", &crate::default_vercel_image()),
                "/vercel/sandbox",
            ))
            .await
            .expect("acquire Vercel sandbox"),
    )
}

#[cfg(feature = "aws-agentcore")]
async fn aws_agentcore_contract_backend() -> Option<Arc<dyn ManagedSandboxBackend>> {
    let Some(runtime_arn) =
        nonempty_env("AGENTCORE_RUNTIME_ARN").or_else(|| nonempty_env("AWS_AGENTCORE_RUNTIME_ARN"))
    else {
        eprintln!(
            "skipping real AgentCore sandbox contract: AGENTCORE_RUNTIME_ARN or AWS_AGENTCORE_RUNTIME_ARN is not set"
        );
        return None;
    };
    let Some(region) = nonempty_env("AWS_AGENTCORE_REGION")
        .or_else(|| nonempty_env("AWS_REGION"))
        .or_else(|| nonempty_env("AWS_DEFAULT_REGION"))
    else {
        eprintln!(
            "skipping real AgentCore sandbox contract: AWS_AGENTCORE_REGION or AWS_REGION is not set"
        );
        return None;
    };
    let credentials = match (
        nonempty_env("AWS_ACCESS_KEY_ID"),
        nonempty_env("AWS_SECRET_ACCESS_KEY"),
    ) {
        (Some(access_key_id), Some(secret_access_key)) => Some(crate::AwsAgentCoreCredentials {
            access_key_id,
            secret_access_key,
            session_token: nonempty_env("AWS_SESSION_TOKEN"),
        }),
        (None, None) => None,
        _ => {
            eprintln!(
                "skipping real AgentCore sandbox contract: set both AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or neither"
            );
            return None;
        }
    };
    let backend = crate::AwsAgentCoreSandboxBackend::new(crate::AwsAgentCoreConfig {
        runtime_arn,
        region,
        qualifier: nonempty_env("AGENTCORE_QUALIFIER")
            .or_else(|| nonempty_env("AWS_AGENTCORE_QUALIFIER")),
        endpoint_url: nonempty_env("AGENTCORE_ENDPOINT_URL")
            .or_else(|| nonempty_env("AWS_AGENTCORE_ENDPOINT_URL")),
        credentials,
        session_storage_mount_path: Some(agentcore_durable_contract_mount_path()),
    })
    .await
    .expect("AwsAgentCoreSandboxBackend::new");
    Some(Arc::new(backend))
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_or(name: &str, default: &str) -> String {
    nonempty_env(name).unwrap_or_else(|| default.to_string())
}

fn provider_contract_request(
    provider: &str,
    contract: &str,
    image: String,
    default_workdir: &str,
) -> SandboxRequest {
    SandboxRequest {
        policy: SandboxNetworkPolicy::Unrestricted.into(),
        sandbox_id: format!("{provider}-{contract}-contract"),
        scope: ResourceScope::Thread {
            agent_id: crate::Uuid7::now(),
            thread_id: Uuid7::now(),
        },
        spec: SandboxSpec {
            tcp_ports: vec![],
            image,
            resources: Default::default(),
            mounts: Vec::new(),
            durable_file_systems: Vec::new(),
            default_workdir: default_workdir.to_string(),
        },
        lifecycle: SandboxLifecycleConfig {
            idle_ttl: Some(Duration::from_secs(300)),
        },
        provider_state: None,
    }
}

fn durable_provider_contract_request(
    provider: &str,
    contract: &str,
    image: String,
    mount_path: &str,
) -> SandboxRequest {
    let mut request = provider_contract_request(provider, contract, image, mount_path);
    request.spec.durable_file_systems = vec![DurableFileSystem {
        name: "workspace".to_string(),
        mount_path: mount_path.to_string(),
        mode: FileSystemMountMode::ReadWrite,
        size_bytes: None,
    }];
    request
}

fn durable_contract_mount_path() -> String {
    env_or(
        "EXO_DURABLE_CONTRACT_MOUNT_PATH",
        DEFAULT_DURABLE_CONTRACT_MOUNT_PATH,
    )
}

#[cfg(feature = "aws-agentcore")]
fn agentcore_durable_contract_mount_path() -> String {
    nonempty_env("EXO_AGENTCORE_DURABLE_CONTRACT_MOUNT_PATH")
        .or_else(|| nonempty_env("AWS_AGENTCORE_SESSION_STORAGE_MOUNT_PATH"))
        .or_else(|| nonempty_env("AGENTCORE_SESSION_STORAGE_MOUNT_PATH"))
        .unwrap_or_else(|| DEFAULT_AGENTCORE_DURABLE_CONTRACT_MOUNT_PATH.to_string())
}

#[tokio::test(flavor = "current_thread")]
async fn turn_events_continue_after_artifact_writes() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let turn = conversation
        .begin_turn(BeginTurnRequest {
            turn: crate::test_support::new_test_turn_record(),
            new_session: true,
            input: vec![user_message("ping")],
            initial_events: Vec::new(),
        })
        .await
        .expect("turn");
    turn.write_artifact(WriteArtifactRequest {
        path: "tool-results/example.json".to_string(),
        contents: br#"{"ok":true}"#.to_vec(),
    })
    .await
    .expect("write artifact");
    turn.add_events(vec![EventData::Messages {
        messages: vec![assistant_message("pong")],
        response_id: None,
        usage: None,
    }])
    .await
    .expect("append after artifact write");
    turn.finish().await.expect("finish after artifact write");

    let events = conversation
        .get_events(Some(EventQuery {
            cursor: None,
            direction: Some(EventQueryDirection::Asc),
            limit: None,
            session_id: None,
            turn_id: None,
            types: Some(vec![EventKind::ARTIFACT_WRITTEN]),
        }))
        .await
        .expect("artifact event")
        .events;
    let artifact_event = events.first().expect("artifact_written event");
    assert_eq!(artifact_event.session_id, Some(turn.record().session_id));
    assert_eq!(artifact_event.turn_id, Some(turn.record().id));
}

#[tokio::test]
async fn rebuilding_a_turn_uses_the_committed_event_head_for_its_next_sandbox_event()
-> crate::Result<()> {
    let temp = TempDir::new()?;
    let harness = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(temp.path()),
        Arc::new(RestoreImageTestBackend::default()),
    )
    .await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "batch-turn".to_string(),
            name: "Batch turn".to_string(),
        })
        .await?;
    let thread = agent
        .new_conversation(NewConversationRequest::default())
        .await?;
    let sandbox_id = thread
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "snapshot-test".to_string(),
            resources: Default::default(),
            default_workdir: Some(temp.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await?;
    let turn = crate::test_support::begin_test_turn(thread.as_ref()).await?;
    let turn_record = turn.record().clone();

    let added = turn
        .add_events(vec![
            EventData::Error {
                message: "first".to_string(),
                metadata: None,
            },
            EventData::Error {
                message: "second".to_string(),
                metadata: None,
            },
        ])
        .await?;

    // Appends do not rewrite record.json. A rebuilt turn must derive its head
    // from the committed event batch before recording another sandbox event.
    let rebuilt = thread.turn_handle(turn_record).await?;
    rebuilt
        .snapshot_sandbox(sandbox_id, crate::SnapshotKind::Filesystem)
        .await?;
    let refreshed = agent
        .get_thread(&thread.record().id)
        .await?
        .expect("thread exists");
    assert!(refreshed.record().latest_event_id > Some(added.latest_event_id));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn turn_artifact_write_allows_interleaved_conversation_writes() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let turn = conversation
        .begin_turn(BeginTurnRequest {
            turn: crate::test_support::new_test_turn_record(),
            new_session: true,
            input: vec![user_message("ping")],
            initial_events: Vec::new(),
        })
        .await
        .expect("turn");

    conversation
        .write_artifact(WriteArtifactRequest {
            path: "outside-turn.txt".to_string(),
            contents: b"outside".to_vec(),
        })
        .await
        .expect("write outside-turn artifact");
    turn.write_artifact(WriteArtifactRequest {
        path: "tool-results/example.json".to_string(),
        contents: br#"{"ok":true}"#.to_vec(),
    })
    .await
    .expect("turn artifact write should allow interleaved conversation writes");

    let events = conversation
        .get_events(Some(EventQuery {
            cursor: None,
            direction: Some(EventQueryDirection::Asc),
            limit: None,
            session_id: None,
            turn_id: None,
            types: None,
        }))
        .await
        .expect("events")
        .events;
    let outside_artifact_event = events
        .iter()
        .find(|event| {
            matches!(
                &event.data,
                EventData::ArtifactWritten { path, .. } if path == "outside-turn.txt"
            )
        })
        .expect("outside artifact event");
    assert_eq!(outside_artifact_event.session_id, None);
    assert_eq!(outside_artifact_event.turn_id, None);

    let turn_artifact_event = events
        .iter()
        .find(|event| {
            matches!(
                &event.data,
                EventData::ArtifactWritten { path, .. } if path == "tool-results/example.json"
            )
        })
        .expect("turn artifact event");
    assert_eq!(
        turn_artifact_event.session_id,
        Some(turn.record().session_id)
    );
    assert_eq!(turn_artifact_event.turn_id, Some(turn.record().id));
}

#[tokio::test(flavor = "current_thread")]
async fn artifacts_are_versioned_by_path() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let first = conversation
        .write_artifact(crate::WriteArtifactRequest {
            path: "notes.txt".to_string(),
            contents: b"hello".to_vec(),
        })
        .await
        .expect("write first artifact");
    let second = conversation
        .write_artifact(crate::WriteArtifactRequest {
            path: "notes.txt".to_string(),
            contents: b"world".to_vec(),
        })
        .await
        .expect("write second artifact");

    assert_eq!(first.artifact_id, second.artifact_id);
    assert_eq!(first.version, 1);
    assert_eq!(second.version, 2);
}

#[tokio::test(flavor = "current_thread")]
async fn artifacts_store_metadata_and_raw_contents_separately() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");

    let version = agent
        .write_artifact(crate::WriteArtifactRequest {
            path: "config/executor.json".to_string(),
            contents: br#"{"model":"gpt-5.4"}"#.to_vec(),
        })
        .await
        .expect("write artifact");

    let artifact_dir = tempdir
        .path()
        .join("agents")
        .join(agent.record().id.to_string())
        .join("artifacts")
        .join(version.artifact_id.to_string());
    let metadata = fs::read_to_string(artifact_dir.join("1.json"))
        .await
        .expect("metadata file should exist");
    let metadata_json: serde_json::Value =
        serde_json::from_str(&metadata).expect("metadata should be valid json");
    assert!(metadata_json.get("contents").is_none());

    let contents = fs::read(artifact_dir.join("1.bin"))
        .await
        .expect("contents file should exist");
    assert_eq!(contents, br#"{"model":"gpt-5.4"}"#);
}

#[tokio::test(flavor = "current_thread")]
async fn legacy_json_artifacts_are_still_readable() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");

    let artifact_id = crate::Uuid7::now();
    let artifact_dir = tempdir
        .path()
        .join("agents")
        .join(agent.record().id.to_string())
        .join("artifacts")
        .join(artifact_id.to_string());
    fs::create_dir_all(&artifact_dir)
        .await
        .expect("artifact dir should exist");
    let legacy_artifact = Artifact {
        version: ArtifactVersion {
            artifact_id,
            path: "config/executor.json".to_string(),
            version: 1,
            created_at: crate::Uuid7::now().timestamp().expect("uuid7 timestamp"),
            size_bytes: 19,
        },
        contents: br#"{"model":"gpt-5.4"}"#.to_vec(),
    };
    fs::write(
        artifact_dir.join("1.json"),
        serde_json::to_vec_pretty(&legacy_artifact).expect("legacy artifact should serialize"),
    )
    .await
    .expect("legacy artifact should write");

    let loaded = agent
        .read_artifact(crate::ReadArtifactRequest {
            artifact_id,
            version: Some(1),
        })
        .await
        .expect("legacy artifact should read")
        .expect("legacy artifact should exist");
    assert_eq!(loaded.contents, br#"{"model":"gpt-5.4"}"#);
}

#[tokio::test(flavor = "current_thread")]
async fn basic_run_in_sandbox_uses_the_requested_working_directory() -> crate::Result<()> {
    let tempdir = TempDir::new()?;
    let workdir = tempdir.path().join("workdir");
    fs::create_dir_all(&workdir).await?;
    let harness = BasicExoHarness::new(local_test_config(tempdir.path())).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await?;
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await?;
    let sandbox_id = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await?;
    let process = conversation
        .run_in_sandbox(RunInSandboxRequest {
            id: sandbox_id,
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "pwd -P".to_string(),
            ],
            env: Default::default(),
            cwd: Some(workdir.display().to_string()),
        })
        .await?;
    let output = crate::collect_process_output(process.into_parts(), b"", None, 4096).await?;
    assert_eq!(output.exit_code, 0);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        std::fs::canonicalize(&workdir)?.display().to_string()
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_runs_commands_in_created_sandbox() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let sandbox_id = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created");

    let sandboxes = conversation
        .list_sandboxes()
        .await
        .expect("sandboxes should list");
    assert_eq!(sandboxes.len(), 1);
    assert_eq!(sandboxes[0].id, sandbox_id);
    assert_eq!(sandboxes[0].provider, SandboxProvider::LocalProcess);
    assert!(sandboxes[0].running);

    let process = conversation
        .run_in_sandbox(RunInSandboxRequest {
            id: sandbox_id.clone(),
            command: vec!["/bin/sh".to_string(), "-lc".to_string(), "cat".to_string()],
            env: Default::default(),
            cwd: None,
        })
        .await
        .expect("sandbox command should run");
    let parts = process.into_parts();
    let mut stdout = parts.stdout;
    let mut stderr = parts.stderr;
    let mut stdin = parts.stdin;
    stdin.write_all(b"hello").await.expect("stdin should write");
    drop(stdin);
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let (stdout_result, stderr_result, wait_result) = tokio::join!(
        stdout.read_to_end(&mut stdout_bytes),
        stderr.read_to_end(&mut stderr_bytes),
        parts.wait,
    );

    stdout_result.expect("stdout should read");
    stderr_result.expect("stderr should read");
    assert_eq!(String::from_utf8_lossy(&stdout_bytes), "hello");
    assert_eq!(String::from_utf8_lossy(&stderr_bytes), "");
    assert_eq!(wait_result.expect("process should exit"), 0);

    conversation
        .stop_sandbox(sandbox_id.clone())
        .await
        .expect("sandbox should stop");
    assert!(!conversation.list_sandboxes().await.expect("sandboxes")[0].running);
    conversation
        .terminate_sandbox(sandbox_id)
        .await
        .expect("sandbox should terminate");
    assert!(
        conversation
            .list_sandboxes()
            .await
            .expect("sandboxes")
            .is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn agent_scoped_sandbox_is_shared_without_conversation_ownership() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let first_conversation = agent
        .new_conversation(NewConversationRequest {
            environment: None,
            vaults: vec![],
            slug: Some("first".to_string()),
            name: Some("First".to_string()),
        })
        .await
        .expect("first conversation");
    let second_conversation = agent
        .new_conversation(NewConversationRequest {
            environment: None,
            vaults: vec![],
            slug: Some("second".to_string()),
            name: Some("Second".to_string()),
        })
        .await
        .expect("second conversation");

    let create_request = CreateSandboxRequest {
        tcp_ports: vec![],
        name: Some("shared-agent-sandbox".to_string()),
        provider: SandboxProvider::LocalProcess,
        image: "basic-local-process".to_string(),
        resources: Default::default(),
        default_workdir: Some(tempdir.path().display().to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    };
    let sandbox_id = agent
        .create_sandbox(create_request.clone())
        .await
        .expect("agent sandbox should be created");
    let write_process = agent
        .run_in_sandbox(RunInSandboxRequest {
            id: sandbox_id.clone(),
            command: vec![
                "/bin/sh".to_string(),
                "-lc".to_string(),
                "printf agent-owned > agent-sandbox-proof".to_string(),
            ],
            env: Default::default(),
            cwd: None,
        })
        .await
        .expect("agent sandbox command should run");
    assert_eq!(
        write_process
            .into_parts()
            .wait
            .await
            .expect("write should exit"),
        0
    );

    let reacquired = agent
        .create_sandbox(create_request)
        .await
        .expect("named agent sandbox should reacquire");
    assert_eq!(reacquired, sandbox_id);
    let read_process = agent
        .run_in_sandbox(RunInSandboxRequest {
            id: reacquired.clone(),
            command: vec![
                "/bin/sh".to_string(),
                "-lc".to_string(),
                "cat agent-sandbox-proof".to_string(),
            ],
            env: Default::default(),
            cwd: None,
        })
        .await
        .expect("agent sandbox should retain filesystem state");
    let parts = read_process.into_parts();
    let mut stdout = parts.stdout;
    let mut stdout_bytes = Vec::new();
    drop(parts.stdin);
    let (stdout_result, wait_result) =
        tokio::join!(stdout.read_to_end(&mut stdout_bytes), parts.wait);
    stdout_result.expect("stdout should read");
    assert_eq!(wait_result.expect("read should exit"), 0);
    assert_eq!(String::from_utf8_lossy(&stdout_bytes), "agent-owned");

    let conversation_process = first_conversation
        .run_in_sandbox(RunInSandboxRequest {
            id: reacquired,
            command: vec!["true".to_string()],
            env: Default::default(),
            cwd: None,
        })
        .await;
    assert!(conversation_process.is_err());

    for conversation in [first_conversation, second_conversation] {
        let events = conversation
            .get_events(Some(EventQuery {
                cursor: None,
                direction: Some(EventQueryDirection::Asc),
                limit: None,
                session_id: None,
                turn_id: None,
                types: Some(vec![
                    EventKind::SANDBOX_CREATED,
                    EventKind::SANDBOX_STARTED,
                    EventKind::SANDBOX_PROCESS_STARTED,
                    EventKind::SANDBOX_PROCESS_EVENT,
                    EventKind::SANDBOX_PROCESS_STATE_UPDATED,
                ]),
            }))
            .await
            .expect("conversation events should load")
            .events;
        assert!(events.is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn conversation_create_sandbox_is_not_turn_scoped() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let turn = conversation
        .begin_turn(BeginTurnRequest {
            turn: crate::test_support::new_test_turn_record(),
            new_session: true,
            input: vec![user_message("start turn")],
            initial_events: Vec::new(),
        })
        .await
        .expect("turn should begin");

    conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created");

    let events = conversation
        .get_events(Some(EventQuery {
            cursor: None,
            direction: Some(EventQueryDirection::Asc),
            limit: None,
            session_id: None,
            turn_id: None,
            types: Some(vec![EventKind::SANDBOX_CREATED, EventKind::SANDBOX_STARTED]),
        }))
        .await
        .expect("sandbox lifecycle events")
        .events;

    assert_eq!(events.len(), 2);
    for event in events {
        assert_ne!(event.session_id, Some(turn.record().session_id));
        assert_ne!(event.turn_id, Some(turn.record().id));
        assert_eq!(event.session_id, None);
        assert_eq!(event.turn_id, None);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_reuses_named_sandbox() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let request = CreateSandboxRequest {
        tcp_ports: vec![],
        name: Some("worker".to_string()),
        provider: SandboxProvider::LocalProcess,
        image: "basic-local-process".to_string(),
        resources: Default::default(),
        default_workdir: Some(tempdir.path().display().to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    };

    let first = conversation
        .create_sandbox(request.clone())
        .await
        .expect("first sandbox should be created");
    let second = conversation
        .create_sandbox(request.clone())
        .await
        .expect("matching sandbox should be reused");
    assert_eq!(first, second);

    let mut other_request = request;
    other_request.name = Some("other".to_string());
    let third = conversation
        .create_sandbox(other_request)
        .await
        .expect("different name should create a distinct sandbox");
    assert_ne!(first, third);
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_reattaches_running_sandbox_in_new_harness_process() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let agent_id = agent.record().id;
    let conversation_id = conversation.record().id;

    let sandbox_id = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created");
    drop(conversation);
    drop(agent);
    drop(harness);

    let reloaded_harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should reload");
    let reloaded_agent = reloaded_harness
        .get_agent(&agent_id)
        .await
        .expect("get agent")
        .expect("agent exists");
    let reloaded_conversation = reloaded_agent
        .get_conversation(&conversation_id)
        .await
        .expect("get conversation")
        .expect("conversation exists");

    let process = reloaded_conversation
        .run_in_sandbox(RunInSandboxRequest {
            id: sandbox_id,
            command: vec![
                "/bin/sh".to_string(),
                "-lc".to_string(),
                "printf reattached".to_string(),
            ],
            env: Default::default(),
            cwd: None,
        })
        .await
        .expect("sandbox command should run after reload");
    let parts = process.into_parts();
    let mut stdout = parts.stdout;
    let mut stderr = parts.stderr;
    drop(parts.stdin);
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    let (stdout_result, stderr_result, wait_result) = tokio::join!(
        stdout.read_to_end(&mut stdout_bytes),
        stderr.read_to_end(&mut stderr_bytes),
        parts.wait,
    );

    stdout_result.expect("stdout should read");
    stderr_result.expect("stderr should read");
    assert_eq!(String::from_utf8_lossy(&stdout_bytes), "reattached");
    assert_eq!(String::from_utf8_lossy(&stderr_bytes), "");
    assert_eq!(wait_result.expect("process should exit"), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_exposes_process_events_and_input() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let sandbox_id = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created");
    let process = conversation
        .start_sandbox_process(StartSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            name: None,
            command: vec!["/bin/sh".to_string(), "-lc".to_string(), "cat".to_string()],
            env: Default::default(),
            cwd: None,
            mode: Default::default(),
            stdin: SandboxProcessStdin::Open,
            output: Default::default(),
            lifecycle: Default::default(),
        })
        .await
        .expect("process should start");

    conversation
        .write_sandbox_process_input(WriteSandboxProcessInputRequest {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
            data: b"hello process api".to_vec(),
        })
        .await
        .expect("stdin should write");
    conversation
        .close_sandbox_process_input(CloseSandboxProcessInputRequest {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
        })
        .await
        .expect("stdin should close");

    let status = conversation
        .wait_sandbox_process(WaitSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
        })
        .await
        .expect("process should wait");
    assert_eq!(status, SandboxProcessStatus::Exited { exit_code: 0 });

    let events = conversation
        .get_sandbox_process_events(SandboxProcessEventQuery {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
            after: None,
            limit: None,
            follow: None,
        })
        .await
        .expect("process events should read");
    assert_eq!(events.status, SandboxProcessStatus::Exited { exit_code: 0 });
    assert!(events.events.iter().any(|event| matches!(
        event,
        SandboxProcessEvent::Stdout { data, .. }
            if String::from_utf8_lossy(data).contains("hello process api")
    )));
    assert!(matches!(
        events.events.last(),
        Some(SandboxProcessEvent::Exit { exit_code: 0, .. })
    ));

    let restarted = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("restart harness");
    let restored = restarted
        .get_agent(&agent.record().id)
        .await
        .expect("agent lookup")
        .expect("saved agent")
        .get_thread(&conversation.record().id)
        .await
        .expect("thread lookup")
        .expect("saved thread");
    let restored_events = restored
        .get_sandbox_process_events(SandboxProcessEventQuery {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
            after: None,
            limit: None,
            follow: Some(true),
        })
        .await
        .expect("completed output survives restart");
    assert_eq!(restored_events, events);
    assert_eq!(
        restored
            .wait_sandbox_process(WaitSandboxProcessRequest {
                sandbox_id: sandbox_id.clone(),
                process_id: process.id.clone(),
            })
            .await
            .expect("completed status survives restart"),
        status
    );

    let conversation_events = conversation
        .get_events(None)
        .await
        .expect("conversation events should read")
        .events;
    assert!(conversation_events.iter().any(|event| matches!(
        &event.data,
        EventData::SandboxProcessStarted {
            sandbox_id: event_sandbox_id,
            process_id,
            ..
        } if event_sandbox_id == &sandbox_id && process_id == &process.id
    )));
    assert!(conversation_events.iter().any(|event| matches!(
        &event.data,
        EventData::SandboxProcessEvent {
            sandbox_id: event_sandbox_id,
            process_id,
            event: SandboxProcessEvent::Stdout { data, .. },
        } if event_sandbox_id == &sandbox_id
            && process_id == &process.id
            && String::from_utf8_lossy(data).contains("hello process api")
    )));
    assert!(conversation_events.iter().any(|event| matches!(
        &event.data,
        EventData::SandboxProcessStateUpdated {
            sandbox_id: event_sandbox_id,
            process_id,
            status: SandboxProcessStatus::Exited { exit_code: 0 },
            ..
        } if event_sandbox_id == &sandbox_id && process_id == &process.id
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_records_process_name_metadata() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let sandbox_id = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: Some("service-test".to_string()),
            provider: SandboxProvider::LocalProcess,
            image: "basic-local-process".to_string(),
            resources: Default::default(),
            default_workdir: Some(tempdir.path().display().to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created");

    let process = conversation
        .start_sandbox_process(StartSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            name: Some("echo-service".to_string()),
            command: vec![
                "/bin/sh".to_string(),
                "-lc".to_string(),
                "printf service-ready".to_string(),
            ],
            env: Default::default(),
            cwd: None,
            mode: Default::default(),
            stdin: SandboxProcessStdin::None,
            output: Default::default(),
            lifecycle: Default::default(),
        })
        .await
        .expect("named process should start");
    assert_eq!(process.name.as_deref(), Some("echo-service"));

    let status = conversation
        .wait_sandbox_process(WaitSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
        })
        .await
        .expect("named process should wait");
    assert_eq!(status, SandboxProcessStatus::Exited { exit_code: 0 });

    let events = conversation
        .get_events(None)
        .await
        .expect("conversation events should read")
        .events;
    assert!(events.iter().any(|event| matches!(
        &event.data,
        EventData::SandboxProcessStarted {
            sandbox_id: event_sandbox_id,
            process_id,
            name: Some(name),
            ..
        } if event_sandbox_id == &sandbox_id
            && process_id == &process.id
            && name == "echo-service"
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn sandbox_process_terminal_event_waits_for_output_drain() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        Arc::new(TestSandboxBackend::new(TestProcessSpec {
            stdout: Box::pin(DelayedRead::new(
                Duration::from_millis(50),
                b"late stdout".to_vec(),
            )),
            stderr: Box::pin(Cursor::new(Vec::new())),
            stdin: Box::pin(Cursor::new(Vec::new())),
            wait: Box::pin(async { Ok(0) }),
        })),
    )
    .await
    .expect("harness should initialize");
    let conversation = test_conversation(&harness).await;
    let sandbox_id = test_sandbox(&conversation).await;
    let process = conversation
        .start_sandbox_process(StartSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            name: None,
            command: vec!["test".to_string()],
            env: Default::default(),
            cwd: None,
            mode: Default::default(),
            stdin: SandboxProcessStdin::None,
            output: Default::default(),
            lifecycle: Default::default(),
        })
        .await
        .expect("process should start");

    let status = timeout(
        Duration::from_secs(1),
        conversation.wait_sandbox_process(WaitSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            process_id: process.id.clone(),
        }),
    )
    .await
    .expect("wait should not hang")
    .expect("wait should succeed");
    assert_eq!(status, SandboxProcessStatus::Exited { exit_code: 0 });

    let events = conversation
        .get_sandbox_process_events(SandboxProcessEventQuery {
            sandbox_id,
            process_id: process.id,
            after: None,
            limit: None,
            follow: None,
        })
        .await
        .expect("events should read");
    assert_eq!(
        events
            .events
            .iter()
            .filter_map(|event| match event {
                SandboxProcessEvent::Stdout { data, .. } => {
                    Some(String::from_utf8_lossy(data).to_string())
                }
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec!["late stdout".to_string()]
    );
    assert!(matches!(
        events.events.last(),
        Some(SandboxProcessEvent::Exit { exit_code: 0, .. })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn wait_sandbox_process_returns_after_concurrent_completion() {
    let tempdir = TempDir::new().expect("tempdir");
    let (finish_tx, finish_rx) = oneshot::channel();
    let harness = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        Arc::new(TestSandboxBackend::new(TestProcessSpec {
            stdout: Box::pin(Cursor::new(Vec::new())),
            stderr: Box::pin(Cursor::new(Vec::new())),
            stdin: Box::pin(Cursor::new(Vec::new())),
            wait: Box::pin(async move {
                finish_rx.await.expect("finish signal should send");
                Ok(0)
            }),
        })),
    )
    .await
    .expect("harness should initialize");
    let conversation = test_conversation(&harness).await;
    let sandbox_id = test_sandbox(&conversation).await;
    let process = conversation
        .start_sandbox_process(StartSandboxProcessRequest {
            sandbox_id: sandbox_id.clone(),
            name: None,
            command: vec!["test".to_string()],
            env: Default::default(),
            cwd: None,
            mode: Default::default(),
            stdin: SandboxProcessStdin::None,
            output: Default::default(),
            lifecycle: Default::default(),
        })
        .await
        .expect("process should start");

    let wait_conversation = Arc::clone(&conversation);
    let wait_task = tokio::spawn(async move {
        wait_conversation
            .wait_sandbox_process(WaitSandboxProcessRequest {
                sandbox_id,
                process_id: process.id,
            })
            .await
    });
    tokio::task::yield_now().await;
    finish_tx
        .send(())
        .expect("finish signal should be received");
    let status = timeout(Duration::from_secs(1), wait_task)
        .await
        .expect("wait should not hang")
        .expect("wait task should not panic")
        .expect("wait should succeed");
    assert_eq!(status, SandboxProcessStatus::Exited { exit_code: 0 });
}

async fn test_conversation(harness: &BasicExoHarness) -> Arc<dyn crate::ConversationHandle> {
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation")
}

async fn test_sandbox(conversation: &Arc<dyn crate::ConversationHandle>) -> String {
    conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::LocalProcess,
            image: "test-sandbox".to_string(),
            resources: Default::default(),
            default_workdir: Some("/".to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("sandbox should be created")
}

#[tokio::test(flavor = "current_thread")]
async fn basic_backend_rejects_daytona_provider() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config(tempdir.path()))
        .await
        .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let error = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::Daytona,
            image: "test-sandbox".to_string(),
            resources: Default::default(),
            default_workdir: Some("/".to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect_err("daytona should not be handled by BasicExoHarness");

    assert!(
        error
            .to_string()
            .contains("is not supported by this harness")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn advertised_daytona_without_secret_errors_at_first_use() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config_with_daytona(tempdir.path()))
        .await
        .expect("harness should initialize without any daytona secret set");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");

    let error = conversation
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: None,
            provider: SandboxProvider::Daytona,
            image: "test-sandbox".to_string(),
            resources: Default::default(),
            default_workdir: Some("/".to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect_err("daytona requires DAYTONA_API_KEY to be set");

    assert!(error.to_string().contains("DAYTONA_API_KEY"));
}

#[tokio::test(flavor = "current_thread")]
async fn sandbox_provider_state_persists_through_events_after_harness_reload() {
    let tempdir = TempDir::new().expect("tempdir");
    let state = serde_json::json!({
        "microvm_id": "microvm-test",
        "endpoint": "https://example.com"
    });
    let first_backend = Arc::new(TestProviderStateBackend::new(state.clone()));
    let policy = crate::EgressPolicy {
        allowed_tcp_ports: None,
        networking: SandboxNetworkPolicy::Limited {
            allowed_hosts: vec!["api.example.com".into()],
        },
        credentials: vec![crate::EgressCredentialBinding {
            name: "thread-credential".into(),
            environment_variable: "API_KEY".into(),
            networking: crate::CredentialNetworkPolicy::Limited {
                allowed_hosts: vec!["api.example.com".into()],
            },
            injection_location: crate::CredentialInjectionLocation { header: true },
        }],
    };
    let mut config = local_test_config(tempdir.path());
    config.sandbox_policy = Some(policy.clone());
    let harness = BasicExoHarness::new_with_sandbox_backend(config, first_backend.clone())
        .await
        .expect("harness should initialize");
    crate::vault::global_vault(&harness)
        .await
        .unwrap()
        .put_secret(PutSecretRequest {
            name: "thread-credential".into(),
            policy: Some(
                (crate::vault::CredentialDestination::origin("https://api.example.com").unwrap())
                    .into(),
            ),
            secret: Secret::Key {
                value: "test-token".into(),
            },
        })
        .await
        .unwrap();
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let agent_id = agent.record().id;
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let conversation_id = conversation.record().id;
    let sandbox_id = conversation
        .create_sandbox(provider_state_test_create_request())
        .await
        .expect("sandbox should be created");
    let events = conversation
        .get_events(Some(EventQuery {
            types: Some(vec![EventKind::custom("sandbox_provider_state")]),
            ..Default::default()
        }))
        .await
        .expect("events should load")
        .events;
    assert_eq!(events.len(), 1);

    let second_backend = Arc::new(TestProviderStateBackend::new(state.clone()));
    let reloaded = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        second_backend.clone(),
    )
    .await
    .expect("reloaded harness should initialize");
    let reloaded_agent = reloaded
        .get_agent(&agent_id)
        .await
        .expect("agent lookup should succeed")
        .expect("agent should exist");
    let reloaded_conversation = reloaded_agent
        .get_conversation(&conversation_id)
        .await
        .expect("conversation lookup should succeed")
        .expect("conversation should exist");
    assert_eq!(*first_backend.policies.lock().await, vec![policy.clone()]);
    let mut request = provider_state_test_create_request();
    request.policy = Some(policy.clone());
    let reused_sandbox_id = reloaded_conversation
        .create_sandbox(request.clone())
        .await
        .expect("sandbox should be reused");
    assert_eq!(reused_sandbox_id, sandbox_id);
    assert_eq!(*second_backend.policies.lock().await, vec![policy]);
    request.policy.as_mut().unwrap().credentials.clear();
    assert!(reloaded_conversation.create_sandbox(request).await.is_err());
    assert_eq!(
        second_backend.requests.lock().await.as_slice(),
        &[Some(state)]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn deleting_conversation_terminates_persisted_sandbox_after_harness_reload() {
    let tempdir = TempDir::new().expect("tempdir");
    let state = serde_json::json!({
        "microvm_id": "microvm-test"
    });
    let first_backend = Arc::new(TestProviderStateBackend::new(state.clone()));
    let harness =
        BasicExoHarness::new_with_sandbox_backend(local_test_config(tempdir.path()), first_backend)
            .await
            .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let agent_id = agent.record().id;
    let conversation = agent
        .new_conversation(NewConversationRequest::default())
        .await
        .expect("conversation");
    let conversation_id = conversation.record().id;
    conversation
        .create_sandbox(provider_state_test_create_request())
        .await
        .expect("sandbox should be created");
    drop(conversation);
    drop(agent);
    drop(harness);

    let second_backend = Arc::new(TestProviderStateBackend::new(state.clone()));
    let reloaded = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        second_backend.clone(),
    )
    .await
    .expect("reloaded harness should initialize");
    let reloaded_agent = reloaded
        .get_agent(&agent_id)
        .await
        .expect("agent lookup should succeed")
        .expect("agent should exist");

    assert!(
        reloaded_agent
            .delete_conversation(&conversation_id)
            .await
            .expect("conversation deletion should succeed")
    );
    assert_eq!(
        second_backend.requests.lock().await.as_slice(),
        &[Some(state)]
    );
    assert_eq!(*second_backend.cleanup_count.lock().await, 1);
}

fn provider_state_test_create_request() -> CreateSandboxRequest {
    CreateSandboxRequest {
        tcp_ports: vec![],
        name: Some("stateful".to_string()),
        provider: SandboxProvider::LocalProcess,
        image: "test-sandbox".to_string(),
        resources: Default::default(),
        default_workdir: Some("/".to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    }
}

#[tokio::test]
async fn deleting_a_thread_terminates_a_stopped_sandbox_with_retained_disks() -> crate::Result<()> {
    let temp = TempDir::new()?;
    let mut backend = TestProviderStateBackend::new(serde_json::json!({"machine": "test"}));
    backend.retains_disk_when_stopped = true;
    let backend = Arc::new(backend);
    let provider = SandboxProvider::from_static("persistent-test");
    let mut config = local_test_config(temp.path());
    config
        .sandbox_backends
        .push(SandboxBackendRegistration::from_backend(
            provider.clone(),
            backend.clone(),
        ));
    let harness = BasicExoHarness::new(config).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "stopped".into(),
            name: "Stopped".into(),
            vaults: vec![],
        })
        .await?;
    let thread = agent.new_thread(Default::default()).await?;
    let mut request = provider_state_test_create_request();
    request.provider = provider;
    let sandbox = thread.create_sandbox(request).await?;
    thread.stop_sandbox(sandbox).await?;
    let before_delete = *backend.cleanup_count.lock().await;
    assert!(agent.delete_conversation(&thread.record().id).await?);
    assert_eq!(*backend.cleanup_count.lock().await, before_delete + 1);
    Ok(())
}

#[tokio::test]
async fn deleting_stopped_remote_sandboxes_does_not_require_the_provider() -> crate::Result<()> {
    let temp = TempDir::new()?;
    let provider = SandboxProvider::Daytona;
    let backend = Arc::new(TestProviderStateBackend::new(Value::Null));
    let mut config = local_test_config(temp.path());
    config
        .sandbox_backends
        .push(SandboxBackendRegistration::from_backend(
            provider.clone(),
            backend,
        ));
    let harness = BasicExoHarness::new(config).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "remote".into(),
            name: "Remote".into(),
            vaults: vec![],
        })
        .await?;
    let first = agent.new_thread(Default::default()).await?;
    let second = agent.new_thread(Default::default()).await?;
    let mut request = provider_state_test_create_request();
    request.provider = provider;
    for thread in [&first, &second] {
        let id = thread.create_sandbox(request.clone()).await?;
        thread.stop_sandbox(id).await?;
    }
    let reloaded = BasicExoHarness::new(local_test_config(temp.path())).await?;
    let reloaded_agent = reloaded.get_agent(&agent.record().id).await?.unwrap();
    let first_reloaded = reloaded_agent
        .get_thread(&first.record().id)
        .await?
        .unwrap();
    first_reloaded
        .update_environment(crate::EnvironmentDefinition {
            name: "local".into(),
            ..(crate::test_support::sandbox_request()).into()
        })
        .await?;
    assert!(first_reloaded.list_sandboxes().await?.is_empty());
    assert!(
        reloaded_agent
            .delete_conversation(&first.record().id)
            .await?
    );
    assert!(reloaded.delete_agent(&agent.record().id).await?);
    Ok(())
}

#[tokio::test]
async fn tcp_access_caches_full_handles_for_other_providers() -> crate::Result<()> {
    let temp = TempDir::new()?;
    let config = local_test_config(temp.path());
    let backend = Arc::new(TestProviderStateBackend::new(Value::Null));
    let harness = BasicExoHarness::new_with_sandbox_backend(config.clone(), backend).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "tcp".into(),
            name: "TCP".into(),
            vaults: vec![],
        })
        .await?;
    let thread = agent.new_thread(Default::default()).await?;
    let id = thread
        .create_sandbox(provider_state_test_create_request())
        .await?;
    let backend = Arc::new(TestProviderStateBackend::new(Value::Null));
    let reloaded = BasicExoHarness::new_with_sandbox_backend(config, backend.clone()).await?;
    let agent = reloaded.get_agent(&agent.record().id).await?.unwrap();
    let thread = agent.get_thread(&thread.record().id).await?.unwrap();
    for _ in 0..3 {
        assert!(thread.sandbox_supports_tcp(id.clone()).await?);
        assert!(
            thread
                .connect_sandbox_tcp(id.clone(), 8000)
                .await?
                .is_some()
        );
    }
    assert_eq!(backend.requests.lock().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn thread_websocket_and_environment_reach_the_sandbox_handle() -> crate::Result<()> {
    let temp = TempDir::new()?;
    let harness = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(temp.path()),
        Arc::new(WebSocketOnlyBackend),
    )
    .await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "websocket".into(),
            name: "WebSocket".into(),
            vaults: vec![],
        })
        .await?;
    let thread = agent.new_thread(Default::default()).await?;
    let id = thread
        .create_sandbox(provider_state_test_create_request())
        .await?;
    assert!(!thread.sandbox_supports_tcp(id.clone()).await?);
    assert!(
        thread
            .connect_sandbox_websocket(id.clone(), 8000, "/")
            .await?
            .is_some()
    );
    assert_eq!(
        thread.sandbox_command_environment(id).await?,
        std::collections::HashMap::from([("SANDBOX_PROXY".to_string(), "set".to_string())])
    );
    Ok(())
}

/// A backend whose sandboxes are reachable by WebSocket but not raw TCP,
/// like providers that only proxy HTTP to guest ports.
struct WebSocketOnlyBackend;

#[async_trait]
impl ManagedSandboxBackend for WebSocketOnlyBackend {
    fn capabilities(&self) -> crate::SandboxBackendCapabilities {
        crate::SandboxBackendCapabilities::default()
    }

    fn is_local(&self) -> bool {
        false
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        &[]
    }

    async fn acquire(
        &self,
        _request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Ok(Arc::new(WebSocketOnlyHandle))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("websocket-only backend does not support attachment")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("websocket-only backend does not support suspension").into())
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Err(anyhow::anyhow!("websocket-only backend does not support snapshot restore").into())
    }
}

struct WebSocketOnlyHandle;

#[async_trait]
impl ManagedSandboxHandle for WebSocketOnlyHandle {
    fn id(&self) -> &str {
        "websocket-only"
    }

    async fn command_environment(
        &self,
    ) -> crate::Result<std::collections::HashMap<String, String>> {
        Ok(std::collections::HashMap::from([(
            "SANDBOX_PROXY".to_string(),
            "set".to_string(),
        )]))
    }

    async fn connect_websocket(
        &self,
        _port: u16,
        _path: &str,
    ) -> crate::Result<Option<crate::BoxSandboxWebSocket>> {
        let (stream, _peer) = tokio::io::duplex(64);
        let socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        Ok(Some(Box::pin(socket)))
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("websocket-only handle does not support exec")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        bail!("websocket-only handle does not support start_process")
    }

    async fn stop(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("websocket-only handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("websocket-only handle does not support snapshots").into())
    }
}

struct TestProviderStateBackend {
    retains_disk_when_stopped: bool,
    state: Value,
    requests: Arc<AsyncMutex<Vec<Option<Value>>>>,
    policies: Arc<AsyncMutex<Vec<crate::EgressPolicy>>>,
    cleanup_count: Arc<AsyncMutex<usize>>,
}

impl TestProviderStateBackend {
    fn new(state: Value) -> Self {
        Self {
            retains_disk_when_stopped: false,
            state,
            requests: Arc::new(AsyncMutex::new(Vec::new())),
            policies: Arc::new(AsyncMutex::new(Vec::new())),
            cleanup_count: Arc::new(AsyncMutex::new(0)),
        }
    }
}

#[async_trait]
impl ManagedSandboxBackend for TestProviderStateBackend {
    fn capabilities(&self) -> crate::SandboxBackendCapabilities {
        crate::SandboxBackendCapabilities::default()
    }

    fn is_local(&self) -> bool {
        false
    }

    fn retains_disk_when_stopped(&self) -> bool {
        self.retains_disk_when_stopped
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        &[]
    }

    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.policies.lock().await.push(request.policy.clone());
        self.requests.lock().await.push(request.provider_state);
        Ok(Arc::new(TestProviderStateHandle {
            state: self.state.clone(),
            cleanup_count: Arc::clone(&self.cleanup_count),
        }))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("test provider-state backend does not support attachment")
    }

    async fn terminate(&self, request: SandboxRequest) -> crate::Result<()> {
        self.requests.lock().await.push(request.provider_state);
        *self.cleanup_count.lock().await += 1;
        Ok(())
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("test provider-state backend does not support suspension").into())
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Err(anyhow::anyhow!("test provider-state backend does not support snapshot restore").into())
    }
}

struct TestProviderStateHandle {
    state: Value,
    cleanup_count: Arc<AsyncMutex<usize>>,
}

#[async_trait]
impl ManagedSandboxHandle for TestProviderStateHandle {
    fn id(&self) -> &str {
        "test-provider-state"
    }

    fn provider_state(&self) -> Option<Value> {
        Some(self.state.clone())
    }

    fn supports_tcp(&self) -> bool {
        true
    }

    async fn connect_tcp(&self, _port: u16) -> crate::Result<Option<crate::BoxSandboxTcpStream>> {
        let (stream, _peer) = tokio::io::duplex(64);
        Ok(Some(Box::pin(stream)))
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("test provider-state handle does not support exec")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        bail!("test provider-state handle does not support start_process")
    }

    async fn stop(&self) -> crate::Result<()> {
        *self.cleanup_count.lock().await += 1;
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("test provider-state handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("test provider-state handle does not support snapshots").into())
    }
}

struct TestSandboxBackend {
    process: Arc<AsyncMutex<Option<TestProcessSpec>>>,
}

impl TestSandboxBackend {
    fn new(process: TestProcessSpec) -> Self {
        Self {
            process: Arc::new(AsyncMutex::new(Some(process))),
        }
    }
}

#[async_trait]
impl ManagedSandboxBackend for TestSandboxBackend {
    fn capabilities(&self) -> crate::SandboxBackendCapabilities {
        crate::SandboxBackendCapabilities::default()
    }

    fn is_local(&self) -> bool {
        false
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        &[]
    }

    async fn acquire(
        &self,
        _request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Ok(Arc::new(TestSandboxHandle {
            process: Arc::clone(&self.process),
        }))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("test sandbox backend does not support attachment")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("test sandbox backend does not support suspension").into())
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        Err(anyhow::anyhow!("test sandbox backend does not support snapshot restore").into())
    }
}

struct TestSandboxHandle {
    process: Arc<AsyncMutex<Option<TestProcessSpec>>>,
}

#[async_trait]
impl ManagedSandboxHandle for TestSandboxHandle {
    fn id(&self) -> &str {
        "test-sandbox"
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("test sandbox handle only supports start_process")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        let process = self
            .process
            .lock()
            .await
            .take()
            .expect("test process should only start once");
        Ok(SandboxProcessParts {
            control: None,
            stdout: process.stdout,
            stderr: process.stderr,
            stdin: process.stdin,
            wait: process.wait,
        })
    }

    async fn stop(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("test sandbox handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("test sandbox handle does not support snapshots").into())
    }
}

struct TestProcessSpec {
    stdout: BoxAsyncRead,
    stderr: BoxAsyncRead,
    stdin: BoxAsyncWrite,
    wait: BoxFuture<'static, crate::Result<i32>>,
}

struct DelayedRead {
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    data: Vec<u8>,
    offset: usize,
}

impl DelayedRead {
    fn new(delay: Duration, data: Vec<u8>) -> Self {
        Self {
            sleep: Some(Box::pin(sleep(delay))),
            data,
            offset: 0,
        }
    }
}

impl AsyncRead for DelayedRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if let Some(sleep) = self.sleep.as_mut() {
            if sleep.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.sleep = None;
        }
        if self.offset >= self.data.len() {
            return Poll::Ready(Ok(0));
        }
        let length = buffer.len().min(self.data.len() - self.offset);
        buffer[..length].copy_from_slice(&self.data[self.offset..self.offset + length]);
        self.offset += length;
        Poll::Ready(Ok(length))
    }
}

fn user_message(text: &str) -> Message {
    Message::User {
        content: UserContent::String(text.to_string()),
    }
}

fn assistant_message(text: &str) -> Message {
    Message::Assistant {
        id: None,
        content: AssistantContent::String(text.to_string()),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn restored_sandbox_image_persists_for_cross_process_reattach() {
    let tempdir = TempDir::new().expect("tempdir");
    let first_backend = Arc::new(RestoreImageTestBackend::default());
    let harness =
        BasicExoHarness::new_with_sandbox_backend(local_test_config(tempdir.path()), first_backend)
            .await
            .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let agent_id = agent.record().id;

    let create_request = CreateSandboxRequest {
        tcp_ports: vec![],
        name: Some("agent-sandbox".to_string()),
        provider: SandboxProvider::LocalProcess,
        image: "original-image".to_string(),
        resources: Default::default(),
        default_workdir: Some("/".to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    };
    let sandbox_id = agent
        .create_sandbox(create_request.clone())
        .await
        .expect("sandbox should be created");
    let snapshot_id = agent
        .snapshot_sandbox(sandbox_id.clone(), crate::SnapshotKind::Filesystem)
        .await
        .expect("snapshot should succeed");
    agent
        .start_sandbox(StartSandboxRequest {
            id: sandbox_id.clone(),
            snapshot_id: Some(snapshot_id),
            idle_seconds: None,
            provider: None,
        })
        .await
        .expect("restore from snapshot should succeed");

    // Simulate another process (e.g. the scheduler runner) resolving the same
    // named sandbox from its own harness instance.
    let second_backend = Arc::new(RestoreImageTestBackend::default());
    let reloaded = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        second_backend.clone(),
    )
    .await
    .expect("reloaded harness should initialize");
    let reloaded_agent = reloaded
        .get_agent(&agent_id)
        .await
        .expect("agent lookup should succeed")
        .expect("agent should exist");
    let reused_sandbox_id = reloaded_agent
        .create_sandbox(create_request)
        .await
        .expect("named sandbox should still match the original request");
    assert_eq!(reused_sandbox_id, sandbox_id);
    // The reattach must target the restored image, not the originally
    // requested one; otherwise a real backend would boot a second container
    // with pre-restore state.
    assert_eq!(
        second_backend.acquired_images.lock().await.as_slice(),
        &["restored-image".to_string()]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn restore_sandbox_creates_a_new_target_without_a_cold_acquire() {
    let tempdir = TempDir::new().expect("tempdir");
    let first_backend = Arc::new(RestoreImageTestBackend::default());
    let harness = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        first_backend.clone(),
    )
    .await
    .expect("harness should initialize");
    let agent = harness
        .new_agent(NewAgentRequest {
            vaults: vec![],
            slug: "agent".to_string(),
            name: "Agent".to_string(),
        })
        .await
        .expect("agent");
    let agent_id = agent.record().id;

    let source_id = agent
        .create_sandbox(CreateSandboxRequest {
            tcp_ports: vec![],
            name: Some("source".to_string()),
            provider: SandboxProvider::LocalProcess,
            image: "original-image".to_string(),
            resources: Default::default(),
            default_workdir: Some("/".to_string()),
            file_system_mounts: None,
            durable_file_systems: None,
            policy: None,
            enable_networking: Some(true),
            idle_seconds: Some(60),
        })
        .await
        .expect("source sandbox should be created");
    let snapshot_id = agent
        .snapshot_sandbox(source_id.clone(), crate::SnapshotKind::Filesystem)
        .await
        .expect("snapshot should succeed");
    first_backend.acquired_images.lock().await.clear();

    let target_request = CreateSandboxRequest {
        tcp_ports: vec![],
        name: Some("target".to_string()),
        provider: SandboxProvider::LocalProcess,
        image: "original-image".to_string(),
        resources: Default::default(),
        default_workdir: Some("/".to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    };
    let target_id = agent
        .restore_sandbox(RestoreSandboxRequest {
            snapshot_id,
            sandbox: target_request.clone(),
        })
        .await
        .expect("snapshot should restore into a new sandbox");
    assert_ne!(target_id, source_id);
    assert!(first_backend.acquired_images.lock().await.is_empty());

    let second_backend = Arc::new(RestoreImageTestBackend::default());
    let reloaded = BasicExoHarness::new_with_sandbox_backend(
        local_test_config(tempdir.path()),
        second_backend.clone(),
    )
    .await
    .expect("reloaded harness should initialize");
    let reloaded_agent = reloaded
        .get_agent(&agent_id)
        .await
        .expect("agent lookup should succeed")
        .expect("agent should exist");
    let reused_target_id = reloaded_agent
        .create_sandbox(target_request)
        .await
        .expect("named target should be reused");
    assert_eq!(reused_target_id, target_id);
    assert_eq!(
        second_backend.acquired_images.lock().await.as_slice(),
        &["restored-image".to_string()]
    );
}

#[derive(Default)]
struct RestoreImageTestBackend {
    acquired_images: Arc<AsyncMutex<Vec<String>>>,
}

#[async_trait]
impl ManagedSandboxBackend for RestoreImageTestBackend {
    fn capabilities(&self) -> crate::SandboxBackendCapabilities {
        crate::SandboxBackendCapabilities::default()
    }

    fn is_local(&self) -> bool {
        false
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        static FORMATS: [SnapshotFormat; 1] = [SnapshotFormat::DockerImageTar];
        &FORMATS
    }

    async fn acquire(
        &self,
        request: SandboxRequest,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        self.acquired_images
            .lock()
            .await
            .push(request.spec.image.clone());
        Ok(Arc::new(RestoreImageTestHandle {
            image: request.spec.image,
        }))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("restore-image test backend does not support attachment")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> SandboxResult<SnapshotPayload> {
        Err(anyhow::anyhow!("restore-image test backend does not support suspension").into())
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        // Like the docker backend, a restore boots from a freshly loaded tag
        // rather than the requested image.
        Ok(Arc::new(RestoreImageTestHandle {
            image: "restored-image".to_string(),
        }))
    }
}

struct RestoreImageTestHandle {
    image: String,
}

#[async_trait]
impl ManagedSandboxHandle for RestoreImageTestHandle {
    fn id(&self) -> &str {
        "restore-image-test"
    }

    fn effective_image(&self) -> Option<String> {
        Some(self.image.clone())
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("restore-image test handle does not support exec")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        bail!("restore-image test handle does not support start_process")
    }

    async fn stop(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("restore-image test handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> SandboxResult<SnapshotPayload> {
        Ok(SnapshotPayload {
            format: SnapshotFormat::DockerImageTar,
            bytes: bytes::Bytes::from_static(b"restore-image-test"),
        })
    }
}

#[tokio::test(flavor = "current_thread")]
async fn daytona_sandbox_binding_drives_provider_config() {
    let tempdir = TempDir::new().expect("tempdir");
    let harness = BasicExoHarness::new(local_test_config_with_daytona(tempdir.path()))
        .await
        .expect("harness");

    // No binding yet: resolver returns None so the backend falls back to the spec.
    assert!(
        harness
            .daytona_config_from_binding_for_test()
            .await
            .expect("resolve")
            .is_none()
    );

    let secret_id = crate::vault::global_vault(&harness)
        .await
        .expect("runtime vault")
        .put_secret(PutSecretRequest {
            policy: None,
            name: "DAYTONA_API_KEY".to_string(),
            secret: Secret::Key {
                value: "key-123".to_string(),
            },
        })
        .await
        .expect("secret");
    harness
        .put_binding(Binding::Sandbox {
            name: "daytona".to_string(),
            config: SandboxProviderConfig::Daytona {
                api_key_secret: crate::vault::SecretReference {
                    vault_id: crate::vault::global_vault(&harness)
                        .await
                        .unwrap()
                        .record()
                        .id,
                    secret_id,
                },
                region: Some("experimental".to_string()),
                organization_id: Some("org-1".to_string()),
                api_url: None,
                default_image: crate::default_daytona_image(),
            },
        })
        .await
        .expect("binding");

    let config = harness
        .daytona_config_from_binding_for_test()
        .await
        .expect("resolve")
        .expect("binding present");
    assert_eq!(config.api_key, "key-123");
    assert_eq!(config.target.as_deref(), Some("experimental"));
    assert_eq!(config.organization_id.as_deref(), Some("org-1"));
    assert_eq!(config.api_url, crate::DEFAULT_DAYTONA_API_URL);
}

#[tokio::test]
async fn local_process_sandbox_rejects_disabled_networking() {
    let backend = crate::LocalProcessSandboxBackend::new();
    let result = backend
        .acquire(crate::SandboxRequest {
            policy: crate::SandboxNetworkPolicy::Disabled.into(),
            sandbox_id: "disabled-network".into(),
            scope: crate::ResourceScope::Global,
            provider_state: None,
            spec: crate::SandboxSpec {
                tcp_ports: vec![],
                image: String::new(),
                resources: Default::default(),
                mounts: vec![],
                durable_file_systems: vec![],
                default_workdir: "/tmp".into(),
            },
            lifecycle: crate::SandboxLifecycleConfig::default(),
        })
        .await;
    assert!(
        result
            .err()
            .expect("disabled networking must be rejected")
            .to_string()
            .contains("policy.networking.disabled")
    );
}

/// Cross-provider migration (issue #19): a snapshot captured as a
/// backend-private reference (`daytona-ref`) is restored on a provider that
/// only consumes the portable `docker-image-tar` format. The harness routes
/// the payload through the source backend's `export_portable_snapshot` before
/// handing it to the target.
struct SnapshotMigrationSourceBackend {
    exports: Arc<AsyncMutex<Vec<SnapshotFormat>>>,
}

impl SnapshotMigrationSourceBackend {
    fn new() -> (Self, Arc<AsyncMutex<Vec<SnapshotFormat>>>) {
        let exports = Arc::new(AsyncMutex::new(Vec::new()));
        (
            Self {
                exports: Arc::clone(&exports),
            },
            exports,
        )
    }
}

#[async_trait]
impl ManagedSandboxBackend for SnapshotMigrationSourceBackend {
    fn is_local(&self) -> bool {
        false
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        static FORMATS: [SnapshotFormat; 1] = [SnapshotFormat::DaytonaRef];
        &FORMATS
    }

    async fn acquire(
        &self,
        _request: SandboxRequest,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        Ok(Arc::new(SnapshotMigrationSourceHandle))
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("snapshot-migration source backend does not support attachment")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> crate::Result<SnapshotPayload> {
        bail!("snapshot-migration source backend does not support suspension")
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        _payload: SnapshotPayload,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("snapshot-migration source backend does not support restore")
    }

    async fn export_portable_snapshot(
        &self,
        payload: SnapshotPayload,
    ) -> crate::Result<SnapshotPayload> {
        self.exports.lock().await.push(payload.format.clone());
        Ok(SnapshotPayload {
            format: SnapshotFormat::DockerImageTar,
            bytes: bytes::Bytes::from_static(b"exported-image-tar"),
        })
    }
}

struct SnapshotMigrationSourceHandle;

#[async_trait]
impl ManagedSandboxHandle for SnapshotMigrationSourceHandle {
    fn id(&self) -> &str {
        "snapshot-migration-source"
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("snapshot-migration source handle does not support exec")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        bail!("snapshot-migration source handle does not support start_process")
    }

    async fn stop(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("snapshot-migration source handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> crate::Result<SnapshotPayload> {
        // The shape of a Daytona snapshot: a JSON manifest naming the
        // provider-side snapshot, not the bytes themselves.
        Ok(SnapshotPayload {
            format: SnapshotFormat::DaytonaRef,
            bytes: bytes::Bytes::from_static(br#"{"snapshot_name":"exo-snap-test"}"#),
        })
    }
}

/// Restores the migration test's target backend received: (format, bytes).
type RestoredSnapshots = Arc<AsyncMutex<Vec<(SnapshotFormat, Vec<u8>)>>>;

/// Stand-in for the local Docker backend: consumes only `docker-image-tar`
/// payloads and records the bytes it is asked to restore from.
struct SnapshotMigrationTargetBackend {
    restored: RestoredSnapshots,
}

#[async_trait]
impl ManagedSandboxBackend for SnapshotMigrationTargetBackend {
    fn is_local(&self) -> bool {
        true
    }

    fn consumable_snapshot_formats(&self) -> &[SnapshotFormat] {
        static FORMATS: [SnapshotFormat; 1] = [SnapshotFormat::DockerImageTar];
        &FORMATS
    }

    async fn acquire(
        &self,
        _request: SandboxRequest,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("snapshot-migration target backend does not support acquire")
    }

    async fn attach(
        &self,
        _request: SandboxRequest,
        _attachment: SandboxAttachment,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        bail!("snapshot-migration target backend does not support attachment")
    }

    async fn suspend(
        &self,
        _request: SandboxRequest,
        _kind: crate::SnapshotKind,
    ) -> crate::Result<SnapshotPayload> {
        bail!("snapshot-migration target backend does not support suspension")
    }

    async fn acquire_from_snapshot(
        &self,
        _request: SandboxRequest,
        payload: SnapshotPayload,
    ) -> crate::Result<Arc<dyn ManagedSandboxHandle>> {
        self.restored
            .lock()
            .await
            .push((payload.format, payload.bytes.to_vec()));
        Ok(Arc::new(SnapshotMigrationTargetHandle))
    }
}

struct SnapshotMigrationTargetHandle;

#[async_trait]
impl ManagedSandboxHandle for SnapshotMigrationTargetHandle {
    fn id(&self) -> &str {
        "snapshot-migration-target"
    }

    async fn exec(&self, _command: &SandboxCommand) -> crate::Result<SandboxCommandOutput> {
        bail!("snapshot-migration target handle does not support exec")
    }

    async fn start_process(&self, _command: &SandboxCommand) -> crate::Result<SandboxProcessParts> {
        bail!("snapshot-migration target handle does not support start_process")
    }

    async fn stop(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn detach(&self) -> crate::Result<SandboxAttachment> {
        bail!("snapshot-migration target handle does not support detachment")
    }

    async fn snapshot(&self, _kind: crate::SnapshotKind) -> crate::Result<SnapshotPayload> {
        bail!("snapshot-migration target handle does not support snapshots")
    }
}

fn snapshot_migration_create_request(provider: SandboxProvider) -> CreateSandboxRequest {
    CreateSandboxRequest {
        tcp_ports: vec![],
        name: None,
        provider,
        image: "migration-image".to_string(),
        resources: Default::default(),
        default_workdir: Some("/".to_string()),
        file_system_mounts: None,
        durable_file_systems: None,
        policy: None,
        enable_networking: Some(true),
        idle_seconds: Some(60),
    }
}

#[tokio::test]
async fn cross_provider_restore_exports_the_snapshot_through_the_source_backend()
-> crate::Result<()> {
    let temp = TempDir::new()?;
    let (source, exports) = SnapshotMigrationSourceBackend::new();
    let target = SnapshotMigrationTargetBackend {
        restored: Arc::new(AsyncMutex::new(Vec::new())),
    };
    let restored = Arc::clone(&target.restored);
    let mut config = local_test_config(temp.path());
    config.sandbox_backends = vec![
        SandboxBackendRegistration::from_backend(SandboxProvider::Daytona, Arc::new(source)),
        SandboxBackendRegistration::from_backend(SandboxProvider::Docker, Arc::new(target)),
    ];
    config.sandbox_default = SandboxProvider::Daytona;
    let harness = BasicExoHarness::new(config).await?;
    let agent = harness
        .new_agent(NewAgentRequest {
            slug: "migration".into(),
            name: "Migration".into(),
            vaults: vec![],
        })
        .await?;
    let thread = agent.new_conversation(Default::default()).await?;

    // Capture a snapshot on the "Daytona" source backend.
    let sandbox_id = thread
        .create_sandbox(snapshot_migration_create_request(SandboxProvider::Daytona))
        .await?;
    let snapshot_id = thread
        .snapshot_sandbox(sandbox_id.clone(), crate::SnapshotKind::Filesystem)
        .await?;

    // Teleport to the "Docker" target: the harness must ask the source
    // backend for a portable export before the restore.
    thread
        .start_sandbox(StartSandboxRequest {
            id: sandbox_id.clone(),
            snapshot_id: Some(snapshot_id),
            idle_seconds: None,
            provider: Some(SandboxProvider::Docker),
        })
        .await?;

    assert_eq!(
        exports.lock().await.as_slice(),
        &[SnapshotFormat::DaytonaRef],
        "the source backend should export exactly once, from the DaytonaRef payload"
    );
    let restored = restored.lock().await;
    assert_eq!(
        restored.as_slice(),
        &[(
            SnapshotFormat::DockerImageTar,
            b"exported-image-tar".to_vec()
        )],
        "the target backend should receive the exported portable payload"
    );
    Ok(())
}
