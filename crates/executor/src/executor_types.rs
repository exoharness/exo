pub use exo_managed_agents::{AgentSandboxConfig, SandboxScope};
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use exoharness::{
    AgentHandle, ConversationHandle, DurableFileSystem, EventId, FileSystemMount, ResponseId,
    Result, SandboxProvider, SessionId, ToolArguments, ToolCallId, ToolRequest, ToolResult,
    TurnHandle, TurnId,
};
use lingua::{Message, UniversalStreamChunk, UniversalUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_stream::Stream;

use crate::BraintrustTracingConfig;

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct AgentConfig {
    /// Client tools supplied for this turn, saved with its recovery configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frontend_tools: Vec<exo_managed_agents::http::protocol::FrontendToolDefinition>,
    #[serde(default)]
    pub resources: Vec<exoharness::resources::PreparedResource>,
    pub instructions: Vec<Message>,
    #[serde(default)]
    pub harness: AgentHarnessKind,
    #[serde(default)]
    pub typescript: Option<TypeScriptHarnessConfig>,
    #[serde(default = "default_enable_agent_tool_creation")]
    pub enable_agent_tool_creation: bool,
    pub sandbox: AgentSandboxConfig,
    pub model: String,
    pub credential: Option<String>,
    pub base_url: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: Option<i64>,
    pub max_tool_round_trips: Option<u32>,
    pub braintrust: Option<BraintrustTracingConfig>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentHarnessKind {
    #[default]
    Basic,
    Rlm,
    #[serde(rename = "typescript")]
    TypeScript,
    Exo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeScriptHarnessConfig {
    pub module_path: String,
    #[serde(default)]
    pub tool_module_paths: Vec<String>,
}

pub fn default_enable_agent_tool_creation() -> bool {
    false
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ConversationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_port: Option<u16>,
    #[serde(default)]
    pub harness: Option<ConversationHarnessConfig>,
    #[serde(default)]
    pub resources: Vec<exoharness::resources::PreparedResource>,
    #[serde(default)]
    pub resource_mounts: Vec<FileSystemMount>,
    #[serde(default)]
    pub environment: Option<exoharness::EnvironmentDefinition>,
    #[serde(default)]
    pub egress_policy: Option<exoharness::EgressPolicy>,
    #[serde(default)]
    pub permissions: exo_managed_agents::permissions::PermissionPolicies,
    #[serde(default)]
    pub sandbox_image: Option<String>,
    #[serde(default)]
    pub sandbox_provider: Option<SandboxProvider>,
    pub shell_program: Option<String>,
    #[serde(default)]
    pub mounts: Vec<FileSystemMount>,
    #[serde(default)]
    pub durable_file_systems: Vec<DurableFileSystem>,
    #[serde(default)]
    pub sandbox_scope: Option<SandboxScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationHarnessConfig {
    pub kind: AgentHarnessKind,
    pub module_path: Option<String>,
    pub preset: Option<crate::managed_agents::TypeScriptHarnessPreset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationModelConfig {
    pub model: String,
    pub max_output_tokens: Option<i64>,
}

impl fmt::Display for ConversationModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "model={}, max_output_tokens={}",
            self.model,
            self.max_output_tokens
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string())
        )
    }
}

impl Default for ConversationConfig {
    fn default() -> Self {
        Self {
            preview_port: None,
            harness: None,
            resources: Vec::new(),
            resource_mounts: Vec::new(),
            permissions: Default::default(),
            environment: None,
            egress_policy: None,
            sandbox_image: None,
            sandbox_provider: None,
            shell_program: Some("/bin/bash".to_string()),
            mounts: Vec::new(),
            durable_file_systems: Vec::new(),
            sandbox_scope: None,
        }
    }
}

pub fn effective_sandbox_scope(
    agent_config: &AgentConfig,
    conversation_config: &ConversationConfig,
) -> SandboxScope {
    conversation_config
        .sandbox_scope
        .unwrap_or(agent_config.sandbox.scope)
}

impl ConversationConfig {
    pub async fn materialize_resources(
        &mut self,
        thread: &dyn ConversationHandle,
        agent_config: &AgentConfig,
    ) -> Result<()> {
        self.materialize_resources_with_progress(thread, agent_config, &|message| {
            tracing::info!(target: "exoharness::progress", "{message}");
        })
        .await
    }

    pub(crate) async fn materialize_resources_with_progress(
        &mut self,
        thread: &dyn ConversationHandle,
        agent_config: &AgentConfig,
        progress: &(dyn Fn(String) + Send + Sync),
    ) -> Result<()> {
        if !self.resources.is_empty() {
            progress("Preparing workspace".into());
            if !self.uses_host_resource_mounts(agent_config) {
                return crate::sandbox_resources::materialize(thread, agent_config, self, progress)
                    .await;
            }
            self.resource_mounts = thread
                .materialize_resources(
                    self.resources.clone(),
                    self.effective_sandbox_provider(agent_config),
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) fn uses_host_resource_mounts(&self, config: &AgentConfig) -> bool {
        exoharness::resources::uses_host_resource_mounts(&self.effective_sandbox_provider(config))
    }

    pub fn effective_sandbox_image<'a>(&'a self, agent_config: &'a AgentConfig) -> Option<&'a str> {
        self.sandbox_image
            .as_deref()
            .or(agent_config.sandbox.image.as_deref())
    }

    pub fn effective_sandbox_provider(&self, agent_config: &AgentConfig) -> SandboxProvider {
        self.sandbox_provider
            .clone()
            .unwrap_or_else(|| agent_config.sandbox.provider.clone())
    }
}

#[async_trait]
pub trait ModelClient: Send + Sync {
    async fn complete(&self, request: ModelRequest) -> Result<ModelResponse>;
    async fn complete_stream(&self, request: ModelRequest) -> Result<Box<dyn ModelResponseStream>>;
}

#[async_trait]
pub trait ModelResponseStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<UniversalStreamChunk>>;
    async fn finish(self: Box<Self>) -> Result<ModelResponse>;
}

#[async_trait]
pub trait ToolRuntime: Send + Sync {
    fn permission_policy(
        &self,
        policies: &exo_managed_agents::permissions::PermissionPolicies,
        name: &str,
    ) -> exo_managed_agents::permissions::PermissionPolicy {
        policies.for_tool(name)
    }

    async fn mcp_servers(
        &self,
        _conversation: &dyn ConversationHandle,
    ) -> Result<Vec<crate::NativeMcpServer>> {
        Ok(Vec::new())
    }

    fn definitions(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    async fn prepare_conversation(
        &self,
        _agent: &dyn AgentHandle,
        _conversation: &dyn ConversationHandle,
        _agent_config: &AgentConfig,
        _config: &ConversationConfig,
    ) -> Result<()> {
        Ok(())
    }

    async fn execute(
        &self,
        agent: &dyn AgentHandle,
        conversation: &dyn ConversationHandle,
        turn: Option<&dyn TurnHandle>,
        agent_config: &AgentConfig,
        config: &ConversationConfig,
        request: &ToolRequest,
    ) -> Result<ToolResult>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model: String,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub max_output_tokens: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelResponse {
    pub response_id: Option<ResponseId>,
    pub messages: Vec<Message>,
    pub tool_calls: Vec<PendingToolCall>,
    pub usage: Option<UniversalUsage>,
    /// Model identifier echoed back by the provider, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Time to first token (streaming path only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft: Option<Duration>,
    /// Wall-clock duration from request start to end of response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<Duration>,
    /// Authoritative cost in USD reported by the provider (e.g. OpenRouter's
    /// `usage.cost`), if any. Preferred over the price-table estimate when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingToolCall {
    pub tool_call_id: ToolCallId,
    pub request: ToolRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRequest {
    pub input: Vec<Message>,
    pub session_id: Option<SessionId>,
}

#[derive(Debug, Clone)]
pub struct SendResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub latest_event_id: EventId,
}

pub struct ExecutionStreamHandle {
    event_stream: Pin<Box<dyn Stream<Item = Result<ExecutionStreamEvent>> + Send>>,
}

impl ExecutionStreamHandle {
    pub fn new(
        event_stream: impl Stream<Item = Result<ExecutionStreamEvent>> + Send + 'static,
    ) -> Self {
        Self {
            event_stream: Box::pin(event_stream),
        }
    }
}

pub(crate) const RUNTIME_STATUS: &str = "runtime_status";

#[derive(Serialize, Deserialize)]
pub(crate) struct RuntimeStatus {
    pub(crate) message: String,
}

#[derive(Debug, Clone)]
pub enum ExecutionStreamEvent {
    Messages {
        messages: Vec<Message>,
    },
    Checkpoint {
        event_id: EventId,
    },
    Status {
        message: String,
    },
    ApprovalRequested {
        turn: exoharness::TurnRecord,
        approval: crate::permissions::ApprovalRequest,
    },
    FirstChunk {
        ttft: Duration,
    },
    Chunk(Box<UniversalStreamChunk>),
    ToolCall {
        tool_call_id: ToolCallId,
        tool_name: String,
        arguments: ToolArguments,
    },
    ToolResult {
        tool_call_id: ToolCallId,
        result: ToolResult,
    },
    Completed(SendResult),
    Suspended(exoharness::TurnRecord),
}

impl Stream for ExecutionStreamHandle {
    type Item = Result<ExecutionStreamEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.event_stream).poll_next(cx)
    }
}

#[derive(Debug, serde::Deserialize)]
pub struct ShellToolArguments {
    pub command: String,
}
#[derive(Debug, serde::Serialize)]
pub struct ShellToolResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TypeScriptStreamEvent {
    Status {
        message: String,
    },
    FirstChunk {
        ttft_ms: u64,
    },
    TextDelta {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        tool_name: String,
        arguments: ToolArguments,
    },
    ToolResult {
        tool_call_id: String,
        result: ToolResult,
    },
}

pub fn to_execution_stream_event(event: TypeScriptStreamEvent) -> ExecutionStreamEvent {
    match event {
        TypeScriptStreamEvent::Status { message } => ExecutionStreamEvent::Status { message },
        TypeScriptStreamEvent::FirstChunk { ttft_ms } => ExecutionStreamEvent::FirstChunk {
            ttft: Duration::from_millis(ttft_ms),
        },
        TypeScriptStreamEvent::TextDelta { text } => {
            ExecutionStreamEvent::Chunk(Box::new(UniversalStreamChunk::text_delta(0, &text)))
        }
        TypeScriptStreamEvent::ToolCall {
            tool_call_id,
            tool_name,
            arguments,
        } => ExecutionStreamEvent::ToolCall {
            tool_call_id,
            tool_name,
            arguments,
        },
        TypeScriptStreamEvent::ToolResult {
            tool_call_id,
            result,
        } => ExecutionStreamEvent::ToolResult {
            tool_call_id,
            result,
        },
    }
}
