use std::{net::TcpListener, ops::Bound, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use exo_managed_agents::{
    AgentBackend,
    http::{RuntimeClient, protocol::*},
};
use exoharness::{
    AgentHandle, AgentId, BasicExoHarness, EventData, ExoHarness, ThreadHandle, TurnHandle,
};
use futures::StreamExt;
use tokio::sync::Semaphore;

use crate::execution_tracing::TurnExecutionTrace;
use crate::harness::HarnessTurnKey;
use crate::harness_executor::{ExecutorStreamMode, HarnessExecutor};
use crate::http_service::{RuntimeHttpService, server};
use crate::{
    AgentConfig, AgentHarnessKind, ConversationConfig, CreateAgentRequest, HttpProvider,
    LocalProvider, Runtime, SandboxProvider, SendRequest,
};

struct ControlledExecutor(Arc<Semaphore>);

#[async_trait]
impl HarnessExecutor for ControlledExecutor {
    fn name(&self) -> &'static str {
        "basic"
    }

    fn agent_config(
        &self,
        definition: &exo_managed_agents::AgentDefinition,
    ) -> Result<AgentConfig> {
        crate::managed_agents::agent_config(definition, SandboxProvider::LocalProcess, None, None)
    }

    async fn resolve_thread_harness(
        &self,
        thread: &dyn ThreadHandle,
        config: &AgentConfig,
        harness: &str,
    ) -> Result<crate::ConversationHarnessConfig> {
        crate::native::config::resolve_thread_harness(thread, config, harness).await
    }

    async fn execute_turn(
        &self,
        _: &dyn AgentHandle,
        thread: Arc<dyn ThreadHandle>,
        turn: Arc<dyn TurnHandle>,
        _: &AgentConfig,
        config: &ConversationConfig,
        request: &SendRequest,
        stream: ExecutorStreamMode<'_>,
        _: Option<&dyn TurnExecutionTrace>,
    ) -> Result<()> {
        crate::permissions::authorize(
            thread.as_ref(),
            turn.as_ref(),
            config.permissions.for_tool("test_tool"),
            None,
            None,
            false,
            &exoharness::ToolRequest {
                function_name: "test_tool".into(),
                namespace: None,
                arguments: serde_json::from_value(serde_json::json!({"value": 42}))?,
            },
            stream,
        )
        .await?;
        self.0.acquire().await?.forget();
        if request.input.is_empty() {
            return Err(anyhow::anyhow!("test execution failure").context("dispatching test turn"));
        }
        if let ExecutorStreamMode::Enabled(stream) = stream {
            stream.send(Ok(crate::ExecutionStreamEvent::Chunk(Box::new(
                lingua::UniversalStreamChunk::new(
                    Some("test-chunk".into()),
                    None,
                    vec![],
                    None,
                    None,
                ),
            ))))?;
        }
        turn.add_events(vec![EventData::Messages {
            messages: request.input.clone(),
            usage: None,
            response_id: None,
        }])
        .await?;
        Ok(())
    }
}

struct Fixture {
    runtime: Arc<Runtime>,
    client: RuntimeClient,
    agent_id: AgentId,
    release: Arc<Semaphore>,
    server: actix_web::dev::ServerHandle,
}

impl Fixture {
    async fn new() -> Result<Self> {
        Self::with_scope(false).await
    }

    async fn with_scope(scoped: bool) -> Result<Self> {
        let state: Arc<dyn ExoHarness> = Arc::new(
            BasicExoHarness::in_memory(crate::test_support::local_test_config("unused-http-test"))
                .await?,
        );

        let release = Arc::new(Semaphore::new(0));
        let provider =
            LocalProvider::new(state, Arc::new(ControlledExecutor(Arc::clone(&release))));
        let runtime = Arc::new(Runtime::new(provider, None));
        let agent = runtime
            .create_agent(CreateAgentRequest {
                enable_agent_tool_creation: false,
                model: "test-model".into(),
                ..crate::test_support::agent_request("http-test", AgentHarnessKind::Basic)
            })
            .await?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let client = RuntimeClient::new(&format!("http://{}/exo", listener.local_addr()?))?
            .with_bearer_token("test-token".into());
        let mut service = RuntimeHttpService::new(Arc::clone(&runtime), Some("test-token"))?;
        if scoped {
            service = service.for_agent(agent.record().id);
        }
        let server = server(listener, Arc::new(service))?;
        let handle = server.handle();
        actix_web::rt::spawn(server);
        Ok(Self {
            runtime,
            client,
            agent_id: agent.record().id,
            release,
            server: handle,
        })
    }

    async fn stop(self) -> Result<()> {
        self.runtime.shutdown().await?;
        self.server.stop(false).await;
        Ok(())
    }
}

#[actix_web::test]
async fn malformed_optional_thread_bodies_are_rejected() -> Result<()> {
    let f = Fixture::new().await?;
    let client = reqwest::Client::new();
    let create_url = f
        .client
        .endpoint()
        .join(&format!("agent/{}/thread", f.agent_id))?;
    let response = client
        .post(create_url.as_str())
        .bearer_auth("test-token")
        .header("content-type", "application/json")
        .body(r#"{"environment":{"name":"test","config":{"provider":"docker","image":"test","file_system_mounts":[{"host_path":"/tmp","mount_path":"/data","mode":"read_write"}]}}}"#)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);

    let response = client
        .post(create_url.as_str())
        .bearer_auth("test-token")
        .send()
        .await?;
    assert!(response.status().is_success());
    let thread = response.json::<CreateThreadResult>().await?.thread;
    let response = client
        .post(format!("{create_url}/{}/fork", thread.id))
        .bearer_auth("test-token")
        .header("content-type", "application/json")
        .body(r#"{"thread_name":123}"#)
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let agent = f
        .runtime
        .exoharness_handle()
        .get_agent(&f.agent_id)
        .await?
        .context("agent")?;
    assert_eq!(
        agent.list_threads(Default::default()).await?.threads.len(),
        1
    );
    f.stop().await
}

#[actix_web::test]
async fn optional_thread_body_accepts_more_than_two_mebibytes() -> Result<()> {
    let f = Fixture::new().await?;
    let create_url = f
        .client
        .endpoint()
        .join(&format!("agent/{}/thread", f.agent_id))?;
    let body = format!("{{}}{}", " ".repeat(2 * 1024 * 1024));
    let response = reqwest::Client::new()
        .post(create_url.as_str())
        .bearer_auth("test-token")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await?;
    assert!(response.status().is_success(), "{}", response.status());
    let response = reqwest::Client::new()
        .post(f.client.endpoint().join("agent")?)
        .bearer_auth("test-token")
        .header("content-type", "application/json")
        .body(format!("{{}}{}", " ".repeat(2 * 1024 * 1024)))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    f.stop().await
}

#[actix_web::test]
async fn shared_routes_preserve_native_error_bodies_and_method_handling() -> Result<()> {
    let f = Fixture::new().await?;
    let client = reqwest::Client::new();
    let response = client
        .get(
            f.client
                .endpoint()
                .join(&format!("agent/{}/artifact", exoharness::Uuid7::now()))?,
        )
        .bearer_auth("test-token")
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(response.text().await?, "agent not found");
    let response = client
        .delete(f.client.endpoint().join("identity")?)
        .bearer_auth("test-token")
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    let response = client
        .post(
            f.client
                .endpoint()
                .join(&format!("agent/{}/thread", f.agent_id))?,
        )
        .bearer_auth("test-token")
        .header("content-type", "Application/JSON; charset=utf-8")
        .body("{}")
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    f.stop().await
}

#[actix_web::test]
async fn http_provider_auth_handles_and_exclusive_history_cursors() -> Result<()> {
    let f = Fixture::new().await?;
    for token in [None, Some("wrong-token")] {
        let mut client = RuntimeClient::new(f.client.endpoint().as_str())?;
        if let Some(token) = token {
            client = client.with_bearer_token(token.into());
        }
        assert!(
            client
                .list_agents(None)
                .await
                .unwrap_err()
                .to_string()
                .contains("401")
        );
    }
    let provider = HttpProvider::new(f.client.clone());
    let agents = provider.exoharness().list_agents().await?;
    assert_eq!(agents.len(), 1);
    let remote_agent = &agents[0];
    assert_eq!(remote_agent.record().id, f.agent_id);
    let thread = remote_agent.new_thread(Default::default()).await?;
    let id = thread.record().id;
    let fetched = f
        .client
        .get_thread(f.agent_id, id)
        .await?
        .context("direct thread lookup")?;
    assert_eq!(fetched.agent.id, f.agent_id);
    assert_eq!(fetched.thread.id, id);
    assert_eq!(
        remote_agent
            .get_thread(&id)
            .await?
            .context("remote thread lookup")?
            .record()
            .id,
        id
    );
    let missing = exoharness::Uuid7::now();
    assert!(f.client.get_thread(f.agent_id, missing).await?.is_none());
    assert!(remote_agent.get_thread(&missing).await?.is_none());
    let local = f
        .runtime
        .exoharness_handle()
        .get_agent(&f.agent_id)
        .await?
        .context("agent")?
        .get_thread(&id)
        .await?
        .context("thread")?;
    let ids = local
        .add_events(exoharness::AddEventsRequest {
            session_id: None,
            turn_id: None,
            data: (0..205)
                .map(|i| EventData::Error {
                    message: format!("history {i}"),
                    metadata: None,
                })
                .collect(),
        })
        .await?
        .event_ids;
    let mut stream = thread.watch_events(Bound::Excluded(ids[0])).await?;
    let replayed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut replayed = Vec::new();
        while replayed.len() < 204 {
            replayed.push(stream.next().await.context("stream ended")??.id);
        }
        Result::<_>::Ok(replayed)
    })
    .await??;
    assert_eq!(replayed, ids[1..]);
    drop(stream);
    let mut replay = f
        .client
        .watch(f.agent_id, id, &WatchQuery::default())
        .await?;
    let replayed = tokio::time::timeout(Duration::from_secs(5), async {
        let mut replayed = Vec::new();
        while replayed.len() < ids.len() {
            let event = replay.next().await.context("replay ended")??;
            if matches!(event.data, EventData::Error { .. }) {
                replayed.push(event.id);
            }
        }
        Result::<_>::Ok(replayed)
    })
    .await??;
    assert_eq!(replayed, ids);
    drop(replay);
    let page = thread
        .get_events(Some(exoharness::EventQuery {
            cursor: Some(ids[0]),
            limit: Some(2),
            types: Some(vec![exoharness::EventKind::ERROR]),
            ..Default::default()
        }))
        .await?;
    assert_eq!(
        page.events.iter().map(|e| e.id).collect::<Vec<_>>(),
        ids[1..3]
    );
    assert_eq!(page.cursor, Some(ids[2]));
    let foreign_agent = f
        .runtime
        .exoharness_handle()
        .new_agent(exoharness::NewAgentRequest {
            slug: "other".into(),
            name: "Other".into(),
            vaults: vec![],
        })
        .await?;
    assert!(
        f.client
            .get_thread(foreign_agent.record().id, id)
            .await?
            .is_none()
    );
    assert!(
        f.client
            .get_thread(exoharness::Uuid7::now(), id)
            .await?
            .is_none()
    );
    assert!(
        f.client
            .events(foreign_agent.record().id, id, &Default::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("404")
    );
    assert_eq!(provider.exoharness().list_vaults().await?.len(), 1);
    let vault = provider.exoharness().create_vault("delete-test").await?;
    let secret_id = vault
        .put_secret(exoharness::PutSecretRequest {
            name: "test-token".into(),
            secret: exoharness::Secret::Key {
                value: "fixture".into(),
            },
            policy: None,
        })
        .await?;
    vault.delete_secret(&secret_id).await?;
    assert!(vault.list_secrets().await?.is_empty());
    provider
        .exoharness()
        .delete_vault(&vault.record().id)
        .await?;
    assert_eq!(provider.exoharness().list_vaults().await?.len(), 1);
    let fork = thread
        .fork(exoharness::ForkThreadRequest {
            name: Some("fork".into()),
            ..Default::default()
        })
        .await?;
    assert_ne!(fork.record().id, id);
    assert!(remote_agent.delete_thread(&fork.record().id).await?);
    local
        .add_events(exoharness::AddEventsRequest {
            data: (0..205)
                .map(|i| EventData::Messages {
                    messages: vec![crate::harness_helpers::user_message(&format!(
                        "message {i}"
                    ))],
                    usage: None,
                    response_id: None,
                })
                .collect(),
            session_id: None,
            turn_id: None,
        })
        .await?;
    assert_eq!(
        crate::materialize_conversation_messages(thread.as_ref())
            .await?
            .len(),
        205
    );
    assert!(
        f.client
            .list_thread_artifacts(foreign_agent.record().id, id)
            .await
            .unwrap_err()
            .to_string()
            .contains("404")
    );
    for (agent_id, thread_id, status) in [
        (exoharness::Uuid7::now(), id, "404"),
        (f.agent_id, exoharness::Uuid7::now(), "404"),
        (foreign_agent.record().id, id, "404"),
        (f.agent_id, id, "400"),
    ] {
        let error = f
            .client
            .approval_response(
                agent_id,
                thread_id,
                exoharness::Uuid7::now(),
                &ApprovalResponseBody {
                    session_id: exoharness::Uuid7::now(),
                    approval_id: exoharness::Uuid7::now().to_string(),
                    approved: true,
                    allow_for_tool: false,
                },
            )
            .await
            .expect_err("approval response requires an active turn");
        assert!(error.to_string().contains(status), "{error}");
    }
    f.stop().await
}

#[actix_web::test]
async fn saved_http_turn_survives_disconnect_and_replays_completion() -> Result<()> {
    let f = Fixture::new().await?;
    let thread = f
        .client
        .create_thread(f.agent_id, &Default::default())
        .await?
        .thread;
    let mut stream = f
        .client
        .watch(f.agent_id, thread.id, &Default::default())
        .await?;
    let body: SubmitTurnBody = SubmitTurnBody {
        options: crate::TurnOptions {
            idempotency_key: Some("saved-turn".into()),
            ..Default::default()
        },
        input: Some(OneOrMany::One(crate::harness_helpers::user_message(
            "hello",
        ))),
        ..Default::default()
    };
    let receipt = f.client.submit_turn(f.agent_id, thread.id, &body).await?;
    let cursor = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.context("stream ended")??;
            if event.turn_id == Some(receipt.turn.id)
                && matches!(event.data, EventData::TurnStarted { .. })
            {
                return Result::<_>::Ok(event.id);
            }
        }
    })
    .await??;
    drop(stream);
    f.release.add_permits(1);
    let mut resumed = f
        .client
        .watch(
            f.agent_id,
            thread.id,
            &WatchQuery {
                after: Some(cursor),
            },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = resumed.next().await.context("stream ended")??;
            assert_ne!(event.id, cursor);
            assert!(!matches!(event.data, EventData::Error { .. }));
            if matches!(event.data, EventData::TurnEnded) {
                return Result::<_>::Ok(());
            }
        }
    })
    .await??;
    drop(resumed);
    let history = f
        .client
        .events(f.agent_id, thread.id, &Default::default())
        .await?
        .events;
    assert!(
        history
            .iter()
            .any(|e| e.turn_id == Some(receipt.turn.id) && matches!(e.data, EventData::TurnEnded))
    );
    assert!(
        history
            .iter()
            .all(|e| !matches!(e.data, EventData::LinguaStreamChunk { .. }))
    );
    let provider = HttpProvider::new(f.client.clone());
    let (retried, mut retry_stream) = provider.send_stream(f.agent_id, thread.id, body).await?;
    assert_eq!(retried.id, receipt.turn.id);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), retry_stream.next()).await?,
        Some(Ok(crate::ExecutionStreamEvent::Completed(_)))
    ));
    assert!(retry_stream.next().await.is_none());
    crate::harness::Harness::shutdown(&provider).await?;
    let second = f
        .client
        .submit_turn(f.agent_id, thread.id, &SubmitTurnBody::<()>::default())
        .await?;
    assert!(
        f.client
            .cancel_turn(f.agent_id, thread.id, second.turn.id)
            .await?
            .canceled_active_turn
    );
    let mut cancelled = f
        .client
        .watch(
            f.agent_id,
            thread.id,
            &WatchQuery {
                after: history.last().map(|e| e.id),
            },
        )
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut failed = false;
        loop {
            let event = cancelled.next().await.context("stream ended")??;
            if event.turn_id != Some(second.turn.id) {
                continue;
            }
            match event.data {
                EventData::Error { .. } => failed = true,
                EventData::TurnEnded => {
                    assert!(failed);
                    return Result::<_>::Ok(());
                }
                _ => {}
            }
        }
    })
    .await??;
    drop(cancelled);
    f.stop().await
}

#[actix_web::test]
async fn local_and_http_providers_use_the_same_runtime_contract() -> Result<()> {
    let f = Fixture::new().await?;
    let provider = HttpProvider::new(f.client.clone());
    let remote = Arc::new(Runtime::new(provider, None));
    for runtime in [&f.runtime, &remote] {
        crate::contract_tests::test_provider(runtime, f.agent_id, || f.release.add_permits(1))
            .await?;
    }
    remote.shutdown().await?;
    f.stop().await
}

#[actix_web::test]
async fn managed_agents_created_locally_resume_over_http() -> Result<()> {
    let f = Fixture::new().await?;
    let state = f.runtime.exoharness_handle();

    let existing = state.get_agent(&f.agent_id).await?.context("agent")?;
    let config = crate::load_agent_config(existing.as_ref()).await?;
    let local = Runtime::new(
        LocalProvider::new(state, Arc::new(ControlledExecutor(Arc::clone(&f.release))))
            .with_managed_agents(crate::managed_agents::LocalAgentSetup {
                agent: Some(config),
                ..Default::default()
            }),
        None,
    );
    let remote = Runtime::new(HttpProvider::new(f.client.clone()), None);
    let definition = exo_managed_agents::AgentDefinition::parse(
        "---\nharness: basic\nmodel:\n  name: test-model\n---\n\nKeep the saved instructions."
            .into(),
    )?;
    let saved = local
        .create_managed_agent(&definition, "local-managed", "local-managed")
        .await?;
    for (runtime, slug) in [(&local, "local-thread"), (&remote, "http-thread")] {
        let agent = runtime
            .get_agent(&saved.record().id.to_string())
            .await?
            .context("managed agent")?;
        assert_eq!(
            exo_managed_agents::load_definition(agent.as_ref())
                .await?
                .context("definition")?
                .to_json()?,
            definition.to_json()?
        );
        let opened = runtime
            .open_managed_thread(
                &agent,
                None,
                exoharness::NewThreadRequest {
                    slug: Some(slug.into()),
                    ..Default::default()
                },
                &Default::default(),
            )
            .await?;
        assert!(opened.created);
        let resumed = runtime
            .open_managed_thread(&agent, Some(slug), Default::default(), &Default::default())
            .await?;
        assert!(!resumed.created);
        assert_eq!(resumed.thread.record().id, opened.thread.record().id);
        assert_eq!(
            exo_managed_agents::list_threads(agent.as_ref())
                .await?
                .len(),
            1
        );
        let (turn, mut stream) = runtime
            .start_turn(
                agent.clone(),
                resumed.thread.clone(),
                SendRequest {
                    input: vec![crate::harness_helpers::user_message("hello")],
                    session_id: None,
                },
                true,
                None,
                Default::default(),
            )
            .await?;
        f.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = stream.next().await {
                if let crate::ExecutionStreamEvent::Completed(result) = event? {
                    assert_eq!(result.turn_id, turn.id);
                    return Ok(());
                }
            }
            bail!("turn did not complete")
        })
        .await??;
        runtime
            .end_session(resumed.thread.as_ref(), turn.session_id)
            .await?;
        assert!(agent.delete_thread(&resumed.thread.record().id).await?);
    }
    assert!(remote.delete_agent(&saved.record().id.to_string()).await?);
    let uploaded = remote
        .create_managed_agent(&definition, "http-managed", "http-managed")
        .await?;
    assert_eq!(
        exo_managed_agents::load_definition(uploaded.as_ref())
            .await?
            .context("uploaded definition")?
            .to_json()?,
        definition.to_json()?
    );
    assert!(
        remote
            .delete_agent(&uploaded.record().id.to_string())
            .await?
    );
    local.shutdown().await?;
    remote.shutdown().await?;
    f.stop().await
}

#[actix_web::test]
async fn http_runtime_preserves_server_failure_and_turn_id() -> Result<()> {
    let f = Fixture::new().await?;
    let runtime = Runtime::new(HttpProvider::new(f.client.clone()), None);
    let agent = runtime
        .get_agent(&f.agent_id.to_string())
        .await?
        .context("agent")?;
    let thread = agent.new_thread(Default::default()).await?;
    let (turn, mut stream) = runtime
        .start_turn(
            agent,
            thread.clone(),
            SendRequest {
                input: vec![],
                session_id: None,
            },
            true,
            None,
            Default::default(),
        )
        .await?;
    f.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if let Err(error) = event {
                assert_eq!(
                    error.to_string(),
                    "dispatching test turn: test execution failure"
                );
                return Ok(());
            }
        }
        bail!("missing failure")
    })
    .await??;
    let events: Vec<_> = thread
        .get_events(None)
        .await?
        .events
        .into_iter()
        .filter(|event| event.turn_id == Some(turn.id))
        .collect();
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match &event.data {
                EventData::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec!["dispatching test turn: test execution failure"],
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.data, EventData::TurnEnded))
            .count(),
        1
    );
    runtime.shutdown().await?;
    f.stop().await
}

#[actix_web::test]
async fn approval_decisions_cancellation_sessions_and_reconnect() -> Result<()> {
    for remote in [false, true] {
        let f = Fixture::with_scope(true).await?;
        let runtime = if remote {
            Arc::new(Runtime::new(HttpProvider::new(f.client.clone()), None))
        } else {
            f.runtime.clone()
        };
        let agent = runtime
            .exoharness_handle()
            .get_agent(&f.agent_id)
            .await?
            .context("agent")?;
        let thread = runtime
            .open_managed_thread(&agent, None, Default::default(), &Default::default())
            .await?
            .thread;
        let local_agent = f
            .runtime
            .exoharness_handle()
            .get_agent(&f.agent_id)
            .await?
            .context("agent")?;
        let local_thread = local_agent
            .get_thread(&thread.record().id)
            .await?
            .context("thread")?;
        let mut config = f
            .runtime
            .get_conversation_config(local_thread.as_ref())
            .await?;
        config.permissions.permission_policy =
            exo_managed_agents::permissions::PermissionPolicy::AlwaysAsk {};
        f.runtime
            .put_conversation_config(local_thread.as_ref(), config)
            .await?;
        let mut session = None;
        for action in ["deny", "allow_session", "already_allowed", "cancel"] {
            if action == "cancel" {
                session = None;
            }
            f.release.add_permits(1);
            let permits = f.release.available_permits();
            let (turn, mut stream) = runtime
                .start_turn(
                    agent.clone(),
                    thread.clone(),
                    SendRequest {
                        input: vec![crate::harness_helpers::user_message("perform tool")],
                        session_id: session,
                    },
                    true,
                    None,
                    Default::default(),
                )
                .await?;
            session = Some(turn.session_id);
            if action != "already_allowed" {
                let approval = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match stream.next().await.context("approval event")?? {
                            crate::ExecutionStreamEvent::Completed(_) => {
                                panic!("turn finished without approval")
                            }
                            crate::ExecutionStreamEvent::ApprovalRequested { approval, .. } => {
                                return Ok::<_, anyhow::Error>(approval);
                            }
                            _ => {}
                        }
                    }
                })
                .await??;
                assert_eq!(
                    f.release.available_permits(),
                    permits,
                    "tool ran before approval"
                );
                if remote {
                    drop(stream);
                    let (_, resumed) = runtime
                        .reconnect_turn(agent.record().id, thread.as_ref())
                        .await?
                        .context("saved active turn")?;
                    stream = resumed;
                    let crate::ExecutionStreamEvent::ApprovalRequested {
                        approval: replay, ..
                    } = stream.next().await.context("pending approval")??
                    else {
                        panic!("pending approval was not replayed")
                    };
                    assert_eq!(approval.approval_id, replay.approval_id);
                }
                let mut body = ApprovalResponseBody {
                    session_id: exoharness::Uuid7::now(),
                    approval_id: approval.approval_id,
                    approved: action != "deny",
                    allow_for_tool: action == "allow_session",
                };
                assert!(
                    runtime
                        .approval_response(f.agent_id, thread.record().id, turn.id, &body)
                        .await
                        .is_err()
                );
                body.session_id = turn.session_id;
                assert!(
                    runtime
                        .approval_response(
                            f.agent_id,
                            thread.record().id,
                            exoharness::Uuid7::now(),
                            &body
                        )
                        .await
                        .is_err()
                );
                if action == "cancel" {
                    runtime
                        .cancel_turn(HarnessTurnKey::new(f.agent_id, thread.record().id, turn.id))
                        .await?;
                    assert!(
                        runtime
                            .approval_response(f.agent_id, thread.record().id, turn.id, &body)
                            .await
                            .is_err()
                    );
                } else {
                    runtime
                        .approval_response(f.agent_id, thread.record().id, turn.id, &body)
                        .await?;
                    assert!(
                        runtime
                            .approval_response(f.agent_id, thread.record().id, turn.id, &body)
                            .await
                            .is_err(),
                        "duplicate approval accepted"
                    );
                }
            }
            let mut failed = false;
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(crate::ExecutionStreamEvent::ApprovalRequested { .. }) => {
                            panic!("unexpected second approval")
                        }
                        Err(_) => failed = true,
                        _ => {}
                    }
                }
            })
            .await?;
            assert_eq!(failed, matches!(action, "deny" | "cancel"));
            assert_eq!(
                f.release.available_permits(),
                permits - usize::from(matches!(action, "allow_session" | "already_allowed"))
            );
            assert!(
                runtime
                    .reconnect_turn(agent.record().id, thread.as_ref())
                    .await?
                    .is_none()
            );
        }
        if remote {
            runtime.shutdown().await?;
        }
        f.stop().await?;
    }
    Ok(())
}

#[actix_web::test]
async fn saved_policy_changes_apply_to_existing_local_and_http_threads() -> Result<()> {
    for remote in [false, true] {
        let f = Fixture::new().await?;
        let runtime = if remote {
            Arc::new(Runtime::new(HttpProvider::new(f.client.clone()), None))
        } else {
            f.runtime.clone()
        };
        let agent = runtime
            .get_agent(&f.agent_id.to_string())
            .await?
            .context("agent")?;
        let local_agent = f
            .runtime
            .get_agent(&f.agent_id.to_string())
            .await?
            .context("local agent")?;
        let thread = runtime
            .open_managed_thread(&agent, None, Default::default(), &Default::default())
            .await?
            .thread;
        for ask in [false, true, false] {
            let policy = if ask { "always_ask" } else { "always_allow" };
            local_agent.write_artifact(exoharness::WriteArtifactRequest {
                path: exo_managed_agents::AGENT_DEFINITION_PATH.into(),
                contents: exo_managed_agents::AgentDefinition::parse(format!("---\nharness: basic\npermission_policy: {{type: {policy}}}\nmodel:\n  name: test-model\n---\nUse tools."))?.to_json()?,
            }).await?;
            f.release.add_permits(1);
            let (turn, mut stream) = runtime
                .start_turn(
                    agent.clone(),
                    thread.clone(),
                    SendRequest {
                        input: vec![crate::harness_helpers::user_message("perform tool")],
                        session_id: None,
                    },
                    true,
                    None,
                    Default::default(),
                )
                .await?;
            let mut saw_approval = false;
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = stream.next().await {
                    match event? {
                        crate::ExecutionStreamEvent::ApprovalRequested { approval, .. } => {
                            assert!(
                                ask && !saw_approval,
                                "unexpected approval after setting {policy}"
                            );
                            saw_approval = true;
                            assert_eq!(
                                f.release.available_permits(),
                                1,
                                "tool ran before approval"
                            );
                            runtime
                                .approval_response(
                                    f.agent_id,
                                    thread.record().id,
                                    turn.id,
                                    &ApprovalResponseBody {
                                        session_id: turn.session_id,
                                        approval_id: approval.approval_id,
                                        approved: true,
                                        allow_for_tool: false,
                                    },
                                )
                                .await?;
                        }
                        crate::ExecutionStreamEvent::Completed(_) => return Ok(()),
                        _ => {}
                    }
                }
                bail!("turn did not complete")
            })
            .await??;
            assert_eq!(saw_approval, ask, "stale policy after setting {policy}");
        }
        if remote {
            runtime.shutdown().await?;
        }
        f.stop().await?;
    }
    Ok(())
}

#[actix_web::test]
async fn reconnect_skips_orphaned_turns_and_follows_live_turns() -> Result<()> {
    let f = Fixture::new().await?;
    let remote = Arc::new(Runtime::new(HttpProvider::new(f.client.clone()), None));
    let local_agent = f
        .runtime
        .get_agent(&f.agent_id.to_string())
        .await?
        .context("agent")?;
    for runtime in [&f.runtime, &remote] {
        let agent = runtime
            .get_agent(&f.agent_id.to_string())
            .await?
            .context("agent")?;
        for pending in [false, true] {
            let local_thread = local_agent.new_thread(Default::default()).await?;
            let orphan = exoharness::test_support::begin_test_turn(local_thread.as_ref()).await?;
            if pending {
                orphan
                    .add_events(vec![EventData::Custom {
                        event_type: crate::permissions::APPROVAL_REQUESTED.into(),
                        payload: serde_json::to_value(crate::permissions::ApprovalRequest {
                            approval_id: "orphaned-approval".into(),
                            tool_call_id: None,
                            round: None,
                            request: exoharness::ToolRequest {
                                namespace: None,
                                function_name: "test_tool".into(),
                                arguments: Default::default(),
                            },
                        })?,
                    }])
                    .await?;
            }
            let thread = runtime
                .get_conversation(agent.as_ref(), &local_thread.record().id.to_string())
                .await?
                .context("thread")?;
            assert!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    runtime.reconnect_turn(agent.record().id, thread.as_ref())
                )
                .await??
                .is_none()
            );
            let (turn, original) = runtime
                .start_turn(
                    agent.clone(),
                    thread.clone(),
                    SendRequest {
                        input: vec![crate::harness_helpers::user_message(
                            "continue after restart",
                        )],
                        session_id: None,
                    },
                    true,
                    None,
                    Default::default(),
                )
                .await?;
            // Acceptance precedes execution; reconnect follows the executing turn.
            let (reconnected, mut events) = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(reconnected) = runtime
                        .reconnect_turn(agent.record().id, thread.as_ref())
                        .await?
                    {
                        return Ok::<_, anyhow::Error>(reconnected);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await??;
            assert_eq!(reconnected.id, turn.id);
            f.release.add_permits(1);
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(event) = events.next().await {
                    if let crate::ExecutionStreamEvent::Completed(result) = event? {
                        assert_eq!(result.turn_id, turn.id);
                        assert!(events.next().await.is_none());
                        return Ok(());
                    }
                }
                bail!("live reconnect did not finish")
            })
            .await??;
            drop(original);
            assert!(
                runtime
                    .reconnect_turn(agent.record().id, thread.as_ref())
                    .await?
                    .is_none()
            );
        }
    }
    remote.shutdown().await?;
    f.stop().await
}

#[actix_web::test]
async fn canceled_http_observer_does_not_orphan_the_next_accepted_turn() -> Result<()> {
    let f = Fixture::new().await?;
    let provider = HttpProvider::new(f.client.clone());
    let thread = f
        .client
        .create_thread(f.agent_id, &Default::default())
        .await?
        .thread;
    let body = SubmitTurnBody {
        input: Some(OneOrMany::One(crate::harness_helpers::user_message(
            "hello",
        ))),
        ..Default::default()
    };
    let (_, mut abandoned) = provider
        .send_stream(f.agent_id, thread.id, body.clone())
        .await?;
    crate::harness::Harness::shutdown(&provider).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), abandoned.next())
            .await?
            .is_none()
    );
    f.release.add_permits(2);
    let (turn, mut stream) = provider.send_stream(f.agent_id, thread.id, body).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if let crate::ExecutionStreamEvent::Completed(result) = event? {
                assert_eq!(result.turn_id, turn.id);
                return Ok(());
            }
        }
        bail!("accepted turn lost its observer")
    })
    .await??;
    crate::harness::Harness::shutdown(&provider).await?;
    f.stop().await
}

#[actix_web::test]
async fn rejected_agent_update_restores_the_saved_definition() -> Result<()> {
    let f = Fixture::new().await?;
    let source =
        "---\nharness: basic\nmodel:\n  name: test-model\n---\n\nKeep the saved instructions.";
    let agent = f
        .runtime
        .get_agent(&f.agent_id.to_string())
        .await?
        .context("agent")?;
    let invalid = source.replace("harness: basic", "harness: nonexistent-harness");
    assert!(
        f.client
            .write_agent_definition(
                f.agent_id,
                &exo_managed_agents::AgentDefinition::parse(invalid)?
            )
            .await
            .is_err()
    );
    assert!(
        exo_managed_agents::load_definition(agent.as_ref())
            .await?
            .is_none()
    );
    assert_eq!(
        crate::load_agent_config(agent.as_ref()).await?.model,
        "test-model"
    );
    f.client
        .write_agent_definition(
            f.agent_id,
            &exo_managed_agents::AgentDefinition::parse(source.into())?,
        )
        .await?;
    assert_eq!(
        f.runtime.get_agent_config(agent.as_ref()).await?.model,
        "test-model"
    );
    let invalid = source.replace("harness: basic", "harness: nonexistent-harness");
    let error = f
        .client
        .write_agent_definition(
            f.agent_id,
            &exo_managed_agents::AgentDefinition::parse(invalid)?,
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("unknown harness: nonexistent-harness"));
    assert_eq!(
        exo_managed_agents::load_definition(agent.as_ref())
            .await?
            .context("restored definition")?
            .to_json()?,
        exo_managed_agents::AgentDefinition::parse(source.into())?.to_json()?,
    );
    assert_eq!(
        crate::load_agent_config(agent.as_ref()).await?.model,
        "test-model"
    );
    f.client
        .create_thread(
            f.agent_id,
            &CreateThreadBody {
                harness: Some("basic".into()),
                ..Default::default()
            },
        )
        .await?;
    f.stop().await
}

#[tokio::test]
async fn http_managed_agent_creation_uses_one_definition_aware_request() -> Result<()> {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };
    let source = "---\nharness: basic\nmodel: {name: test-model}\n---\nSaved instructions.";
    let definition = exo_managed_agents::AgentDefinition::parse(source.into())?;
    for status in [400, 404] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/exo/agent/managed"))
            .respond_with(ResponseTemplate::new(status).set_body_string("definition rejected"))
            .mount(&server)
            .await;
        let provider = HttpProvider::new(RuntimeClient::new(&format!("{}/exo", server.uri()))?);
        let error = exo_managed_agents::create_agent(&provider, &definition, "Support", "support")
            .await
            .err()
            .context("creation should fail")?;
        assert!(error.to_string().contains(&status.to_string()), "{error:#}");
        let requests = server
            .received_requests()
            .await
            .context("received requests")?;
        assert_eq!(
            requests.len(),
            1,
            "rejection must not register a shell or attempt DELETE"
        );
        let body: CreateManagedAgentBody = requests[0].body_json()?;
        assert_eq!(body.definition.instructions, definition.instructions);
        assert_eq!(
            (body.name.as_str(), body.slug.as_str()),
            ("Support", "support")
        );
    }
    let server = MockServer::start().await;
    let record = exoharness::AgentRecord {
        id: exoharness::Uuid7::now(),
        slug: "support".into(),
        name: "Support".into(),
        vaults: vec![],
    };
    Mock::given(method("POST"))
        .and(path("/exo/agent/managed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&record))
        .mount(&server)
        .await;
    let provider = HttpProvider::new(RuntimeClient::new(&format!("{}/exo", server.uri()))?);
    let agent =
        exo_managed_agents::create_agent(&provider, &definition, "Support", "support").await?;
    assert_eq!(agent.record(), &record);
    assert_eq!(
        server
            .received_requests()
            .await
            .context("received requests")?
            .len(),
        1,
        "Create-only callers must not need an extra Read or Update request"
    );
    Ok(())
}

#[actix_web::test]
async fn managed_agent_creation_validates_before_reserving_the_slug() -> Result<()> {
    let f = Fixture::new().await?;
    let mut body = CreateManagedAgentBody {
        name: "Support".into(),
        slug: "support".into(),
        definition: exo_managed_agents::AgentDefinition::parse(
            "---\nharness: basic\nmodel: {name: test-model}\n---\nSaved instructions.".into(),
        )?,
    };
    body.definition.instructions.clear();
    assert!(f.client.create_managed_agent(&body).await.is_err());
    assert!(
        !f.runtime
            .exoharness_handle()
            .list_agents()
            .await?
            .iter()
            .any(|agent| agent.record().slug == "support")
    );
    body.definition.instructions = "Saved instructions.".into();
    let agent = f.client.create_managed_agent(&body).await?;
    assert_eq!(
        (agent.name.as_str(), agent.slug.as_str()),
        ("Support", "support")
    );
    let saved = f
        .runtime
        .exoharness_handle()
        .get_agent(&agent.id)
        .await?
        .context("saved agent")?;
    assert_eq!(
        exo_managed_agents::load_definition(saved.as_ref())
            .await?
            .context("saved definition")?
            .to_json()?,
        body.definition.to_json()?
    );
    f.stop().await
}
