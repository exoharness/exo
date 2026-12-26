use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use tokio_util::compat::{FuturesAsyncReadCompatExt, FuturesAsyncWriteCompatExt};

use crate::{
    FirecrackerConfig, FirecrackerRequest, FirecrackerSandboxBackend, ManagedSandboxBackend,
    ManagedSandboxHandle, SandboxCommand, SandboxCommandOutput, SandboxProcessParts,
    SandboxRequest, SnapshotFormat, SnapshotPayload,
};

const MAX_EGRESS_LISTENERS: usize = 256;
const MAX_BRIDGE_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub(super) const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_INPUT_QUEUE_DEPTH: usize = 16;
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum FirecrackerBridgeRequest {
    EgressCreate {
        networking: crate::SandboxNetworkPolicy,
        listen: Option<crate::EgressListenConfig>,
    },
    EgressBind {
        listener_id: String,
        source: std::net::Ipv4Addr,
    },
    EgressUpdate {
        listener_id: String,
        policy: crate::EgressPolicy,
    },
    EgressAccept {
        listener_id: String,
        tls: bool,
    },
    EgressClose {
        listener_id: String,
    },
    MaterializeResources {
        config: FirecrackerConfig,
        request: crate::resources::MaterializeResourcesRequest,
    },
    RemoveResources {
        config: FirecrackerConfig,
        agent: crate::AgentId,
        thread: crate::ThreadId,
    },
    ResolveImage {
        config: FirecrackerConfig,
        image: String,
    },
    Acquire {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
    },
    Exec {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
        command: SandboxCommand,
    },
    StartProcess {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
        command: SandboxCommand,
    },
    ConnectTcp {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
        port: u16,
    },
    IsRunning {
        config: FirecrackerConfig,
        request: SandboxRequest,
    },
    Stop {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
    },
    Fork {
        config: FirecrackerConfig,
        source: FirecrackerRequest,
        target: Box<FirecrackerRequest>,
    },
    AcquireFromSnapshot {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
        format: SnapshotFormat,
        payload: String,
    },
    DeleteSnapshot {
        config: FirecrackerConfig,
        format: SnapshotFormat,
        payload: String,
    },
    Snapshot {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
        kind: crate::SnapshotKind,
    },
    Suspend {
        config: FirecrackerConfig,
        request: SandboxRequest,
        kind: crate::SnapshotKind,
    },
    Terminate {
        config: FirecrackerConfig,
        request: FirecrackerRequest,
    },
}

impl FirecrackerBridgeRequest {
    fn is_stream(&self) -> bool {
        matches!(
            self,
            Self::EgressAccept { .. } | Self::StartProcess { .. } | Self::ConnectTcp { .. }
        )
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum FirecrackerBridgeResponse {
    Egress {
        listener_id: String,
        endpoints: crate::SandboxEgressProxy,
    },
    Image(crate::ResolvedSandboxImage),
    Resources {
        mounts: Vec<crate::FileSystemMount>,
    },
    Running {
        running: Option<bool>,
    },
    Handle {
        id: String,
        provider_state: Option<Value>,
        effective_image: Option<String>,
        source_ipv4: Option<std::net::Ipv4Addr>,
    },
    Exec {
        output: SandboxCommandOutput,
    },
    Snapshot {
        format: SnapshotFormat,
        payload: String,
    },
    Unit,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum FirecrackerBridgeClientFrame {
    Request {
        id: u64,
        request: Box<FirecrackerBridgeRequest>,
    },
    StreamInput {
        id: u64,
        data: String,
    },
    StreamInputClosed {
        id: u64,
    },
    StreamCancel {
        id: u64,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirecrackerBridgeStreamChannel {
    Stdout,
    Stderr,
    Tcp,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum FirecrackerBridgeServerFrame {
    Response {
        id: u64,
        result: std::result::Result<FirecrackerBridgeResponse, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<crate::SandboxFailure>,
    },
    StreamOpened {
        id: u64,
    },
    StreamData {
        id: u64,
        channel: FirecrackerBridgeStreamChannel,
        data: String,
    },
    StreamClosed {
        id: u64,
        channel: FirecrackerBridgeStreamChannel,
    },
    ProcessExited {
        id: u64,
        exit_code: i32,
    },
    StreamError {
        id: u64,
        message: String,
    },
}

enum BridgeStreamInput {
    Data(Vec<u8>),
    Closed,
    Cancel,
}

#[derive(Default)]
struct BridgeBackendCache {
    egress: Mutex<HashMap<String, Arc<dyn crate::egress::EgressTransport>>>,
    backends: Mutex<HashMap<FirecrackerConfig, Arc<FirecrackerSandboxBackend>>>,
}

impl BridgeBackendCache {
    async fn egress(&self, id: &str) -> Result<Arc<dyn crate::egress::EgressTransport>> {
        self.egress
            .lock()
            .await
            .get(id)
            .cloned()
            .context("egress listener not found")
    }

    async fn backend(&self, config: FirecrackerConfig) -> Result<Arc<FirecrackerSandboxBackend>> {
        let mut backends = self.backends.lock().await;
        if let Some(backend) = backends.get(&config) {
            return Ok(Arc::clone(backend));
        }
        #[cfg(target_os = "linux")]
        {
            let config = config.clone();
            tokio::task::spawn_blocking(move || super::firecracker::lima_storage::prepare(&config))
                .await??;
        }
        let backend = Arc::new(FirecrackerSandboxBackend::new(config.clone()).await?);
        // The backend exclusively owns its state root. This first reap removes
        // every manifest left by a crashed prior bridge before serving a new
        // acquire; later reaps use the persisted idle leases.
        if let Err(error) = backend.reap_expired().await {
            tracing::warn!(%error, "failed reaping expired Firecracker machines at backend startup");
        }
        backends.insert(config, Arc::clone(&backend));
        Ok(backend)
    }

    async fn acquire(
        &self,
        config: FirecrackerConfig,
        request: FirecrackerRequest,
    ) -> crate::SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        let backend = self.backend(config).await?;
        self.acquire_on(&backend, request).await
    }

    async fn acquire_on(
        &self,
        backend: &FirecrackerSandboxBackend,
        request: FirecrackerRequest,
    ) -> crate::SandboxResult<Arc<dyn ManagedSandboxHandle>> {
        let endpoints = request.egress_proxy;
        let handle = backend.acquire_request(request).await?;
        self.track_egress(backend, handle.as_ref(), endpoints)
            .await?;
        Ok(handle)
    }

    async fn track_egress(
        &self,
        backend: &FirecrackerSandboxBackend,
        handle: &dyn ManagedSandboxHandle,
        endpoints: Option<crate::SandboxEgressProxy>,
    ) -> Result<()> {
        if let Some(endpoints) = endpoints {
            let transport = self
                .egress
                .lock()
                .await
                .values()
                .find(|transport| transport.endpoints() == endpoints && !transport.is_closed())
                .cloned()
                .context("sandbox egress listener is no longer available")?;
            backend.track_egress(handle, transport).await?;
        }
        Ok(())
    }
}

type BridgeWriter = Arc<Mutex<tokio::io::Stdout>>;
type BridgeStreams = Arc<Mutex<HashMap<u64, mpsc::Sender<BridgeStreamInput>>>>;

pub async fn run_firecracker_bridge() -> Result<Option<i32>> {
    let writer = Arc::new(Mutex::new(tokio::io::stdout()));
    let streams = Arc::new(Mutex::new(HashMap::new()));
    let backends = Arc::new(BridgeBackendCache::default());
    let mut reader = tokio::io::stdin();

    loop {
        let frame = match read_frame::<FirecrackerBridgeClientFrame>(&mut reader).await {
            Ok(frame) => frame,
            Err(error) if is_unexpected_eof(&error) => break,
            Err(error) => return Err(error),
        };
        match frame {
            FirecrackerBridgeClientFrame::Request { id, request } if request.is_stream() => {
                let writer = Arc::clone(&writer);
                let streams = Arc::clone(&streams);
                let backends = Arc::clone(&backends);
                tokio::spawn(async move {
                    let result = open_stream(id, *request, &backends, &streams, &writer).await;
                    if let Err(error) = result {
                        streams.lock().await.remove(&id);
                        if let Err(send_error) = send_server_frame(
                            &writer,
                            &FirecrackerBridgeServerFrame::StreamError {
                                id,
                                message: format!("{error:#}"),
                            },
                        )
                        .await
                        {
                            tracing::debug!(%send_error, id, "failed to send Firecracker bridge stream error");
                        }
                    }
                });
            }
            FirecrackerBridgeClientFrame::Request { id, request } => {
                let writer = Arc::clone(&writer);
                let backends = Arc::clone(&backends);
                tokio::spawn(async move {
                    let result = handle_request(*request, &backends).await;
                    let failure = result
                        .as_ref()
                        .err()
                        .and_then(crate::SandboxError::failure)
                        .cloned();
                    let frame = FirecrackerBridgeServerFrame::Response {
                        id,
                        result: result.map_err(|error| format!("{error:#}")),
                        failure,
                    };
                    if let Err(error) = send_server_frame(&writer, &frame).await {
                        // A response can exceed the frame limit (eg. exec
                        // output whose JSON escaping outgrows 16 MiB). The
                        // client has no request timeout — long execs must be
                        // allowed to run — so a silently dropped response
                        // would hang it forever. write_frame checks the size
                        // before writing any bytes, so the pipe is still
                        // consistent and this small error frame can answer
                        // the request in-band. If even it fails, the pipe is
                        // broken and the client fails every pending request.
                        let fallback = FirecrackerBridgeServerFrame::Response {
                            id,
                            failure: None,
                            result: Err(format!(
                                "sending Firecracker bridge response failed: {error:#}"
                            )),
                        };
                        if let Err(fallback_error) = send_server_frame(&writer, &fallback).await {
                            tracing::debug!(%fallback_error, id, "failed to send Firecracker bridge response fallback");
                        }
                    }
                });
            }
            FirecrackerBridgeClientFrame::StreamInput { id, data } => {
                send_stream_input(&streams, id, BridgeStreamInput::Data(BASE64.decode(data)?))
                    .await;
            }
            FirecrackerBridgeClientFrame::StreamInputClosed { id } => {
                send_stream_input(&streams, id, BridgeStreamInput::Closed).await;
            }
            FirecrackerBridgeClientFrame::StreamCancel { id } => {
                send_stream_input(&streams, id, BridgeStreamInput::Cancel).await;
            }
            FirecrackerBridgeClientFrame::Shutdown => break,
        }
    }

    let streams = std::mem::take(&mut *streams.lock().await);
    for (_, sender) in streams {
        if sender.send(BridgeStreamInput::Cancel).await.is_err() {
            tracing::debug!("Firecracker bridge stream already closed during shutdown");
        }
    }
    let backends = backends
        .backends
        .lock()
        .await
        .values()
        .cloned()
        .collect::<Vec<_>>();
    for backend in backends {
        if let Err(error) = backend.shutdown_external_filesystems().await {
            tracing::warn!(%error, "shutting down Firecracker external filesystems");
        }
    }
    Ok(None)
}

async fn send_stream_input(streams: &BridgeStreams, id: u64, input: BridgeStreamInput) {
    let sender = streams.lock().await.get(&id).cloned();
    if let Some(sender) = sender
        && sender.send(input).await.is_err()
    {
        streams.lock().await.remove(&id);
    }
}

async fn handle_request(
    request: FirecrackerBridgeRequest,
    backends: &BridgeBackendCache,
) -> crate::SandboxResult<FirecrackerBridgeResponse> {
    match request {
        FirecrackerBridgeRequest::EgressCreate { networking, listen } => {
            let mut listeners = backends.egress.lock().await;
            listeners.retain(|_, listener| !listener.is_closed());
            if listeners.len() >= MAX_EGRESS_LISTENERS {
                return Err(anyhow::anyhow!("too many egress listeners").into());
            }
            let listener: Arc<dyn crate::egress::EgressTransport> =
                Arc::new(super::firecracker::native_egress_transport(&networking, listen).await?);
            let endpoints = listener.endpoints();
            let listener_id = uuid::Uuid::new_v4().to_string();
            listeners.insert(listener_id.clone(), listener);
            Ok(FirecrackerBridgeResponse::Egress {
                listener_id,
                endpoints,
            })
        }
        FirecrackerBridgeRequest::EgressBind {
            listener_id,
            source,
        } => {
            backends
                .egress(&listener_id)
                .await?
                .bind_source(source)
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::EgressUpdate {
            listener_id,
            policy,
        } => {
            backends
                .egress(&listener_id)
                .await?
                .update_policy(&policy)
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::EgressClose { listener_id } => {
            if let Some(listener) = backends.egress.lock().await.remove(&listener_id) {
                listener.close();
            }
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::EgressAccept { .. } => {
            return Err(anyhow::anyhow!("egress accept requires a stream").into());
        }

        FirecrackerBridgeRequest::MaterializeResources { config, request } => {
            let mounts = backends
                .backend(config)
                .await?
                .materialize_resources(request)
                .await?;
            Ok(FirecrackerBridgeResponse::Resources { mounts })
        }
        FirecrackerBridgeRequest::RemoveResources {
            config,
            agent,
            thread,
        } => {
            backends
                .backend(config)
                .await?
                .remove_thread_resources(agent, thread)
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::ResolveImage { config, image } => {
            Ok(FirecrackerBridgeResponse::Image(
                backends
                    .backend(config)
                    .await?
                    .resolve_image(&image)
                    .await?,
            ))
        }
        FirecrackerBridgeRequest::Acquire { config, request } => {
            let backend = backends.backend(config).await?;
            let handle = backends.acquire_on(&backend, request).await?;
            let source_ipv4 = backend.egress_source(handle.as_ref()).await?;
            Ok(FirecrackerBridgeResponse::Handle {
                id: handle.id().to_string(),
                provider_state: handle.provider_state(),
                effective_image: handle.effective_image(),
                source_ipv4,
            })
        }
        FirecrackerBridgeRequest::Exec {
            config,
            request,
            command,
        } => Ok(FirecrackerBridgeResponse::Exec {
            output: backends
                .acquire(config, request)
                .await?
                .exec(&command)
                .await?,
        }),
        FirecrackerBridgeRequest::IsRunning { config, request } => {
            Ok(FirecrackerBridgeResponse::Running {
                running: backends
                    .backend(config)
                    .await?
                    .is_running_request(&request)
                    .await?,
            })
        }
        FirecrackerBridgeRequest::Stop { config, request } => {
            backends
                .backend(config)
                .await?
                .stop_request(request.sandbox)
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::Fork {
            config,
            source,
            target,
        } => {
            let handle = backends
                .backend(config)
                .await?
                .fork_sandbox(source.sandbox, target.sandbox)
                .await?;
            Ok(FirecrackerBridgeResponse::Handle {
                id: handle.id().to_string(),
                provider_state: handle.provider_state(),
                effective_image: handle.effective_image(),
                source_ipv4: None,
            })
        }
        FirecrackerBridgeRequest::AcquireFromSnapshot {
            config,
            request,
            format,
            payload,
        } => {
            let payload = BASE64
                .decode(payload)
                .context("decoding Firecracker snapshot bridge payload")?;
            let backend = backends.backend(config).await?;
            let endpoints = request.egress_proxy;
            let cleanup_request = request.sandbox.clone();
            let payload = SnapshotPayload {
                format,
                bytes: payload.into(),
            };
            let filesystem = payload.format == SnapshotFormat::FirecrackerFilesystemRef;
            let handle: Arc<dyn ManagedSandboxHandle> = if filesystem {
                Arc::new(
                    backend
                        .acquire_filesystem_request(request, payload, None)
                        .await?,
                )
            } else {
                backend
                    .acquire_from_snapshot(request.sandbox, payload)
                    .await?
            };
            let connected = async {
                backends
                    .track_egress(&backend, handle.as_ref(), endpoints)
                    .await?;
                backend.egress_source(handle.as_ref()).await
            }
            .await;
            let source_ipv4 = match connected {
                Ok(source) => source,
                Err(error) => {
                    if filesystem {
                        return match backend.terminate(cleanup_request).await {
                            Ok(()) => Err(error.into()),
                            Err(cleanup) => Err(error
                                .context(format!("filesystem restore cleanup failed: {cleanup:#}"))
                                .into()),
                        };
                    }
                    return Err(error.into());
                }
            };
            Ok(FirecrackerBridgeResponse::Handle {
                id: handle.id().to_string(),
                provider_state: handle.provider_state(),
                effective_image: handle.effective_image(),
                source_ipv4,
            })
        }
        FirecrackerBridgeRequest::Snapshot {
            config,
            request,
            kind,
        } => {
            let snapshot = backends
                .acquire(config, request)
                .await?
                .snapshot(kind)
                .await?;
            Ok(FirecrackerBridgeResponse::Snapshot {
                format: snapshot.format,
                payload: BASE64.encode(snapshot.bytes),
            })
        }
        FirecrackerBridgeRequest::Suspend {
            config,
            request,
            kind,
        } => {
            let snapshot = backends
                .backend(config)
                .await?
                .suspend(request, kind)
                .await?;
            Ok(FirecrackerBridgeResponse::Snapshot {
                format: snapshot.format,
                payload: BASE64.encode(snapshot.bytes),
            })
        }
        FirecrackerBridgeRequest::DeleteSnapshot {
            config,
            format,
            payload,
        } => {
            backends
                .backend(config)
                .await?
                .delete_snapshot(SnapshotPayload {
                    format,
                    bytes: BASE64.decode(payload).map_err(anyhow::Error::from)?.into(),
                })
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::Terminate { config, request } => {
            backends
                .backend(config)
                .await?
                .terminate(request.sandbox)
                .await?;
            Ok(FirecrackerBridgeResponse::Unit)
        }
        FirecrackerBridgeRequest::StartProcess { .. }
        | FirecrackerBridgeRequest::ConnectTcp { .. } => {
            return Err(
                anyhow::anyhow!("streaming Firecracker request reached the RPC handler").into(),
            );
        }
    }
}

async fn open_stream(
    id: u64,
    request: FirecrackerBridgeRequest,
    backends: &BridgeBackendCache,
    streams: &BridgeStreams,
    writer: &BridgeWriter,
) -> Result<()> {
    let (input_sender, input_receiver) = mpsc::channel(STREAM_INPUT_QUEUE_DEPTH);
    if streams.lock().await.insert(id, input_sender).is_some() {
        bail!("duplicate Firecracker bridge stream id {id}");
    }
    match request {
        FirecrackerBridgeRequest::EgressAccept { listener_id, tls } => {
            let listener = backends.egress(&listener_id).await?;
            let mut input_receiver = input_receiver;
            let stream = tokio::select! {
                stream = listener.accept(tls) => stream?,
                _ = input_receiver.recv() => { streams.lock().await.remove(&id); return Ok(()); }
            };
            send_server_frame(writer, &FirecrackerBridgeServerFrame::StreamOpened { id }).await?;
            proxy_tcp(id, stream, input_receiver, writer).await?;
        }

        FirecrackerBridgeRequest::StartProcess {
            config,
            request,
            command,
        } => {
            let parts = backends
                .acquire(config, request)
                .await?
                .start_process(&command)
                .await?;
            send_server_frame(writer, &FirecrackerBridgeServerFrame::StreamOpened { id }).await?;
            proxy_process(id, parts, input_receiver, writer).await?;
        }
        FirecrackerBridgeRequest::ConnectTcp {
            config,
            request,
            port,
        } => {
            let stream = backends
                .acquire(config, request)
                .await?
                .connect_tcp(port)
                .await?
                .context("Firecracker sandbox does not support TCP connections")?;
            send_server_frame(writer, &FirecrackerBridgeServerFrame::StreamOpened { id }).await?;
            proxy_tcp(id, stream, input_receiver, writer).await?;
        }
        _ => bail!("non-streaming Firecracker request reached the stream handler"),
    }
    streams.lock().await.remove(&id);
    Ok(())
}

async fn proxy_process(
    id: u64,
    parts: SandboxProcessParts,
    mut input_receiver: mpsc::Receiver<BridgeStreamInput>,
    writer: &BridgeWriter,
) -> Result<()> {
    let SandboxProcessParts {
        control: _control,
        stdout,
        stderr,
        stdin,
        mut wait,
    } = parts;
    let stdout_task = tokio::spawn(copy_output(
        id,
        FirecrackerBridgeStreamChannel::Stdout,
        stdout.compat(),
        Arc::clone(writer),
    ));
    let stderr_task = tokio::spawn(copy_output(
        id,
        FirecrackerBridgeStreamChannel::Stderr,
        stderr.compat(),
        Arc::clone(writer),
    ));
    let mut stdin = stdin.compat_write();
    let exit_code = loop {
        tokio::select! {
            result = wait.as_mut() => break result?,
            input = input_receiver.recv() => match input {
                Some(BridgeStreamInput::Data(data)) => {
                    stdin.write_all(&data).await?;
                    stdin.flush().await?;
                }
                Some(BridgeStreamInput::Closed) => stdin.shutdown().await?,
                Some(BridgeStreamInput::Cancel) | None => {
                    stdout_task.abort();
                    stderr_task.abort();
                    return Ok(());
                }
            }
        }
    };
    match tokio::time::timeout(OUTPUT_DRAIN_GRACE, async {
        stdout_task
            .await
            .context("joining Firecracker stdout bridge")??;
        stderr_task
            .await
            .context("joining Firecracker stderr bridge")??;
        Result::<()>::Ok(())
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            // A background guest child may retain inherited descriptors after the
            // requested process exits. The caller already has the terminal status.
        }
    }
    send_server_frame(
        writer,
        &FirecrackerBridgeServerFrame::ProcessExited { id, exit_code },
    )
    .await
}

async fn copy_output(
    id: u64,
    channel: FirecrackerBridgeStreamChannel,
    mut source: impl tokio::io::AsyncRead + Unpin,
    writer: BridgeWriter,
) -> Result<()> {
    let mut buffer = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        let read = source.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        send_server_frame(
            &writer,
            &FirecrackerBridgeServerFrame::StreamData {
                id,
                channel,
                data: BASE64.encode(&buffer[..read]),
            },
        )
        .await?;
    }
    send_server_frame(
        &writer,
        &FirecrackerBridgeServerFrame::StreamClosed { id, channel },
    )
    .await
}

async fn proxy_tcp(
    id: u64,
    stream: crate::BoxSandboxTcpStream,
    mut input_receiver: mpsc::Receiver<BridgeStreamInput>,
    writer: &BridgeWriter,
) -> Result<()> {
    let (mut reader, mut writer_half) = tokio::io::split(stream);
    let mut buffer = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        tokio::select! {
            read = reader.read(&mut buffer) => {
                let read = read?;
                if read == 0 {
                    send_server_frame(
                        writer,
                        &FirecrackerBridgeServerFrame::StreamClosed {
                            id,
                            channel: FirecrackerBridgeStreamChannel::Tcp,
                        },
                    )
                    .await?;
                    return Ok(());
                }
                send_server_frame(
                    writer,
                    &FirecrackerBridgeServerFrame::StreamData {
                        id,
                        channel: FirecrackerBridgeStreamChannel::Tcp,
                        data: BASE64.encode(&buffer[..read]),
                    },
                )
                .await?;
            }
            input = input_receiver.recv() => match input {
                Some(BridgeStreamInput::Data(data)) => {
                    writer_half.write_all(&data).await?;
                    writer_half.flush().await?;
                }
                Some(BridgeStreamInput::Closed) => writer_half.shutdown().await?,
                Some(BridgeStreamInput::Cancel) | None => return Ok(()),
            }
        }
    }
}

async fn send_server_frame(
    writer: &BridgeWriter,
    frame: &FirecrackerBridgeServerFrame,
) -> Result<()> {
    write_frame(&mut *writer.lock().await, frame).await
}

fn is_unexpected_eof(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == ErrorKind::UnexpectedEof)
}

pub async fn write_frame<T: Serialize>(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    value: &T,
) -> Result<()> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_BRIDGE_FRAME_BYTES {
        bail!("Firecracker bridge request exceeds {MAX_BRIDGE_FRAME_BYTES} bytes");
    }
    writer.write_u64(payload.len() as u64).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<T: DeserializeOwned>(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Result<T> {
    let length = reader.read_u64().await?;
    let length = usize::try_from(length).context("Firecracker bridge frame length overflows")?;
    if length > MAX_BRIDGE_FRAME_BYTES {
        bail!("Firecracker bridge response exceeds {MAX_BRIDGE_FRAME_BYTES} bytes");
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload).map_err(|error| anyhow!(error))
}
