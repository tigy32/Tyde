use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use protocol::{
    BackendCapacityState, CapacityBucket, CapacityBucketId, CapacityCoverage, CapacityMeasure,
    CapacityPlanLabel, CapacityReport, CapacityReset, CapacityScope, CapacitySource,
    CapacityUnavailableReason, CapacityWindow, ChatMessageId, ContextBreakdown,
    CurrentContextUsage, ExitPlanModeDecision, ImageData, MessageMetadataUpdateData,
    MessageTokenUsage, ModelInfo, ModelRequestId, ModelRequestTokenUsage, ModelTurnId,
    ReasoningData, SendMessagePayload, SendMessageToolResponse, SlashCommand, SlashCommandCatalog,
    TokenUsage, TokenUsageScope, TokenUsageUnavailableReason, ToolExecutionOutcome,
    ToolExecutionResult, ToolRequestType, ToolUseData, ValueProvenance,
};

use crate::acp::adapter::{
    AcpAgentAdapter, AcpAuthMethod, AcpAuthMethodHandling, AcpCapabilities, AcpRequestCtx,
    AcpSessionKind, AcpSlashCommandCtx, AcpSlashCommandPlan, adapter_for_session, adapter_for_spec,
};
use crate::acp::{
    AcpBridge, AcpInbound, AcpRequestError, AcpRequestOrigin, AcpRequestPermit, AcpSpawnSpec,
    AcpStateActor, AcpSubmittedRequest, acp_mcp_servers_json, extract_images_from_update,
    extract_message_id, extract_text_from_update, extract_tool_call_id, map_plan_status,
    parse_tool_call_completion, parse_tool_call_request,
};
use crate::backend::turn_emitter::{
    AgentName, ResponseHandle, RetryAttemptPayload, StreamEndPayload, TurnEmitter,
};
use crate::backend::{
    BackendDiscoveryError, BackendStartupError, ResolvedSpawnConfig, SessionCommand,
    StartupMcpServer, SteerOutcome, backend_fork_unsupported_message,
    normalize_mcp_call_tool_result, render_combined_spawn_instructions,
};
use crate::process_env;
use crate::sub_agent::SubAgentEmitter;
use crate::subprocess::ImageAttachment;

pub(crate) const KIRO_ADMIN_SESSION_SUBDIR: &str = ".tyde/kiro-admin";
pub(crate) const KIRO_EPHEMERAL_SESSION_SUBDIR: &str = ".tyde/kiro-ephemeral";
const KIRO_SCHEMA_PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const KIRO_SCHEMA_PROBE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const KIRO_PROMPT_MAX_RETRIES: u64 = 5;
const ACP_CAPACITY_TIMEOUT: Duration = Duration::from_secs(20);
const ACP_CAPACITY_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
const GROK_COMPACTION_TIMEOUT: Duration = Duration::from_secs(300);

fn diagnostic_notification_method(method: &str) -> &'static str {
    match method {
        "session/update" => "session/update",
        "session/notification" => "session/notification",
        "_kiro.dev/commands/available" => "_kiro.dev/commands/available",
        _ => "other",
    }
}

fn diagnostic_update_kind(update_kind: &str) -> &'static str {
    match update_kind {
        "available_commands_update" => "available_commands_update",
        "agent_message_chunk" => "agent_message_chunk",
        "user_message_chunk" => "user_message_chunk",
        "agent_thought_chunk" => "agent_thought_chunk",
        "tool_call" => "tool_call",
        "tool_call_update" => "tool_call_update",
        "turn_end" => "turn_end",
        "error" => "error",
        "current_mode_update" => "current_mode_update",
        "config_option_update" => "config_option_update",
        "plan" => "plan",
        _ => "other",
    }
}

fn kiro_prompt_error_is_retryable(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "dispatch failure",
        "response stream",
        "connection reset",
        "connection closed",
        "temporarily unavailable",
        "timed out",
        "timeout",
        "transport",
        "network",
    ]
    .iter()
    .any(|marker| error.contains(marker))
}

#[derive(Clone, Copy, Debug)]
enum KiroSchemaProbeStage {
    WorkspaceSetup,
    AcpSpawn,
    Initialize,
    SessionNew,
    ModelsList,
    Shutdown,
}

impl KiroSchemaProbeStage {
    fn label(self) -> &'static str {
        match self {
            Self::WorkspaceSetup => "workspace_setup",
            Self::AcpSpawn => "acp_spawn",
            Self::Initialize => "initialize",
            Self::SessionNew => "session_new",
            Self::ModelsList => "models_list",
            Self::Shutdown => "shutdown",
        }
    }
}

struct KiroSpawnMode<'a> {
    /// Which ACP agent to run, and how it deviates from the specification.
    adapter: Arc<dyn AcpAgentAdapter>,
    ephemeral: bool,
    admin_session: bool,
    resume_id: Option<&'a str>,
    initial_model: Option<&'a str>,
    startup_mcp_servers: &'a [StartupMcpServer],
    steering_content: Option<&'a str>,
    probe_deadline: Option<tokio::time::Instant>,
}

/// Build the adapter for the built-in Kiro agent.
///
/// `program_override` points the adapter at a specific binary; `None` lets it
/// resolve `kiro-cli-chat` as a sibling of `kiro-cli`.
fn kiro_adapter(program_override: Option<String>) -> Arc<dyn AcpAgentAdapter> {
    adapter_for_spec(&protocol::AcpAgentSpec {
        command: program_override.unwrap_or_default(),
        args: vec!["acp".to_string()],
        cwd: None,
        env: Default::default(),
        adapter: protocol::AcpAdapterId::Kiro,
    })
}

async fn await_kiro_stage<T>(
    deadline: Option<tokio::time::Instant>,
    stage: KiroSchemaProbeStage,
    future: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    if let Some(deadline) = deadline {
        tracing::debug!(stage = stage.label(), "ACP schema probe stage started");
        let result = tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| format!("ACP schema probe stage '{}' timed out", stage.label()))?
            .map_err(|err| format!("ACP schema probe stage '{}' failed: {err}", stage.label()))?;
        tracing::debug!(stage = stage.label(), "ACP schema probe stage completed");
        Ok(result)
    } else {
        future
            .await
            .map_err(|err| format!("ACP {} failed: {err}", stage.label()))
    }
}

/// ACP protocol version Tyde speaks.
const ACP_CLIENT_PROTOCOL_VERSION: u32 = 1;

fn acp_initialize_params(adapter: &dyn AcpAgentAdapter) -> Value {
    json!({
        "protocolVersion": ACP_CLIENT_PROTOCOL_VERSION,
        "clientCapabilities": adapter.client_capabilities(),
        "clientInfo": {
            "name": "tyde",
            "title": "Tyde",
            "version": "0.1.0"
        }
    })
}

/// Read what the agent said it can do.
///
/// Anything absent is treated as unsupported. An agent that doesn't advertise
/// `loadSession` doesn't get `session/load` called on it, rather than Tyde
/// trying and interpreting the failure.
fn parse_capabilities(response: &Value) -> AcpCapabilities {
    let agent_caps = response.get("agentCapabilities");
    AcpCapabilities {
        protocol_version: response
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(ACP_CLIENT_PROTOCOL_VERSION as u64) as u32,
        load_session: agent_caps
            .and_then(|caps| caps.get("loadSession"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        image: agent_caps
            .and_then(|caps| caps.get("promptCapabilities"))
            .and_then(|caps| caps.get("image"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // `sessionCapabilities.list` is an object, not a bool: the spec gates
        // the method on the key being present at all, and the object carries
        // only `_meta`. Treat any non-null value as support.
        session_list: agent_caps
            .and_then(|caps| caps.get("sessionCapabilities"))
            .and_then(|caps| caps.get("list"))
            .is_some_and(|value| !value.is_null()),
        auth_methods: response
            .get("authMethods")
            .and_then(Value::as_array)
            .map(|methods| {
                methods
                    .iter()
                    .filter_map(|method| {
                        let id = method
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .or_else(|| {
                                method
                                    .get("methodId")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|value| !value.is_empty())
                            })?;
                        let optional_string = |key| {
                            method
                                .get(key)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string)
                        };
                        Some(AcpAuthMethod {
                            id: id.to_string(),
                            name: optional_string("name"),
                            description: optional_string("description"),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        agent_info: response
            .get("agentInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// Run `authenticate` when the agent advertises auth methods.
///
/// Tries each protocol method in advertised order and succeeds on the first
/// that works. Adapter-classified external setup is never sent to
/// `authenticate`; it becomes an actionable hard error if no later protocol
/// method succeeds. Tyde never proceeds to `session/new` unauthenticated.
async fn authenticate_if_required(
    bridge: &AcpBridge,
    capabilities: &AcpCapabilities,
    adapter: &dyn AcpAgentAdapter,
) -> Result<(), BackendDiscoveryError> {
    if capabilities.auth_methods.is_empty() {
        return Ok(());
    }

    let agent = adapter.display_name();
    let mut last_error = None;
    let mut external_requirements = Vec::new();
    for method in &capabilities.auth_methods {
        match adapter.auth_method_handling(method) {
            AcpAuthMethodHandling::ProtocolAuthenticate => {
                match bridge
                    .request("authenticate", json!({ "methodId": method.id.as_str() }))
                    .await
                {
                    Ok(_) => {
                        tracing::debug!("{agent}: authenticated via ACP method '{}'", method.id);
                        return Ok(());
                    }
                    Err(err) => {
                        tracing::debug!("{agent}: ACP auth method '{}' failed: {err}", method.id);
                        last_error = Some(err);
                    }
                }
            }
            AcpAuthMethodHandling::ExternalSetup { instruction } => {
                external_requirements.push((&method.id, instruction));
            }
        }
    }

    if let [(method_id, instruction)] = external_requirements.as_slice() {
        return Err(BackendDiscoveryError::authentication_required(format!(
            "{agent} authentication required via '{method_id}'. {instruction}"
        )));
    }
    if !external_requirements.is_empty() {
        let methods = external_requirements
            .iter()
            .map(|(method_id, instruction)| format!("'{method_id}': {instruction}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(BackendDiscoveryError::authentication_required(format!(
            "{agent} authentication requires external setup. Complete one of: {methods}"
        )));
    }

    Err(format!(
        "{agent} requires authentication and every advertised method failed \
         (tried: {}). Last error: {}",
        capabilities
            .auth_methods
            .iter()
            .map(|method| method.id.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        last_error.unwrap_or_else(|| "no methods advertised".to_string())
    )
    .into())
}

#[derive(Clone)]
pub struct KiroCommandHandle {
    inner: Arc<KiroInner>,
}

impl KiroCommandHandle {
    pub async fn execute(&self, command: SessionCommand) -> Result<(), String> {
        self.inner.execute(command).await
    }

    async fn handle_follow_up(&self, payload: SendMessagePayload) -> Result<(), String> {
        if payload.tool_response.is_some() {
            return self.inner.answer_pending_tool_response(payload).await;
        }
        self.execute(SessionCommand::SendMessage {
            origin: payload.origin,
            message: payload.message,
            images: crate::backend::protocol_images_to_attachments(payload.images),
        })
        .await
    }
}

pub struct KiroSession {
    inner: Arc<KiroInner>,
}

impl KiroSession {
    /// Start a session for a specific ACP agent.
    ///
    /// `agent` of `None` means the built-in Kiro agent, which is what a
    /// session recorded before ACP launch profiles existed resumes as.
    pub async fn spawn_for_agent(
        workspace_roots: &[String],
        agent: Option<&protocol::AcpAgentSpec>,
        resume_id: Option<&str>,
        initial_model: Option<&str>,
        startup_mcp_servers: &[StartupMcpServer],
        config: &ResolvedSpawnConfig,
        storage_root: Option<&Path>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), String> {
        let (adapter, steering_content) = match agent {
            Some(spec) => {
                adapter_for_session(spec, config, storage_root, startup_mcp_servers).await?
            }
            None => (
                kiro_adapter(None),
                render_combined_spawn_instructions(config),
            ),
        };
        Self::spawn_with_mode(
            workspace_roots,
            KiroSpawnMode {
                ephemeral: false,
                admin_session: false,
                resume_id,
                initial_model,
                startup_mcp_servers,
                steering_content: steering_content.as_deref(),
                adapter,
                probe_deadline: None,
            },
        )
        .await
        .map_err(String::from)
    }

    async fn spawn_schema_probe(
        workspace_roots: &[String],
        adapter: Arc<dyn AcpAgentAdapter>,
        probe_deadline: tokio::time::Instant,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), BackendDiscoveryError> {
        Self::spawn_with_mode(
            workspace_roots,
            KiroSpawnMode {
                ephemeral: true,
                admin_session: true,
                resume_id: None,
                initial_model: None,
                startup_mcp_servers: &[],
                steering_content: None,
                adapter,
                probe_deadline: Some(probe_deadline),
            },
        )
        .await
    }

    async fn spawn_with_mode(
        workspace_roots: &[String],
        mode: KiroSpawnMode<'_>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), BackendDiscoveryError> {
        let adapter = mode.adapter.clone();
        let roots = await_kiro_stage(
            mode.probe_deadline,
            KiroSchemaProbeStage::WorkspaceSetup,
            adapter.resolve_roots(
                workspace_roots,
                AcpSessionKind {
                    admin_session: mode.admin_session,
                    ephemeral: mode.ephemeral,
                },
            ),
        )
        .await?;
        let configured_workspace_roots =
            crate::backend::session_workspace_roots(workspace_roots, &roots.scope_root)?;

        let mut spawn_spec = adapter.spawn_spec(&roots)?;
        if let Some(model) = mode
            .initial_model
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            spawn_spec.local_args.push("--model".to_string());
            spawn_spec.local_args.push(model.to_string());
        }

        let acp_program = spawn_spec.local_program.clone();
        let agent_label = adapter.display_name().to_string();
        let (bridge, inbound_rx) =
            await_kiro_stage(mode.probe_deadline, KiroSchemaProbeStage::AcpSpawn, async {
                AcpBridge::spawn(spawn_spec).await.map_err(|err| {
                    format!("Failed to start {agent_label} executable '{acp_program}': {err}")
                })
            })
            .await?;

        let initialize_response = await_kiro_stage(
            mode.probe_deadline,
            KiroSchemaProbeStage::Initialize,
            bridge.request("initialize", acp_initialize_params(adapter.as_ref())),
        )
        .await?;
        let mut capabilities = parse_capabilities(&initialize_response);
        adapter.normalize_capabilities(&mut capabilities);

        // Adapter-specific external setup remains a hard gate; protocol auth
        // methods must succeed before a session can be created.
        authenticate_if_required(&bridge, &capabilities, adapter.as_ref()).await?;

        let direct_resume = mode
            .resume_id
            .filter(|_| adapter.resumes_on_fresh_connection());
        let session_result: Result<(String, Value), String> = async {
            if let Some(id) = direct_resume {
                return Ok((id.to_owned(), Value::Null));
            }
            let mut session_params = json!({
                "cwd": tyde_process_env::launch::WorkspacePath::host(&roots.session_cwd)?.execution_string()?,
                "mcpServers": acp_mcp_servers_json(adapter.acp_mcp_servers(mode.startup_mcp_servers))
            });
            adapter.decorate_session_new(
                &mut session_params,
                &AcpRequestCtx {
                    session_id: "",
                    model: None,
                    mode: None,
                    system_prompt: mode.steering_content,
                    workspace_roots: configured_workspace_roots.as_deref().unwrap_or(&[]),
                    capabilities: &capabilities,
                },
            )?;
            let session_started = await_kiro_stage(
                mode.probe_deadline,
                KiroSchemaProbeStage::SessionNew,
                bridge.request("session/new", session_params),
            )
            .await?;

            let session_id = session_started
                .get("sessionId")
                .and_then(Value::as_str)
                .or_else(|| {
                    session_started
                        .get("session")
                        .and_then(|v| v.get("sessionId"))
                        .and_then(Value::as_str)
                })
                .ok_or_else(|| format!("{agent_label} session/new response missing sessionId"))?
                .to_string();

            Ok((session_id, session_started))
        }
        .await;

        let (session_id, mut session_started) = session_result?;
        adapter.normalize_session_settings(&mut session_started);
        tracing::info!(
            target: "tyde_acp_resume",
            phase = "startup",
            backend = ?adapter.backend_kind(),
            identity_present = !session_id.is_empty(),
            "ACP connection initialized"
        );

        let backend_kind = adapter.backend_kind();
        let initial_model = extract_current_model(&session_started);
        let initial_mode = extract_current_mode(&session_started, backend_kind);
        let initial_thought_level = extract_current_thought_level(&session_started, backend_kind);
        let known_thought_levels = extract_known_thought_levels(&session_started, backend_kind);
        let thought_levels_by_model =
            extract_thought_levels_by_model(&session_started, backend_kind);

        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let capacity_probe = (!mode.admin_session)
            .then(|| adapter.capacity_probe_spec(&roots))
            .flatten();
        let agent_name = adapter.agent_name().to_owned();
        let emitter = Arc::new(TurnEmitter::new_for_agent(event_tx, AgentName(&agent_name)));
        let inner = Arc::new(KiroInner {
            failure_emitter: Arc::clone(&emitter),
            relocation_wake: tokio::sync::watch::channel(()).0,
            adapter,
            capabilities,
            bridge: Arc::new(bridge),
            emitter,
            shutting_down: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
            workspace_reload_in_progress: AtomicBool::new(false),
            capacity_probe,
            in_flight_prompts: AtomicUsize::new(0),
            native_sessions: AcpStateActor::spawn(NativeSessionRoutes::default()),
            antigravity_continuation_wake: Arc::new(tokio::sync::Notify::new()),
            state: KiroStateActor::spawn(KiroState {
                session_id,
                workspace_root: roots.scope_root,
                workspace_roots: configured_workspace_roots,
                admin_session: mode.admin_session,
                steering_content: mode.steering_content.map(|s| s.to_string()),
                startup_mcp_servers: mode.startup_mcp_servers.to_vec(),
                model: initial_model,
                mode: initial_mode,
                thought_level: initial_thought_level,
                known_models: extract_known_models(&session_started),
                known_modes: extract_known_modes(&session_started, backend_kind),
                known_thought_levels,
                thought_levels_by_model,
                model_config_id: acp_config_id(&session_started, "model"),
                mode_config_id: acp_config_id(&session_started, acp_mode_category(backend_kind)),
                thought_level_config_id: acp_thought_level_config_id(
                    &session_started,
                    backend_kind,
                ),
                slash_commands: None,
                active_response: None,
                active_stream_text: String::new(),
                active_stream_tool_calls: Vec::new(),
                active_tool_contexts: HashMap::new(),
                tool_call_aliases: HashMap::new(),
                completed_tool_call_ids: HashSet::new(),
                tool_call_occurrences: HashMap::new(),
                cancelled: false,
                provider_turn_quarantined: false,
                replaying_history: false,
                replay_session_id: None,
                replay_assistant_identity: None,
                replay_assistant_text: String::new(),
                replay_assistant_reasoning: String::new(),
                replay_assistant_message_emitted_since_user: false,
                replay_error: None,
                grok_turn_sequence: 0,
                native_child: false,
                grok_request_usages: Vec::new(),
                grok_last_message_id: None,
                grok_pending_response_end: None,
                grok_pending_turn_end: None,
                pending_grok_exit_plan_mode: None,
                opencode_turn_sequence: 0,
                opencode_request_usages: Vec::new(),
                opencode_provider_request_ids: HashSet::new(),
                opencode_active_provider_message_id: None,
                opencode_pending_response_usage: None,
                opencode_cumulative_usage: TokenUsage::default(),
                opencode_current_context_usage: None,
                pending_compaction: None,
                ..Default::default()
            }),
        });

        let forward_inner = Arc::clone(&inner);
        crate::backend::subprocess::spawn(async move {
            let mut rx = inbound_rx;
            while let Some(msg) = rx.recv().await {
                forward_inner.handle_inbound(msg).await;
            }
        });

        // A direct resume publishes SessionStarted only after the native load succeeds.
        if direct_resume.is_none() {
            inner
                .state
                .with({
                    let emitter = Arc::clone(&inner.emitter);
                    let adapter = Arc::clone(&inner.adapter);
                    move |state| {
                        emitter.session_started(&state.session_id);
                        if let Some(notice) = adapter.startup_warning() {
                            emitter.warning_message(notice);
                        }
                    }
                })
                .await
        }

        Ok((Self { inner }, event_rx))
    }

    pub fn command_handle(&self) -> KiroCommandHandle {
        KiroCommandHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) async fn set_subagent_emitter(&self, emitter: Arc<dyn SubAgentEmitter>) {
        self.inner.set_capacity_emitter(emitter).await;
    }

    pub async fn shutdown(self) {
        self.inner.shutdown().await;
    }
}

#[derive(Default)]
struct KiroState {
    capacity: KiroCapacityState,
    prompt_admission: KiroAdmissionState,
    inbound_admission: KiroAdmissionState,
    native_child_sessions: HashSet<String>,
    native_owned_children: Vec<Arc<KiroInner>>,
    native_relay_tasks: tokio::task::JoinSet<()>,
    session_id: String,
    workspace_root: String,
    workspace_roots: Option<Vec<String>>,
    admin_session: bool,
    steering_content: Option<String>,
    startup_mcp_servers: Vec<StartupMcpServer>,
    model: Option<String>,
    mode: Option<String>,
    thought_level: Option<String>,
    known_models: Vec<Value>,
    known_modes: Vec<Value>,
    known_thought_levels: Vec<Value>,
    thought_levels_by_model: std::collections::BTreeMap<String, Vec<protocol::SelectOption>>,
    model_config_id: Option<String>,
    mode_config_id: Option<String>,
    thought_level_config_id: Option<String>,
    /// The set last advertised on the stream. Consulted to deliver an invoking
    /// message verbatim, and so only a real change is published again.
    slash_commands: Option<SlashCommandCatalog>,
    /// Exactly what the agent advertised, before its adapter filters the set.
    advertised_slash_commands: Option<SlashCommandCatalog>,
    prompt_steering: PromptSteering,
    active_response: Option<ResponseHandle>,
    active_stream_text: String,
    active_stream_tool_calls: Vec<ToolUseData>,
    active_tool_contexts: HashMap<String, KiroToolContext>,
    tool_call_aliases: HashMap<String, String>,
    /// Canonical ids whose call already reached a terminal completion.
    /// Providers reuse short ids (`T1`, `call_1`) across sequential calls;
    /// merging a reused id into the finished call's identity would silently
    /// swallow the new call's request and completion downstream, so a new
    /// `tool_call` for a completed id mints a fresh occurrence id instead.
    completed_tool_call_ids: HashSet<String>,
    /// Occurrences seen per reused canonical id; monotonic for the life of
    /// the session so minted ids never collide with earlier occurrences.
    tool_call_occurrences: HashMap<String, u64>,
    cancelled: bool,
    provider_turn_quarantined: bool,
    replaying_history: bool,
    replay_session_id: Option<String>,
    replay_assistant_identity: Option<KiroReplayMessageIdentity>,
    replay_assistant_text: String,
    replay_assistant_reasoning: String,
    replay_assistant_message_emitted_since_user: bool,
    replay_user_message_index: usize,
    replay_error: Option<String>,
    grok_turn_sequence: u64,
    native_child: bool,
    /// Set once a routed native child finalizes a turn. Owned children stay
    /// registered for late-output attribution after that; they are not
    /// outstanding work unless a later native response or tool reopens.
    native_child_turn_completed: bool,
    grok_request_usages: Vec<GrokRequestUsage>,
    grok_last_message_id: Option<ChatMessageId>,
    grok_pending_response_end: Option<Value>,
    grok_pending_turn_end: Option<Value>,
    /// Outstanding `x.ai/exit_plan_mode` JSON-RPC request. Grok waits on this
    /// instead of auto-completing the tool; Tyde answers it after the user
    /// approves or rejects the plan card.
    pending_grok_exit_plan_mode: Option<PendingGrokExitPlanMode>,
    opencode_turn_sequence: u64,
    opencode_request_usages: Vec<(TokenUsage, Option<ChatMessageId>)>,
    opencode_provider_request_ids: HashSet<String>,
    opencode_active_provider_message_id: Option<String>,
    opencode_pending_response_usage: Option<Value>,
    opencode_cumulative_usage: TokenUsage,
    opencode_current_context_usage: Option<CurrentContextUsage>,
    pending_questions: Vec<String>,
    pending_antigravity_questions: HashMap<String, PendingAntigravityQuestion>,
    antigravity_turn_sequence: u64,
    antigravity_emitted_request_ids: HashSet<String>,
    antigravity_turn_requests: Vec<super::adapter::AcpRequestUsageRecord>,
    antigravity_attached_request_ids: HashSet<String>,
    antigravity_seen_terminal_responses: usize,
    antigravity_active_response_start_terminal_responses: usize,
    antigravity_active_provider_message_id: Option<String>,
    antigravity_turn_spawned_children: usize,
    antigravity_active_child_relays: usize,
    antigravity_turn_baseline_system_messages: usize,
    antigravity_turn_baseline_planner_responses: usize,
    antigravity_turn_received_text_non_ws: usize,
    antigravity_cumulative_usage: TokenUsage,
    antigravity_current_context_usage: Option<CurrentContextUsage>,
    pending_compaction: Option<PendingGrokCompaction>,
}

/// Admission of steers into the prompt that is running. Only a backend that
/// calls `KiroBackend::steer_with_prompt` ever uses it.
#[derive(Default)]
struct PromptSteering {
    slot: SteerSlot,
    /// Inputs taken from the caller whose handling has not finished.
    accepted_inputs: usize,
    /// One of those inputs is a prompt the agent has been given.
    dispatched: bool,
    waiting: Vec<oneshot::Sender<()>>,
}

#[derive(Default)]
enum SteerSlot {
    /// No prompt is outstanding, or the turn has begun to settle.
    #[default]
    Closed,
    Open(oneshot::Sender<PendingSteer>),
    /// The running prompt owns a steer the agent has not acknowledged yet.
    Taken,
}

/// A steer already written to the agent, owned by the prompt it joined.
struct PendingSteer {
    request: AcpSubmittedRequest,
    payload: SendMessagePayload,
    outcome: oneshot::Sender<SteerOutcome>,
}

enum SteerAdmission {
    Submitted(oneshot::Receiver<SteerOutcome>),
    /// An accepted prompt has not reached the agent, or another steer is
    /// unacknowledged. Ask again once the state changes.
    Wait(oneshot::Receiver<()>, SendMessagePayload),
    Refused(SteerOutcome),
}

impl PromptSteering {
    fn wake(&mut self) {
        for waiter in self.waiting.drain(..) {
            let _ = waiter.send(());
        }
    }

    fn open(&mut self) -> oneshot::Receiver<PendingSteer> {
        let (slot, steers) = oneshot::channel();
        self.slot = SteerSlot::Open(slot);
        self.wake();
        steers
    }

    /// Close the slot unless a steer already took it. Returns whether one did.
    fn close_unless_taken(&mut self) -> bool {
        if matches!(self.slot, SteerSlot::Taken) {
            return true;
        }
        self.slot = SteerSlot::Closed;
        false
    }

    fn end_prompt(&mut self) {
        self.slot = SteerSlot::Closed;
        self.dispatched = false;
        self.wake();
    }

    fn input_finished(&mut self) {
        self.accepted_inputs = self.accepted_inputs.saturating_sub(1);
        self.wake();
    }
}

impl KiroState {
    /// Decide a steer and write it to the agent in one transition, so it can
    /// neither overtake the prompt it joins nor reach a turn that has ended.
    fn admit_steer(
        &mut self,
        permit: AcpRequestPermit,
        params: Value,
        payload: SendMessagePayload,
        emitter: &TurnEmitter,
    ) -> SteerAdmission {
        let running = !self.cancelled && !self.provider_turn_quarantined;
        let steering = &mut self.prompt_steering;
        let slot = match std::mem::take(&mut steering.slot) {
            SteerSlot::Open(slot) if running => slot,
            unavailable => {
                let taken = running && matches!(unavailable, SteerSlot::Taken);
                steering.slot = unavailable;
                if taken || steering.accepted_inputs > usize::from(steering.dispatched) {
                    let (wake, woken) = oneshot::channel();
                    steering.waiting.push(wake);
                    return SteerAdmission::Wait(woken, payload);
                }
                // The prompt has answered, but the turn still runs on its children
                // or tools and has no prompt left to join.
                let continuing = running
                    && steering.dispatched
                    && (self.antigravity_turn_spawned_children > 0
                        || !emitter.open_foreground_tool_ids().is_empty());
                return SteerAdmission::Refused(if continuing {
                    SteerOutcome::Unsupported(payload)
                } else {
                    SteerOutcome::NoActiveTurn(payload)
                });
            }
        };
        // The agent holds a command until the turn ends, and a turn blocked on
        // the user takes their answer, not a message.
        if payload.tool_response.is_some()
            || !self.pending_antigravity_questions.is_empty()
            || [&self.slash_commands, &self.advertised_slash_commands]
                .into_iter()
                .any(|commands| {
                    crate::backend::invokes_slash_command(commands.as_ref(), &payload.message)
                })
        {
            steering.slot = SteerSlot::Open(slot);
            return SteerAdmission::Refused(SteerOutcome::Unsupported(payload));
        }
        let (outcome, decided) = oneshot::channel();
        let steer = PendingSteer {
            request: permit.submit("session/prompt", params),
            payload,
            outcome,
        };
        steering.slot = SteerSlot::Taken;
        match slot.send(steer) {
            Ok(()) => SteerAdmission::Submitted(decided),
            // The turn's task was torn down with the session.
            Err(_) => SteerAdmission::Refused(SteerOutcome::Closed),
        }
    }
}

/// The failure a completed `session/prompt` reports in its result.
fn prompt_failure(response: &Value) -> Option<String> {
    let stop_reason = response.get("stopReason").and_then(Value::as_str)?;
    ["failed", "error"]
        .iter()
        .any(|failed| stop_reason.eq_ignore_ascii_case(failed))
        .then(|| {
            response
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| response.get("message").and_then(Value::as_str))
                .unwrap_or("Agent prompt failed")
                .to_owned()
        })
}

/// Session state a prompt is built from.
struct PromptContext {
    session_id: String,
    model: Option<String>,
    mode: Option<String>,
    steering: Option<String>,
    workspace_roots: Option<Vec<String>>,
}

impl PromptContext {
    fn read(state: &KiroState) -> Self {
        Self {
            session_id: state.session_id.clone(),
            model: state.model.clone(),
            mode: state.mode.clone(),
            steering: state.steering_content.clone(),
            workspace_roots: state.workspace_roots.clone(),
        }
    }
}

struct PendingGrokCompaction {
    tokens_before: Option<u64>,
    tokens_after: Option<u64>,
    failed_message: Option<String>,
}

struct GrokRequestUsage {
    usage: TokenUsage,
    current_context_usage: Option<CurrentContextUsage>,
    context_breakdown: Option<ContextBreakdown>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KiroReplayMessageIdentity {
    message_id: Option<ChatMessageId>,
}

impl KiroReplayMessageIdentity {
    fn new(message_id: Option<ChatMessageId>) -> Self {
        Self { message_id }
    }
}

#[derive(Clone)]
struct PendingToolCompletion {
    tool_result: Value,
    success: bool,
    error: Option<String>,
    task_update: Option<protocol::TaskList>,
}

#[derive(Clone)]
pub(crate) struct KiroToolContext {
    tool_name: String,
    pub(crate) tool_type: Value,
    is_mcp_tool: bool,
    request_emitted: bool,
    defer_request_until_completion: bool,
    pending_completion: Option<PendingToolCompletion>,
}

struct PendingGrokExitPlanMode {
    rpc_id: Value,
    tool_call_id: String,
}

struct PendingAntigravityQuestion {
    origin: AcpRequestOrigin,
    rpc_id: Value,
    form: super::adapters::antigravity::QuestionForm,
}

/// Runs an ACP agent's read-only usage command as a standalone process.
///
/// The command prints subscription usage and exits; it starts no session and no
/// model turn, so this is safe to call with no live agent.
pub(crate) async fn read_capacity_from_spec(spec: &AcpSpawnSpec) -> BackendCapacityState {
    let mut command = match crate::backend::subprocess::command(&spec.local_program) {
        Ok(command) => command,
        Err(_) => {
            return BackendCapacityState::Unavailable {
                reason: CapacityUnavailableReason::SourceUnreachable,
            };
        }
    };
    command.args(&spec.local_args);
    if let Some(cwd) = spec.local_cwd.as_deref() {
        command.current_dir(cwd);
    }
    command
        .stdin(crate::backend::subprocess::ProcessStdio::Null)
        .stdout(crate::backend::subprocess::ProcessStdio::Piped)
        .stderr(crate::backend::subprocess::ProcessStdio::Piped);
    let output = tokio::time::timeout(ACP_CAPACITY_TIMEOUT, command.output())
        .await
        .map_err(|_| CapacityUnavailableReason::SourceTimedOut)
        .and_then(|result| result.map_err(|_| CapacityUnavailableReason::SourceUnreachable));
    let output = match output {
        Ok(output) => output,
        Err(reason) => return BackendCapacityState::Unavailable { reason },
    };
    let mut capture = String::from_utf8_lossy(&output.stdout).into_owned();
    capture.push('\n');
    capture.push_str(&String::from_utf8_lossy(&output.stderr));
    tracing::debug!(
        success = output.status.success(),
        output_bytes = capture.len(),
        "Kiro usage probe completed"
    );
    if !output.status.success() {
        return BackendCapacityState::Unavailable {
            reason: CapacityUnavailableReason::SourceUnreachable,
        };
    }
    match map_kiro_capacity(&capture) {
        Ok(report) => BackendCapacityState::Known { report },
        Err(reason) => BackendCapacityState::Unavailable { reason },
    }
}

fn kiro_is_startup_mcp_tool(tool_name: &str, servers: &[StartupMcpServer]) -> bool {
    servers.iter().any(|server| {
        let marker = format!("@{}/", server.name);
        let grok_marker = format!("{}__", server.name);
        let opencode_marker = format!("{}_", server.name);
        let opencode_sanitized_marker = format!(
            "{}_",
            server
                .name
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() {
                        character
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        );
        tool_name
            .split_whitespace()
            .any(|part| part.contains(&marker))
            || tool_name.contains(&marker)
            || tool_name.starts_with(&grok_marker)
            || tool_name.starts_with(&opencode_marker)
            || tool_name.starts_with(&opencode_sanitized_marker)
    })
}

#[derive(Default)]
struct NativeSessionRoutes {
    children: HashMap<String, std::sync::Weak<KiroInner>>,
    pending: HashMap<String, Vec<(String, Value)>>,
}

struct KiroInner {
    relocation_wake: tokio::sync::watch::Sender<()>,
    adapter: Arc<dyn AcpAgentAdapter>,
    capabilities: AcpCapabilities,
    bridge: Arc<AcpBridge>,
    emitter: Arc<TurnEmitter>,
    state: KiroStateActor,
    shutting_down: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    failure_emitter: Arc<TurnEmitter>,
    workspace_reload_in_progress: AtomicBool,
    capacity_probe: Option<AcpSpawnSpec>,
    in_flight_prompts: AtomicUsize,
    native_sessions: AcpStateActor<NativeSessionRoutes>,
    antigravity_continuation_wake: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct KiroCapacityState {
    emitter: Option<Arc<dyn SubAgentEmitter>>,
    read_at: Option<std::time::Instant>,
    in_flight: bool,
}

struct AcpWorkspaceReload<'a>(&'a AtomicBool);

impl Drop for AcpWorkspaceReload<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KiroAdmissionPhase {
    Prompt,
    RelocationCandidate,
    Relocation,
    Compaction,
    Inbound,
}

struct KiroAdmissionWaiter {
    id: u64,
    phase: KiroAdmissionPhase,
    reply: oneshot::Sender<()>,
}

#[derive(Default)]
struct KiroAdmissionState {
    active: Option<(u64, KiroAdmissionPhase)>,
    waiting: VecDeque<KiroAdmissionWaiter>,
}

impl KiroAdmissionState {
    fn admit_waiters(&mut self) {
        while self.active.is_none() {
            let Some(waiter) = self.waiting.pop_front() else {
                break;
            };
            if waiter.reply.send(()).is_ok() {
                self.active = Some((waiter.id, waiter.phase));
            }
        }
    }

    fn try_admit(&mut self, id: u64, phase: KiroAdmissionPhase) -> bool {
        self.admit_waiters();
        if self.active.is_some() {
            return false;
        }
        self.active = Some((id, phase));
        true
    }

    fn release(&mut self, id: u64) {
        self.waiting.retain(|waiter| waiter.id != id);
        if self.active.is_some_and(|(active, _)| active == id) {
            self.active = None;
        }
        self.admit_waiters();
    }

    fn relocating(&self) -> bool {
        self.active
            .is_some_and(|(_, phase)| phase == KiroAdmissionPhase::Relocation)
    }
}

type KiroStateChange = Box<dyn FnOnce(&mut KiroState) + Send>;

enum KiroStateTransition {
    Now(KiroStateChange),
    AfterRelocation(KiroStateChange),
}

#[derive(Clone)]
struct KiroStateActor {
    transitions: mpsc::UnboundedSender<KiroStateTransition>,
    next_admission: Arc<AtomicU64>,
}

impl KiroStateActor {
    fn spawn(mut state: KiroState) -> Self {
        let (transitions, mut inbox) = mpsc::unbounded_channel::<KiroStateTransition>();
        crate::backend::subprocess::spawn(async move {
            let mut held = VecDeque::new();
            while let Some(transition) = inbox.recv().await {
                match transition {
                    KiroStateTransition::Now(change) => change(&mut state),
                    KiroStateTransition::AfterRelocation(change) => {
                        if state.prompt_admission.relocating() {
                            held.push_back(change);
                        } else {
                            change(&mut state);
                        }
                    }
                }
                while !state.prompt_admission.relocating()
                    && let Some(change) = held.pop_front()
                {
                    change(&mut state);
                }
            }
        });
        Self {
            transitions,
            next_admission: Arc::new(AtomicU64::new(1)),
        }
    }

    async fn with<R: Send + 'static>(
        &self,
        transition: impl FnOnce(&mut KiroState) -> R + Send + 'static,
    ) -> R {
        self.run(KiroStateTransition::Now, transition).await
    }

    async fn with_after_relocation<R: Send + 'static>(
        &self,
        transition: impl FnOnce(&mut KiroState) -> R + Send + 'static,
    ) -> R {
        self.run(KiroStateTransition::AfterRelocation, transition)
            .await
    }

    fn apply(&self, transition: impl FnOnce(&mut KiroState) + Send + 'static) {
        let _ = self
            .transitions
            .send(KiroStateTransition::Now(Box::new(transition)));
    }

    async fn run<R: Send + 'static>(
        &self,
        kind: fn(KiroStateChange) -> KiroStateTransition,
        transition: impl FnOnce(&mut KiroState) -> R + Send + 'static,
    ) -> R {
        let (reply, result) = oneshot::channel();
        self.transitions
            .send(kind(Box::new(move |state| {
                if reply.is_closed() {
                    return;
                }
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| transition(state)));
                let _ = reply.send(outcome);
            })))
            .unwrap_or_else(|_| panic!("ACP session owner stopped while its adapter is live"));
        match result.await {
            Ok(Ok(value)) => value,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!("ACP session owner dropped a transition"),
        }
    }

    fn admission(&self, phase: KiroAdmissionPhase) -> KiroAdmission {
        KiroAdmission {
            state: self.clone(),
            id: self.next_admission.fetch_add(1, Ordering::Relaxed),
            phase,
        }
    }

    async fn admit(&self, phase: KiroAdmissionPhase) -> KiroAdmission {
        // Armed before enqueue: dropping a waiter or a just-admitted caller
        // always removes its reservation, including the reply-delivery race.
        let admission = self.admission(phase);
        let id = admission.id;
        let (reply, result) = oneshot::channel();
        self.apply(move |state| {
            let slot = if phase == KiroAdmissionPhase::Inbound {
                &mut state.inbound_admission
            } else {
                &mut state.prompt_admission
            };
            slot.waiting
                .push_back(KiroAdmissionWaiter { id, phase, reply });
            slot.admit_waiters();
        });
        result
            .await
            .expect("ACP session owner dropped admission reply");
        admission
    }
}

struct KiroAdmission {
    state: KiroStateActor,
    id: u64,
    phase: KiroAdmissionPhase,
}

impl KiroAdmission {
    fn release(state: &mut KiroState, id: u64, phase: KiroAdmissionPhase) {
        if phase == KiroAdmissionPhase::Inbound {
            state.inbound_admission.release(id);
        } else {
            if phase == KiroAdmissionPhase::Compaction
                && state
                    .prompt_admission
                    .active
                    .is_some_and(|(active, _)| active == id)
            {
                state.pending_compaction = None;
            }
            if matches!(
                phase,
                KiroAdmissionPhase::Prompt | KiroAdmissionPhase::Compaction
            ) && state
                .prompt_admission
                .active
                .is_some_and(|(active, _)| active == id)
            {
                state.prompt_steering.end_prompt();
            }
            state.prompt_admission.release(id);
        }
    }

    async fn finish(self) {
        let id = self.id;
        let phase = self.phase;
        self.state
            .with(move |state| Self::release(state, id, phase))
            .await;
    }
}

impl Drop for KiroAdmission {
    fn drop(&mut self) {
        let id = self.id;
        let phase = self.phase;
        self.state
            .apply(move |state| Self::release(state, id, phase));
    }
}

impl KiroInner {
    async fn set_workspace_roots(
        self: &Arc<Self>,
        workspace_roots: Vec<String>,
    ) -> Result<(), crate::backend::WorkspaceRelocationError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(crate::backend::WorkspaceRelocationError::Rejected(
                "ACP native session has closed".to_owned(),
            ));
        }
        if !self.capabilities.load_session {
            return Err(crate::backend::WorkspaceRelocationError::Rejected(
                "ACP workspace relocation requires a local provider with session/load support"
                    .to_owned(),
            ));
        }
        let roots = crate::backend::validate_local_workspace_roots(workspace_roots)
            .map_err(crate::backend::WorkspaceRelocationError::Rejected)?;
        let native_work = self.running_native_children().await;
        tracing::info!(target: "tyde_project_entry_diagnostic", native_work, "ACP native relocation pre-admission");
        if native_work > 0 {
            return Err(crate::backend::WorkspaceRelocationError::Busy);
        }
        let prompt_guard = self
            .state
            .admission(KiroAdmissionPhase::RelocationCandidate);
        let admission_id = prompt_guard.id;
        if !self
            .state
            .with(move |state| {
                state
                    .prompt_admission
                    .try_admit(admission_id, KiroAdmissionPhase::RelocationCandidate)
            })
            .await
        {
            return Err(crate::backend::WorkspaceRelocationError::Busy);
        }
        tracing::info!(target: "tyde_project_entry_diagnostic", "ACP native relocation inbound fence entered");
        self.bridge
            .sync_inbound()
            .await
            .map_err(crate::backend::WorkspaceRelocationError::Rejected)?;
        tracing::info!(target: "tyde_project_entry_diagnostic", "ACP native relocation inbound fence settled");
        let running_children = self.running_native_children().await;
        let inner = Arc::clone(self);
        let (session_id, previous_root, startup_mcp_servers, settings) = self
            .state
            .with(move |state| {
                if inner.shutting_down.load(Ordering::Acquire)
                    || inner.in_flight_prompts.load(Ordering::SeqCst) > 0
                    || state.active_response.is_some()
                    || !state.active_tool_contexts.is_empty()
                    || !state.pending_questions.is_empty()
                    || state.pending_compaction.is_some()
                    || state.replaying_history
                    || running_children > 0
                {
                    tracing::info!(
                        in_flight_prompts = inner.in_flight_prompts.load(Ordering::SeqCst),
                        active_response = state.active_response.is_some(),
                        active_tools = state.active_tool_contexts.len(),
                        compaction = state.pending_compaction.is_some(),
                        replaying = state.replaying_history,
                        retained_children = state.native_owned_children.len(),
                        running_children,
                        "Deferring ACP workspace relocation until native work settles"
                    );
                    return Err(crate::backend::WorkspaceRelocationError::Busy);
                }
                state.prompt_admission.active =
                    Some((admission_id, KiroAdmissionPhase::Relocation));
                let mut settings = json!({"model": state.model, "mode": state.mode});
                if let Some(thought_level) = state.thought_level.as_ref() {
                    settings["reasoning_effort"] = Value::String(thought_level.clone());
                }
                Ok((
                    state.session_id.clone(),
                    state.workspace_root.clone(),
                    state.startup_mcp_servers.clone(),
                    settings,
                ))
            })
            .await?;
        let this = Arc::clone(self);
        let (outcome_tx, outcome_rx) = oneshot::channel();
        crate::backend::subprocess::spawn(async move {
            let outcome = this
                .reload_workspace(
                    &roots,
                    session_id,
                    previous_root,
                    startup_mcp_servers,
                    settings,
                )
                .await;
            // Released before the caller wakes, so its immediate rollback of an
            // unknown outcome is admitted rather than refused as busy.
            prompt_guard.finish().await;
            if let Err(Err(error)) = outcome_tx.send(outcome) {
                tracing::warn!(
                    outcome = error.kind(),
                    backend = ?this.adapter.backend_kind(),
                    "ACP workspace relocation failed with no caller waiting"
                );
                this.emitter.backend_error(&format!(
                    "The provider could not finish changing workspace roots ({}) after the \
                     request was abandoned; reopen the saved conversation before continuing.",
                    error.kind()
                ));
            }
        });
        outcome_rx.await.map_err(|_| {
            crate::backend::WorkspaceRelocationError::OutcomeUnknown(
                "ACP workspace relocation task ended without an outcome".to_owned(),
            )
        })?
    }

    /// Moves the provider session to `roots`. Runs in the relocation's owner
    /// task while it owns prompt admission.
    async fn reload_workspace(
        self: &Arc<Self>,
        roots: &[String],
        session_id: String,
        previous_root: String,
        startup_mcp_servers: Vec<StartupMcpServer>,
        settings: Value,
    ) -> Result<(), crate::backend::WorkspaceRelocationError> {
        let cwd = &roots[0];
        self.workspace_reload_in_progress
            .store(true, Ordering::Release);
        let reload_guard = AcpWorkspaceReload(&self.workspace_reload_in_progress);
        tracing::info!(roots = roots.len(), backend = ?self.adapter.backend_kind(), "Reloading ACP session in new workspace roots");
        let kind = self.adapter.backend_kind();
        let mut antigravity_rollback: Option<(PathBuf, Vec<u8>, Vec<u8>)> = None;
        if kind == protocol::BackendKind::Grok {
            let mut children = self
                .state
                .with(|state| state.native_owned_children.clone())
                .await;
            let mut retained = Vec::new();
            while let Some(child) = children.pop() {
                let (id, previous, nested) = child
                    .state
                    .with(|state| {
                        (
                            state.session_id.clone(),
                            state.workspace_root.clone(),
                            state.native_owned_children.clone(),
                        )
                    })
                    .await;
                retained.push((id, previous));
                children.extend(nested);
            }
            // Native close/load retains the engine's owned-child identity map;
            // replacing the process discards it even when transcripts survive.
            let mut closing = retained
                .iter()
                .rev()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            closing.push(session_id.clone());
            for id in closing {
                self.bridge
                    .request("_x.ai/session/close", json!({"sessionId": id}))
                    .await
                    .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            }
            self.bridge
                .sync_inbound()
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            for (id, previous) in retained.iter().rev() {
                crate::backend::grok::relocate_workspace_session(id, previous, cwd)
                    .await
                    .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            }
            crate::backend::grok::relocate_workspace_session(&session_id, &previous_root, cwd)
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
        } else if kind == protocol::BackendKind::Opencode {
            let spec = self
                .adapter
                .spawn_spec(&super::adapter::AcpSessionRoots {
                    session_cwd: cwd.clone(),
                    scope_root: cwd.clone(),
                })
                .map_err(crate::backend::WorkspaceRelocationError::Rejected)?;
            let program = spec.local_program.clone();
            self.bridge
                .restart_local(spec, async {
                    crate::backend::opencode::relocate_workspace_session(
                        &program,
                        &session_id,
                        &previous_root,
                        cwd,
                    )
                    .await
                })
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            let initialized = self
                .bridge
                .request("initialize", acp_initialize_params(self.adapter.as_ref()))
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            let capabilities = parse_capabilities(&initialized);
            authenticate_if_required(&self.bridge, &capabilities, self.adapter.as_ref())
                .await
                .map_err(|error| {
                    crate::backend::WorkspaceRelocationError::OutcomeUnknown(error.into())
                })?;
        } else if kind == protocol::BackendKind::Antigravity {
            self.bridge
                .request("session/close", json!({"sessionId": session_id}))
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            let spec = self
                .adapter
                .spawn_spec(&super::adapter::AcpSessionRoots {
                    session_cwd: cwd.clone(),
                    scope_root: cwd.clone(),
                })
                .map_err(crate::backend::WorkspaceRelocationError::Rejected)?;
            let storage_root = self.adapter.storage_root();
            let mut moved = None;
            self.bridge
                .restart_local(spec, async {
                    moved = Some(
                        crate::backend::antigravity::relocate_workspace_session(
                            storage_root,
                            &session_id,
                            &previous_root,
                            roots,
                        )
                        .await?,
                    );
                    Ok(())
                })
                .await
                .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
            antigravity_rollback = moved;
        }
        let steering = self
            .state
            .with(|state| state.steering_content.clone())
            .await;
        let load_result: Result<Value, String> = async {
            if kind == protocol::BackendKind::Antigravity {
                let initialized = self
                    .bridge
                    .request("initialize", acp_initialize_params(self.adapter.as_ref()))
                    .await?;
                let capabilities = parse_capabilities(&initialized);
                authenticate_if_required(&self.bridge, &capabilities, self.adapter.as_ref())
                    .await
                    .map_err(String::from)?;
            }
            let mut load_params = json!({
                "sessionId": session_id,
                "cwd": tyde_process_env::launch::WorkspacePath::host(cwd).and_then(|path| path.execution_string())?,
                "mcpServers": acp_mcp_servers_json(self.adapter.acp_mcp_servers(&startup_mcp_servers)),
            });
            self.adapter.decorate_session_load(
                &mut load_params,
                &AcpRequestCtx {
                    session_id: &session_id,
                    model: None,
                    mode: None,
                    system_prompt: steering.as_deref(),
                    workspace_roots: roots,
                    capabilities: &self.capabilities,
                },
            )?;
            let response = self.bridge.request("session/load", load_params).await?;
            self.bridge.sync_inbound().await?;
            Ok(response)
        }
        .await;
        let response = match load_result {
            Ok(response) => response,
            Err(error) => {
                if let Some((db_path, before, after)) = antigravity_rollback
                    && let Err(rollback_error) =
                        crate::backend::antigravity::replace_antigravity_metadata(
                            &db_path, &after, &before,
                        )
                {
                    return Err(crate::backend::WorkspaceRelocationError::OutcomeUnknown(
                        format!("{error}; metadata rollback also failed: {rollback_error}"),
                    ));
                }
                return Err(crate::backend::WorkspaceRelocationError::OutcomeUnknown(
                    error,
                ));
            }
        };
        if let Some(reported) = response
            .get("cwd")
            .or_else(|| response.get("currentWorkingDirectory"))
            .or_else(|| response.pointer("/_meta/currentWorkingDirectory"))
            .and_then(Value::as_str)
            && reported
                != tyde_process_env::launch::WorkspacePath::host(cwd)
                    .and_then(|path| path.execution_string())
                    .map_err(crate::backend::WorkspaceRelocationError::Rejected)?
        {
            return Err(crate::backend::WorkspaceRelocationError::OutcomeUnknown(
                format!(
                    "ACP provider reported workspace {reported} instead of {cwd}; provider state must be reconciled"
                ),
            ));
        }
        {
            self.state
                .with({
                    let response = response.clone();
                    let roots = roots.to_vec();
                    let cwd = (*cwd).clone();
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        apply_acp_config_options(state, &response, adapter.backend_kind());
                        state.workspace_root = cwd.clone();
                        state.workspace_roots = Some(roots.to_vec());
                        let models = extract_known_models(&response);
                        if !models.is_empty() {
                            state.known_models = models;
                        }
                        let modes = extract_known_modes(&response, adapter.backend_kind());
                        if !modes.is_empty() {
                            state.known_modes = modes;
                        }
                    }
                })
                .await
        }
        let mut children = self
            .state
            .with(|state| state.native_owned_children.clone())
            .await;
        while let Some(child) = children.pop() {
            let roots = roots.to_vec();
            let nested = child
                .state
                .with(move |state| {
                    state.workspace_root = roots[0].clone();
                    state.workspace_roots = Some(roots);
                    state.native_owned_children.clone()
                })
                .await;
            children.extend(nested);
        }
        self.execute(SessionCommand::UpdateSettings {
            settings,
            persist: false,
        })
        .await
        .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
        self.bridge
            .sync_inbound()
            .await
            .map_err(crate::backend::WorkspaceRelocationError::OutcomeUnknown)?;
        drop(reload_guard);
        tracing::info!(roots = roots.len(), backend = ?self.adapter.backend_kind(), "ACP session reloaded in new workspace roots");
        Ok(())
    }

    async fn set_capacity_emitter(self: &Arc<Self>, emitter: Arc<dyn SubAgentEmitter>) {
        self.state
            .with({
                let emitter = Arc::clone(&emitter);
                move |state| state.capacity.emitter = Some(emitter)
            })
            .await;
        if self.capacity_probe.is_none()
            && self.adapter.account_capacity().is_none()
            && !matches!(
                self.adapter.backend_kind(),
                protocol::BackendKind::Grok | protocol::BackendKind::Antigravity
            )
        {
            emitter.on_backend_capacity(
                self.adapter.backend_kind(),
                BackendCapacityState::Unsupported {
                    reason: protocol::CapacityUnsupportedReason::ExternalProvider,
                },
            );
            return;
        }
        self.spawn_capacity_refresh(false).await;
    }

    async fn spawn_capacity_refresh(self: &Arc<Self>, force: bool) {
        let inner = Arc::clone(self);
        self.state
            .with(move |state| {
                let capacity = &mut state.capacity;
                if capacity.in_flight
                    || (!force
                        && capacity
                            .read_at
                            .is_some_and(|last| last.elapsed() < ACP_CAPACITY_REFRESH_INTERVAL))
                {
                    return;
                }
                let Some(emitter) = capacity.emitter.clone() else {
                    return;
                };
                capacity.in_flight = true;
                capacity.read_at = Some(std::time::Instant::now());
                crate::backend::subprocess::spawn(async move {
                    let capacity = inner.read_capacity().await;
                    inner.state.apply(|state| state.capacity.in_flight = false);
                    emitter.on_backend_capacity(inner.adapter.backend_kind(), capacity);
                });
            })
            .await;
    }

    async fn read_capacity(&self) -> BackendCapacityState {
        if let Some(read) = self.adapter.account_capacity() {
            return read.await;
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Grok {
            return self.read_grok_capacity().await;
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            return crate::backend::antigravity::read_capacity_out_of_band().await;
        }
        let Some(spec) = self.capacity_probe.as_ref() else {
            return BackendCapacityState::Unsupported {
                reason: protocol::CapacityUnsupportedReason::ExternalProvider,
            };
        };
        read_capacity_from_spec(spec).await
    }

    async fn read_grok_capacity(&self) -> BackendCapacityState {
        let response = match tokio::time::timeout(
            ACP_CAPACITY_TIMEOUT,
            self.bridge.request("_x.ai/billing", json!({})),
        )
        .await
        {
            Err(_) => {
                return BackendCapacityState::Unavailable {
                    reason: CapacityUnavailableReason::SourceTimedOut,
                };
            }
            Ok(Err(error)) => {
                if error.to_ascii_lowercase().contains("auth") {
                    return BackendCapacityState::AuthError {
                        detail: protocol::CapacityErrorDetail {
                            summary: "Grok login is required to read subscription usage".to_owned(),
                            code: protocol::CapacityErrorCode::NotAuthenticated,
                        },
                    };
                }
                return BackendCapacityState::Unavailable {
                    reason: CapacityUnavailableReason::SourceUnreachable,
                };
            }
            Ok(Ok(response)) => response,
        };
        match map_grok_capacity(&response) {
            Ok(report) => BackendCapacityState::Known { report },
            Err(reason) => BackendCapacityState::Unavailable { reason },
        }
    }

    /// Write a prompt to the agent and open it to steering in one transition.
    /// Returns `None` when a retry finds the turn cancelled.
    async fn submit_prompt(
        &self,
        params: Value,
        retry: bool,
    ) -> Option<(AcpSubmittedRequest, oneshot::Receiver<PendingSteer>)> {
        let permit = self.bridge.request_permit().await;
        self.state
            .with(move |state| {
                if retry && state.cancelled {
                    return None;
                }
                let request = permit.submit("session/prompt", params);
                state.prompt_steering.dispatched = true;
                Some((request, state.prompt_steering.open()))
            })
            .await
    }

    /// Run a turn's prompt, and every steer that joins it, to the result that
    /// ends the turn.
    ///
    /// A steer is a second `session/prompt`. The agent answers the prompt that
    /// was running as soon as it takes the steer in, and the steer's own
    /// response then stands for the turn. Whichever response arrives last
    /// decides it.
    async fn run_prompt(&self, params: Value) -> Result<Value, AcpRequestError> {
        enum First {
            Running(Result<Value, AcpRequestError>),
            Steer(Result<Value, AcpRequestError>),
        }

        let mut attempt = 0u64;
        let mut steered = false;
        let (mut running, mut steers) = self
            .submit_prompt(params.clone(), false)
            .await
            .expect("a first prompt is always submitted");
        loop {
            let (joined, finished) = tokio::select! {
                biased;
                Ok(steer) = &mut steers => (Some(steer), None),
                result = running.response() => {
                    let taken = self
                        .state
                        .with(|state| state.prompt_steering.close_unless_taken())
                        .await;
                    let joined = if taken { (&mut steers).await.ok() } else { None };
                    (joined, Some(result))
                }
            };
            let Some(mut steer) = joined else {
                match finished.expect("a prompt without a steer ends with its own result") {
                    Err(error)
                        if !steered
                            && attempt < KIRO_PROMPT_MAX_RETRIES
                            && kiro_prompt_error_is_retryable(&error.to_string()) =>
                    {
                        attempt += 1;
                        let Some(resubmitted) =
                            self.retry_prompt(params.clone(), attempt, &error).await
                        else {
                            return Err(error);
                        };
                        (running, steers) = resubmitted;
                        continue;
                    }
                    result => return result,
                }
            };
            let first = match finished {
                Some(result) => First::Running(result),
                None => tokio::select! {
                    biased;
                    result = steer.request.response() => First::Steer(result),
                    result = running.response() => First::Running(result),
                },
            };
            match first {
                First::Running(Err(error @ AcpRequestError::Transport(_)))
                | First::Steer(Err(error @ AcpRequestError::Transport(_))) => {
                    let _ = steer.outcome.send(SteerOutcome::Closed);
                    return Err(error);
                }
                First::Steer(Err(AcpRequestError::Rejected(error))) => {
                    tracing::info!(
                        backend = self.adapter.display_name(),
                        error,
                        "Agent refused a steer; its running turn is unaffected"
                    );
                    let _ = steer.outcome.send(SteerOutcome::Unsupported(steer.payload));
                }
                First::Running(answered) => {
                    running = steer.request;
                    steered = true;
                    self.join_steer(steer.payload, steer.outcome, answered)
                        .await;
                }
                // The agent took the two prompts in the other order.
                First::Steer(answered) => {
                    steered = true;
                    self.join_steer(steer.payload, steer.outcome, answered)
                        .await;
                }
            }
            steers = self.state.with(|state| state.prompt_steering.open()).await;
        }
    }

    /// Take a steer into the turn once the first of its two prompts has
    /// `answered`. The agent still holds the other, so the turn stays open for
    /// it, and a failure in the first is reported here or not at all.
    async fn join_steer(
        &self,
        payload: SendMessagePayload,
        outcome: oneshot::Sender<SteerOutcome>,
        answered: Result<Value, AcpRequestError>,
    ) {
        let images = crate::backend::protocol_images_to_attachments(payload.images);
        self.emit_user_message_added(&payload.message, images.as_deref(), payload.origin);
        let _ = outcome.send(SteerOutcome::Accepted);
        let failure = match answered {
            Ok(response) => prompt_failure(&response),
            Err(error) => Some(format!(
                "{} request failed: {error}",
                self.adapter.display_name()
            )),
        };
        if let Some(failure) = failure
            && !self.state.with(|state| state.cancelled).await
        {
            self.emitter.backend_error(&failure);
        }
    }

    async fn retry_prompt(
        &self,
        params: Value,
        attempt: u64,
        error: &AcpRequestError,
    ) -> Option<(AcpSubmittedRequest, oneshot::Receiver<PendingSteer>)> {
        let cancelled = self
            .state
            .with(|state| {
                // A steer sent before the retry waits for it.
                state.prompt_steering.dispatched = false;
                state.cancelled
            })
            .await;
        if cancelled {
            return None;
        }
        let backoff_ms = 250u64
            .saturating_mul(1u64 << attempt.saturating_sub(1))
            .min(2_000);
        eprintln!(
            "TYDE ACP PROMPT RETRY attempt={attempt} max_retries={KIRO_PROMPT_MAX_RETRIES} backoff_ms={backoff_ms} error={error}"
        );
        self.emitter.retry_attempt(RetryAttemptPayload {
            attempt,
            max_retries: KIRO_PROMPT_MAX_RETRIES,
            error: &error.to_string(),
            backoff_ms,
        });
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        self.submit_prompt(params, true).await
    }

    /// Offer a message to the running turn as a second `session/prompt`.
    async fn steer(&self, mut payload: SendMessagePayload) -> SteerOutcome {
        loop {
            if self.shutting_down.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire) {
                return SteerOutcome::Closed;
            }
            let context = self.state.with(|state| PromptContext::read(state)).await;
            let images = crate::backend::protocol_images_to_attachments(payload.images.clone());
            let params = match self.prompt_params(&context, &payload.message, images, false) {
                Ok(params) => params,
                Err(error) => {
                    tracing::warn!(error, "Cannot build a steer for the running turn");
                    return SteerOutcome::Unsupported(payload);
                }
            };
            let permit = self.bridge.request_permit().await;
            let emitter = Arc::clone(&self.emitter);
            let admission = self
                .state
                .with(move |state| state.admit_steer(permit, params, payload, &emitter))
                .await;
            match admission {
                SteerAdmission::Submitted(decided) => {
                    return decided.await.unwrap_or(SteerOutcome::Closed);
                }
                SteerAdmission::Wait(changed, returned) => {
                    payload = returned;
                    let _ = changed.await;
                }
                SteerAdmission::Refused(outcome) => return outcome,
            }
        }
    }

    fn prompt_params(
        &self,
        context: &PromptContext,
        message: &str,
        images: Option<Vec<ImageAttachment>>,
        invokes_command: bool,
    ) -> Result<Value, String> {
        let text = if invokes_command {
            message.to_owned()
        } else {
            let steered = match context.steering.as_deref() {
                Some(steering) if !self.adapter.delivers_system_prompt_natively() => {
                    self.adapter.steered_prompt(steering, message)
                }
                _ => message.to_owned(),
            };
            crate::backend::workspace_prompt(&steered, context.workspace_roots.as_deref())?
        };
        let mut prompt_blocks = vec![json!({"type": "text", "text": text})];
        for image in images.into_iter().flatten() {
            prompt_blocks.push(json!({
                "type": "image",
                "mimeType": image.media_type,
                "data": image.data,
            }));
        }
        let mut params = json!({
            "sessionId": context.session_id,
            "prompt": prompt_blocks,
        });
        self.adapter.decorate_prompt(
            &mut params,
            &AcpRequestCtx {
                session_id: &context.session_id,
                model: context.model.as_deref(),
                mode: context.mode.as_deref(),
                system_prompt: context.steering.as_deref(),
                workspace_roots: context.workspace_roots.as_deref().unwrap_or(&[]),
                capabilities: &self.capabilities,
            },
        );
        Ok(params)
    }

    async fn execute(self: &Arc<Self>, command: SessionCommand) -> Result<(), String> {
        match command {
            SessionCommand::CancelBackgroundTask { tool_call_id } => Err(format!(
                "this backend cannot cancel background command {tool_call_id}"
            )),
            SessionCommand::SendMessage {
                message,
                images,
                origin,
            } => {
                let echo_user = origin != Some(protocol::MessageOrigin::HostRestart);
                if matches!(origin, None | Some(protocol::MessageOrigin::User)) {
                    let (superseded, forms) = self
                        .state
                        .with(|state| {
                            let mut ids = std::mem::take(&mut state.pending_questions);
                            let forms = std::mem::take(&mut state.pending_antigravity_questions);
                            ids.extend(forms.keys().cloned());
                            for id in &ids {
                                state.active_tool_contexts.remove(id);
                                state.completed_tool_call_ids.insert(id.clone());
                            }
                            (ids, forms)
                        })
                        .await;
                    for tool_call_id in superseded {
                        self.emitter.cancel_pending_tool(
                            &tool_call_id,
                            "Question superseded by a new user message",
                        );
                    }
                    for (_, form) in forms {
                        form.origin
                            .respond(form.rpc_id, json!({"action": "cancel"}))
                            .await?;
                    }
                }
                self.send_prompt(origin, message, images, echo_user).await
            }
            SessionCommand::CancelConversation => {
                let (session_id, pending_questions, forms, turn_active) = self
                    .state
                    .with(|state| {
                        state.cancelled = true;
                        let mut questions = std::mem::take(&mut state.pending_questions);
                        let forms = std::mem::take(&mut state.pending_antigravity_questions);
                        questions.extend(forms.keys().cloned());
                        for id in &questions {
                            state.active_tool_contexts.remove(id);
                            state.completed_tool_call_ids.insert(id.clone());
                        }
                        let active = state.prompt_admission.active.is_some()
                            || state.active_response.is_some()
                            || !state.active_tool_contexts.is_empty();
                        (state.session_id.clone(), questions, forms, active)
                    })
                    .await;
                for tool_call_id in &pending_questions {
                    self.emitter.tool_completed(
                        tool_call_id,
                        ToolExecutionOutcome::Cancelled {
                            message: "Question cancelled".to_owned(),
                        },
                    );
                }
                if !turn_active && forms.is_empty() && !pending_questions.is_empty() {
                    self.state.with(|state| state.cancelled = false).await;
                    self.emitter.operation_cancelled("Operation cancelled");
                    return Ok(());
                }
                self.bridge
                    .trace_terminal_state("cancelling ACP conversation")
                    .await;
                let result = self
                    .bridge
                    .notify("session/cancel", json!({ "sessionId": session_id }))
                    .await;
                let mut form_result = Ok(());
                for (_, form) in forms {
                    form_result = form_result.and(
                        form.origin
                            .respond(form.rpc_id, json!({"action": "cancel"}))
                            .await,
                    );
                }
                let terminal_result = if self.adapter.backend_kind() == protocol::BackendKind::Grok
                {
                    self.bridge.kill_active_terminals().await
                } else {
                    Ok(())
                };
                self.abort_active_turn("Operation cancelled").await;
                self.antigravity_continuation_wake.notify_waiters();
                result.and(form_result).and(terminal_result)
            }
            SessionCommand::GetSettings => {
                self.state
                    .with({
                        let emitter = Arc::clone(&self.emitter);
                        let kind = self.adapter.backend_kind();
                        move |state| {
                            emitter.settings(acp_settings_json(state, kind));
                            Ok(())
                        }
                    })
                    .await
            }
            SessionCommand::ListSessions => self.list_sessions().await,
            SessionCommand::ResumeSession { session_id } => self.resume_session(session_id).await,
            SessionCommand::DeleteSession { session_id } => self.delete_session(session_id).await,
            SessionCommand::ListProfiles => {
                self.emitter.profiles_list(Vec::new());
                Ok(())
            }
            SessionCommand::SwitchProfile { profile_name: _ } => Ok(()),
            SessionCommand::GetModuleSchemas => {
                self.emitter.module_schemas(Vec::new());
                Ok(())
            }
            SessionCommand::ListModels => {
                let models = self.state.with(|state| state.known_models.clone()).await;
                self.emitter.models_list(models);
                Ok(())
            }
            SessionCommand::UpdateSettings {
                settings,
                persist: _,
            } => {
                if let Some(obj) = settings.as_object() {
                    if let Some(model_value) = obj.get("model") {
                        let next_model = normalize_optional_string(model_value);
                        let session_id = self.state.with(|state| state.session_id.clone()).await;
                        match next_model.clone() {
                            Some(model_id) => {
                                let config_id =
                                    self.state.with(|state| state.model_config_id.clone()).await;
                                let (method, params) = match config_id {
                                    Some(config_id) => (
                                        "session/set_config_option",
                                        json!({
                                            "sessionId": session_id, "configId": config_id, "value": model_id,
                                        }),
                                    ),
                                    None => (
                                        "session/set_model",
                                        json!({
                                            "sessionId": session_id, "modelId": model_id, "model": model_id,
                                        }),
                                    ),
                                };
                                let response = self.bridge.request(method, params).await?;
                                self.bridge.sync_inbound().await?;
                                self.state
                                    .with({
                                        let response = response.clone();
                                        let kind = self.adapter.backend_kind();
                                        move |state| {
                                            apply_acp_config_options(state, &response, kind)
                                        }
                                    })
                                    .await;
                            }
                            None => {
                                // Let backend fallback to default model.
                            }
                        }
                        self.state
                            .with({
                                let next_model = next_model.clone();
                                move |state| {
                                    state.model = next_model;
                                }
                            })
                            .await
                    }

                    if let Some(mode_value) = obj.get("mode").or_else(|| obj.get("modeId")) {
                        let next_mode = normalize_optional_string(mode_value);
                        let session_id = self.state.with(|state| state.session_id.clone()).await;
                        if let Some(mode_id) = next_mode.clone() {
                            let config_id =
                                self.state.with(|state| state.mode_config_id.clone()).await;
                            let (method, params) = match config_id {
                                Some(config_id) => (
                                    "session/set_config_option",
                                    json!({
                                        "sessionId": session_id, "configId": config_id, "value": mode_id,
                                    }),
                                ),
                                None => (
                                    "session/set_mode",
                                    json!({
                                        "sessionId": session_id, "modeId": mode_id, "mode": mode_id,
                                    }),
                                ),
                            };
                            let response = self.bridge.request(method, params).await?;
                            self.bridge.sync_inbound().await?;
                            self.state
                                .with({
                                    let response = response.clone();
                                    let kind = self.adapter.backend_kind();
                                    move |state| apply_acp_config_options(state, &response, kind)
                                })
                                .await;
                        }
                        self.state
                            .with({
                                let next_mode = next_mode.clone();
                                move |state| {
                                    state.mode = next_mode;
                                }
                            })
                            .await
                    }
                    if let Some(effort_value) = obj.get("reasoning_effort") {
                        let next_effort = normalize_optional_string(effort_value);
                        let (session_id, config_id, allowed_efforts) = self
                            .state
                            .with(|state| {
                                let allowed: Vec<String> = state
                                    .model
                                    .as_deref()
                                    .and_then(|model| state.thought_levels_by_model.get(model))
                                    .map(|options| {
                                        options.iter().map(|option| option.value.clone()).collect()
                                    })
                                    .unwrap_or_else(|| {
                                        state
                                            .known_thought_levels
                                            .iter()
                                            .filter_map(|entry| {
                                                entry
                                                    .get("id")
                                                    .and_then(Value::as_str)
                                                    .map(str::to_owned)
                                            })
                                            .collect()
                                    });
                                (
                                    state.session_id.clone(),
                                    state.thought_level_config_id.clone(),
                                    allowed,
                                )
                            })
                            .await;
                        if let Some(effort_id) = next_effort.clone() {
                            let Some(config_id) = config_id else {
                                return Err(
                                    "Current model does not support configurable thinking level"
                                        .to_owned(),
                                );
                            };
                            if !allowed_efforts.is_empty()
                                && !allowed_efforts.iter().any(|allowed| allowed == &effort_id)
                            {
                                return Err(format!(
                                    "Thinking level '{effort_id}' is not supported by the current model"
                                ));
                            }
                            let response = self
                                .bridge
                                .request(
                                    "session/set_config_option",
                                    json!({
                                        "sessionId": session_id,
                                        "configId": config_id,
                                        "value": effort_id,
                                    }),
                                )
                                .await?;
                            self.bridge.sync_inbound().await?;
                            self.state
                                .with({
                                    let response = response.clone();
                                    let kind = self.adapter.backend_kind();
                                    move |state| apply_acp_config_options(state, &response, kind)
                                })
                                .await;
                        }
                        self.state
                            .with({
                                let next_effort = next_effort.clone();
                                move |state| {
                                    if next_effort.is_none()
                                        || state.thought_level_config_id.is_some()
                                    {
                                        state.thought_level = next_effort;
                                    }
                                }
                            })
                            .await;
                    }
                }

                self.state
                    .with({
                        let emitter = Arc::clone(&self.emitter);
                        let kind = self.adapter.backend_kind();
                        move |state| {
                            emitter.settings(acp_settings_json(state, kind));
                            Ok(())
                        }
                    })
                    .await
            }
        }
    }

    async fn send_prompt(
        self: &Arc<Self>,
        origin: Option<protocol::MessageOrigin>,
        message: String,
        images: Option<Vec<crate::backend::subprocess::ImageAttachment>>,
        echo_user_message: bool,
    ) -> Result<(), String> {
        let prompt_guard = self.state.admit(KiroAdmissionPhase::Prompt).await;
        eprintln!(
            "TYDE ACP PROMPT ADMITTED cancelled={}",
            self.state.with(|state| state.cancelled).await
        );
        {
            self.state
                .with({
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        state.provider_turn_quarantined = false;
                        if adapter.backend_kind() == protocol::BackendKind::Grok {
                            state.grok_turn_sequence = state.grok_turn_sequence.saturating_add(1);
                            state.grok_request_usages.clear();
                            state.grok_last_message_id = None;
                            state.grok_pending_response_end = None;
                        }
                        if adapter.backend_kind() == protocol::BackendKind::Opencode {
                            state.opencode_turn_sequence =
                                state.opencode_turn_sequence.saturating_add(1);
                            state.opencode_request_usages.clear();
                            state.opencode_provider_request_ids.clear();
                            state.opencode_active_provider_message_id = None;
                            state.opencode_pending_response_usage = None;
                        }
                        if adapter.backend_kind() == protocol::BackendKind::Antigravity {
                            state.antigravity_turn_sequence =
                                state.antigravity_turn_sequence.saturating_add(1);
                            state.antigravity_turn_requests.clear();
                            state.antigravity_attached_request_ids.clear();
                            state.antigravity_active_provider_message_id = None;
                            state.antigravity_turn_spawned_children = 0;
                            state.antigravity_turn_received_text_non_ws = 0;
                        }
                    }
                })
                .await
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            let sid = self.state.with(|state| state.session_id.clone()).await;
            let baseline = crate::backend::antigravity::antigravity_turn_baseline(
                self.adapter.storage_root(),
                &sid,
            )
            .await?;
            self.state
                .with(move |state| {
                    state.antigravity_turn_baseline_system_messages = baseline.system_messages;
                    state.antigravity_turn_baseline_planner_responses = baseline.planner_responses;
                    state.antigravity_seen_terminal_responses = baseline.terminal_responses;
                })
                .await;
        }
        if echo_user_message {
            self.emit_user_message_added(&message, images.as_deref(), origin);
        }
        self.emitter.typing_status_changed(true);

        let (context, command_plan) = {
            self.state
                .with({
                    let message = message.clone();
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        let is_antigravity =
                            adapter.backend_kind() == protocol::BackendKind::Antigravity;
                        let plan = state
                            .slash_commands
                            .as_ref()
                            .and_then(|catalog| catalog.invoked_by(&message))
                            .map(|command| {
                                adapter.plan_slash_command(
                                    command,
                                    &message,
                                    &AcpSlashCommandCtx {
                                        session_id: &state.session_id,
                                        workspace_root: &state.workspace_root,
                                        model: state.model.as_deref(),
                                        mode: state.mode.as_deref(),
                                        known_models: &state.known_models,
                                        usage: if is_antigravity {
                                            &state.antigravity_cumulative_usage
                                        } else {
                                            &state.opencode_cumulative_usage
                                        },
                                        context_usage: if is_antigravity {
                                            state.antigravity_current_context_usage.as_ref()
                                        } else {
                                            state.opencode_current_context_usage.as_ref()
                                        },
                                    },
                                )
                            });
                        (PromptContext::read(state), plan)
                    }
                })
                .await
        };

        let invokes_command = match command_plan {
            None => false,
            Some(AcpSlashCommandPlan::Prompt) => true,
            Some(AcpSlashCommandPlan::Request {
                method,
                params,
                render,
            }) => {
                let reply = match self.bridge.request(method, params).await {
                    Ok(result) => render(&result),
                    Err(err) => {
                        self.abort_active_turn(&format!(
                            "{} request failed: {err}",
                            self.adapter.display_name()
                        ))
                        .await;
                        drop(prompt_guard);
                        return Ok(());
                    }
                };
                self.reply_to_slash_command(reply, context.model.as_deref());
                drop(prompt_guard);
                return Ok(());
            }
            Some(AcpSlashCommandPlan::Reply(reply)) => {
                self.reply_to_slash_command(reply, context.model.as_deref());
                drop(prompt_guard);
                return Ok(());
            }
        };

        let params = self.prompt_params(&context, &message, images, invokes_command)?;

        self.state.with(|state| state.cancelled = false).await;

        let response = match self.run_prompt(params).await {
            Ok(value) => value,
            Err(err) => {
                if self.state.with(|state| state.cancelled).await {
                    self.bridge.sync_inbound().await?;
                    return Ok(());
                }
                let rejected = matches!(err, AcpRequestError::Rejected(_));
                tracing::warn!(
                    backend = self.adapter.display_name(),
                    rejected,
                    error = %err,
                    "ACP prompt failed"
                );
                if rejected {
                    self.bridge.sync_inbound().await?;
                }
                if !self.shutting_down.load(Ordering::Acquire) {
                    self.abort_active_turn(&format!(
                        "{} request failed: {err}",
                        self.adapter.display_name()
                    ))
                    .await;
                }
                return if rejected {
                    Ok(())
                } else {
                    Err(err.to_string())
                };
            }
        };

        if let Err(err) = self.bridge.sync_inbound().await {
            if !self.shutting_down.load(Ordering::Acquire) {
                self.abort_active_turn(&format!(
                    "{} response stream failed: {err}",
                    self.adapter.display_name()
                ))
                .await;
            }
            return Err(err);
        }

        if self
            .state
            .with(|state| state.provider_turn_quarantined)
            .await
        {
            return Ok(());
        }

        if let Some(model) = extract_current_model(&response) {
            self.state
                .with({
                    let model = model.clone();
                    move |state| {
                        state.model = Some(model);
                    }
                })
                .await
        }
        if let Some(mode) = extract_current_mode(&response, self.adapter.backend_kind()) {
            self.state
                .with({
                    let mode = mode.clone();
                    move |state| {
                        state.mode = Some(mode);
                    }
                })
                .await
        }
        let known_models = extract_known_models(&response);
        if !known_models.is_empty() {
            self.state
                .with({
                    let known_models = known_models.clone();
                    move |state| {
                        state.known_models = known_models;
                    }
                })
                .await
        }
        let known_modes = extract_known_modes(&response, self.adapter.backend_kind());
        if !known_modes.is_empty() {
            self.state
                .with({
                    let known_modes = known_modes.clone();
                    move |state| {
                        state.known_modes = known_modes;
                    }
                })
                .await
        }

        let stop_reason = response
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();

        if stop_reason == "cancelled" {
            let user_initiated = { self.state.with(|state| state.cancelled).await };
            if !user_initiated {
                self.abort_active_turn("Operation cancelled").await;
            }
            return Ok(());
        }

        if let Some(message) = prompt_failure(&response) {
            self.abort_active_turn(&message).await;
            self.emitter.backend_error(&message);
            return Ok(());
        }

        if self.adapter.backend_kind() == protocol::BackendKind::Opencode {
            let message_id = self
                .finalize_active_stream_if_any(Some(response.clone()), false)
                .await;
            self.record_opencode_request(Some(&response), message_id)
                .await;
            self.finalize_opencode_turn().await;
        } else if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            let (target_provider_id, had_tool_calls) = self
                .state
                .with(|state| {
                    (
                        state.antigravity_active_provider_message_id.take(),
                        !state.active_stream_tool_calls.is_empty(),
                    )
                })
                .await;
            let message_id = self.finalize_active_stream_if_any(None, false).await;
            self.sync_antigravity_requests(message_id, target_provider_id, had_tool_calls, true)
                .await;
            let open_tools = self.emitter.open_foreground_tool_ids();
            let (sid, spawned_children, baseline_system_messages) = self
                .state
                .with(|state| {
                    (
                        state.session_id.clone(),
                        state.antigravity_turn_spawned_children,
                        state.antigravity_turn_baseline_system_messages,
                    )
                })
                .await;
            let storage_root = self.adapter.storage_root();
            let required_system_messages: Result<Option<usize>, String> = if !open_tools.is_empty()
            {
                crate::backend::antigravity::antigravity_turn_baseline(storage_root, &sid)
                    .await
                    .map(|current| {
                        Some(
                            current
                                .system_messages
                                .saturating_add(1)
                                .max(baseline_system_messages.saturating_add(spawned_children)),
                        )
                    })
            } else if spawned_children > 0 {
                Ok(Some(
                    baseline_system_messages.saturating_add(spawned_children),
                ))
            } else {
                Ok(None)
            };
            match required_system_messages {
                Ok(Some(required)) => {
                    if let Err(error) = self.wait_for_antigravity_continuation(required).await {
                        drop(prompt_guard);
                        return Err(error);
                    }
                }
                Ok(None) => self.emitter.typing_status_changed(false),
                Err(error) => {
                    self.abort_active_turn(&error).await;
                    self.emitter.backend_error(&error);
                }
            }
        } else {
            self.finalize_active_stream_if_any(Some(response), true)
                .await;
        }
        self.spawn_capacity_refresh(false).await;
        drop(prompt_guard);
        Ok(())
    }

    /// Enumerates sessions with the spec's `session/list`, following
    /// `nextCursor` until the agent stops paginating.
    ///
    /// The page count is bounded: a buggy agent that always echoes a cursor
    /// would otherwise spin here forever holding the session list open. Hitting
    /// the bound returns what was collected rather than failing, because a
    /// truncated list is more useful than none.
    async fn list_sessions_via_acp(&self) -> Result<Vec<BackendSession>, String> {
        let root = self.state.with(|state| state.workspace_root.clone()).await;
        list_acp_pages(&self.bridge, &root, self.adapter.backend_kind()).await
    }

    async fn list_sessions(&self) -> Result<(), String> {
        let excluded_session_id = {
            self.state
                .with({
                    move |state| {
                        if state.admin_session {
                            Some(state.session_id.clone())
                        } else {
                            None
                        }
                    }
                })
                .await
        };

        // `session/list` is the spec's own way to enumerate sessions, so an
        // agent that advertises it needs no adapter support at all. Adapters
        // only cover agents that list out of band: Kiro reads its own JSON
        // files and advertises nothing.
        let listed = if self.capabilities.session_list {
            self.list_sessions_via_acp().await?
        } else {
            self.adapter.list_sessions().await?
        };

        let mut sessions = listed
            .into_iter()
            .filter(|session| excluded_session_id.as_deref() != Some(session.id.0.as_str()))
            .map(|session| {
                let last_modified = session.updated_at_ms.or(session.created_at_ms).unwrap_or(0);
                json!({
                    "id": session.id.0,
                    "session_id": session.id.0,
                    "title": session.title.unwrap_or_default(),
                    "created_at": session.created_at_ms.unwrap_or(last_modified),
                    "last_modified": last_modified,
                    "last_message_preview": "",
                    "workspace_root": session
                        .workspace_roots
                        .first()
                        .cloned()
                        .unwrap_or_default(),
                    "message_count": Value::Null,
                    "backend_kind": protocol::KIRO_BACKEND,
                })
            })
            .collect::<Vec<_>>();

        sessions.sort_by(|a, b| {
            let a_ts = a.get("last_modified").and_then(Value::as_u64).unwrap_or(0);
            let b_ts = b.get("last_modified").and_then(Value::as_u64).unwrap_or(0);
            b_ts.cmp(&a_ts)
        });

        self.emitter.sessions_list(sessions);
        Ok(())
    }

    async fn delete_session(&self, session_id: String) -> Result<(), String> {
        let normalized = normalize_optional_string(&Value::String(session_id))
            .ok_or("Invalid session id".to_string())?;

        self.adapter.delete_session(&normalized).await
    }

    async fn resume_session(&self, session_id: String) -> Result<(), String> {
        self.adapter.before_session_load(&session_id).await?;

        let (cwd, workspace_roots, steering, startup_mcp_servers) = {
            self.state
                .with({
                    let session_id = session_id.clone();
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        state.replaying_history = true;
                        state.provider_turn_quarantined = false;
                        state.replay_session_id = Some(session_id.clone());
                        state.replay_assistant_identity = None;
                        state.replay_assistant_text.clear();
                        state.replay_assistant_reasoning.clear();
                        state.replay_assistant_message_emitted_since_user = false;
                        state.replay_user_message_index = 0;
                        state.replay_error = None;
                        tracing::info!(
                            target: "tyde_acp_resume",
                            phase = "load",
                            backend = ?adapter.backend_kind(),
                            requested_identity_present = !session_id.is_empty(),
                            requested_matches_current = session_id == state.session_id,
                            "ACP resume recorded requested identity; current identity unchanged"
                        );
                        (
                            state.workspace_root.clone(),
                            state.workspace_roots.clone(),
                            state.steering_content.clone(),
                            state.startup_mcp_servers.clone(),
                        )
                    }
                })
                .await
        };

        self.clear_active_stream(None).await;
        self.emitter.conversation_cleared();
        self.emitter.typing_status_changed(false);

        let mut load_params = json!({
            "sessionId": session_id,
            "cwd": tyde_process_env::launch::WorkspacePath::host(&cwd)?.execution_string()?,
            "mcpServers": acp_mcp_servers_json(self.adapter.acp_mcp_servers(&startup_mcp_servers)),
        });
        self.adapter.decorate_session_load(
            &mut load_params,
            &AcpRequestCtx {
                session_id: &session_id,
                model: None,
                mode: None,
                system_prompt: steering.as_deref(),
                workspace_roots: workspace_roots.as_deref().unwrap_or(&[]),
                capabilities: &self.capabilities,
            },
        )?;
        let super::adapter::LoadedSession {
            mut response,
            updates,
            metadata,
        } = match self.adapter.load_session(&self.bridge, load_params).await {
            Ok(response) => response,
            Err(err) => {
                self.state
                    .with({
                        let emitter = Arc::clone(&self.emitter);
                        move |state| {
                            state.replaying_history = false;
                            state.replay_session_id = None;
                            state.replay_assistant_identity = None;
                            state.replay_assistant_text.clear();
                            state.replay_assistant_reasoning.clear();
                            state.replay_assistant_message_emitted_since_user = false;
                            state.replay_error = None;
                            emitter.typing_status_changed(false);
                        }
                    })
                    .await;
                return Err(err);
            }
        };

        tracing::info!(
            target: "tyde_acp_resume",
            phase = "load",
            "ACP session/load response received; awaiting inbound replay barrier"
        );
        if let Err(err) = self.bridge.sync_inbound().await {
            self.state
                .with({
                    let emitter = Arc::clone(&self.emitter);
                    move |state| {
                        state.replaying_history = false;
                        state.replay_session_id = None;
                        state.replay_assistant_identity = None;
                        state.replay_assistant_text.clear();
                        state.replay_assistant_reasoning.clear();
                        state.replay_assistant_message_emitted_since_user = false;
                        state.replay_user_message_index = 0;
                        state.replay_error = None;
                        emitter.typing_status_changed(false);
                    }
                })
                .await;
            return Err(format!("Failed to finish ACP session replay: {err}"));
        }

        self.adapter.normalize_session_settings(&mut response);
        for update in updates {
            self.dispatch_session_update(update.session_update, &update.params)
                .await;
        }

        // Acquire only after the inbound barrier has been handled. Holding this
        // through the flush and marker keeps inbound chunks on one side of the
        // replay/live transition, including handlers that await a state transition.
        let inbound_admission = self.state.admit(KiroAdmissionPhase::Inbound).await;

        {
            match self.state.with({
                let session_id = session_id.clone();
                let response = response.clone();
                let adapter = Arc::clone(&self.adapter);
                let emitter = Arc::clone(&self.emitter);
                move |state| {

{
            if let Some(error) = state.replay_error.take() {
                tracing::info!(
                    target: "tyde_acp_resume",
                    phase = "replay",
                    decision = "fail_resume",
                    "ACP replay barrier reached with retained rejection"
                );
                state.replaying_history = false;
                state.replay_session_id = None;
                state.replay_assistant_identity = None;
                state.replay_assistant_text.clear();
                state.replay_assistant_reasoning.clear();
                state.replay_assistant_message_emitted_since_user = false;
                emitter.typing_status_changed(false);
                return std::ops::ControlFlow::Break(Err(error));
            }
            // session/load has finished replay, not started a live turn. A killed
            // provider can leave historical requests without terminal results.
            // Retire those cards without inventing successful tool outcomes.
            let unresolved = state
                .active_tool_contexts
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            if !unresolved.is_empty() {
                tracing::warn!(
                    target: "tyde_acp_resume",
                    unresolved_tools = unresolved.len(),
                    "retiring historical tools without results at the replay boundary"
                );
            }
            for tool_call_id in unresolved {
                state.completed_tool_call_ids.insert(tool_call_id.clone());
                emitter.tool_completed(
                    &tool_call_id,
                    ToolExecutionOutcome::Cancelled {
                        message: "No terminal result was reported in this session history. Inspect side effects before repeating this operation.".to_owned(),
                    },
                );
            }
            state.active_tool_contexts.clear();
            state.tool_call_aliases.clear();
            state.session_id = session_id;
            apply_acp_config_options(state, &response, adapter.backend_kind());
            if let Some(model) = extract_current_model(&response) {
                state.model = Some(model);
            }
            if let Some(mode) = extract_current_mode(&response, adapter.backend_kind()) {
                state.mode = Some(mode);
            }
            let known_models = extract_known_models(&response);
            if !known_models.is_empty() {
                state.known_models = known_models;
            }
            let known_modes = extract_known_modes(&response, adapter.backend_kind());
            if !known_modes.is_empty() {
                state.known_modes = known_modes;
            }
            // Emit SessionStarted so forward_events sets backend_session_id on resume
            emitter.session_started(&state.session_id);

std::ops::ControlFlow::Continue(())
}
                }
            }).await {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        }

        self.flush_replay_assistant_message().await;
        if let Some(metadata) = metadata {
            self.emitter.message_metadata_updated(metadata);
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            let prior = self
                .adapter
                .request_usages_for_session(&session_id, &cwd, None)
                .await?;
            self.state
                .with(move |state| {
                    state.antigravity_emitted_request_ids.clear();
                    state.antigravity_attached_request_ids.clear();
                    state.antigravity_cumulative_usage = TokenUsage::default();
                    state.antigravity_seen_terminal_responses = prior.terminal_responses;
                    for record in prior.records {
                        if state
                            .antigravity_emitted_request_ids
                            .insert(record.provider_message_id)
                        {
                            add_token_usage(&mut state.antigravity_cumulative_usage, &record.usage);
                        }
                    }
                })
                .await;
        }
        {
            self.state.with({
                let emitter = Arc::clone(&self.emitter);
                move |state| {

            state.replay_session_id = None;
        emitter.typing_status_changed(false);
        emitter.resume_replay_complete();
        state.replaying_history = false;
            tracing::info!("ACP replay flushed and boundary emitted before releasing inbound handling");

                }
            }).await
        }
        drop(inbound_admission);
        Ok(())
    }

    fn compaction_capability(&self) -> crate::backend::BackendCompactionCapability {
        if self.adapter.backend_kind() == protocol::BackendKind::Grok {
            crate::backend::BackendCompactionCapability::native(
                crate::backend::BackendCompactionMechanism::InterceptedTextCommand,
                None,
                crate::backend::BackendCompactionCapabilityEvidence::AdapterContract,
            )
        } else {
            crate::backend::BackendCompactionCapability::context_unavailable(
                crate::backend::BackendCompactionUnavailableReason::AdapterHasNoManualTransport,
            )
        }
    }

    async fn begin_compaction(
        self: &Arc<Self>,
        request: crate::backend::BackendCompactionRequest,
    ) -> crate::backend::BackendCompactionStart {
        use crate::backend::{
            BackendCompactionDeferredReason, BackendCompactionNotDispatchedReason,
            BackendCompactionStart, BackendCompactionUnavailableReason,
        };

        if self.adapter.backend_kind() != protocol::BackendKind::Grok {
            return BackendCompactionStart::NotDispatched {
                reason: BackendCompactionNotDispatchedReason::NativeUnavailable(
                    BackendCompactionUnavailableReason::AdapterHasNoManualTransport,
                ),
            };
        }
        let prompt_guard = self.state.admission(KiroAdmissionPhase::Compaction);
        let admission_id = prompt_guard.id;
        let inner = Arc::clone(self);
        let authoritative = request.transcript_authoritative;
        let admitted = self
            .state
            .with_after_relocation(move |state| {
                if inner.shutting_down.load(Ordering::Acquire) {
                    return Err(BackendCompactionStart::NotDispatched {
                        reason: BackendCompactionNotDispatchedReason::BackendClosed,
                    });
                }
                if inner.in_flight_prompts.load(Ordering::SeqCst) > 0 {
                    return Err(BackendCompactionStart::Deferred {
                        reason: BackendCompactionDeferredReason::ActiveTurn,
                    });
                }
                if !authoritative {
                    return Err(BackendCompactionStart::NotDispatched {
                        reason: BackendCompactionNotDispatchedReason::NativeUnavailable(
                            BackendCompactionUnavailableReason::TranscriptNotAuthoritative,
                        ),
                    });
                }
                if state.pending_compaction.is_some() {
                    return Err(BackendCompactionStart::Deferred {
                        reason: BackendCompactionDeferredReason::AnotherCompactionActive,
                    });
                }
                if state.replaying_history {
                    return Err(BackendCompactionStart::Deferred {
                        reason: BackendCompactionDeferredReason::SessionInitializing,
                    });
                }
                if !state
                    .prompt_admission
                    .try_admit(admission_id, KiroAdmissionPhase::Compaction)
                {
                    return Err(BackendCompactionStart::Deferred {
                        reason: BackendCompactionDeferredReason::ActiveTurn,
                    });
                }
                state.pending_compaction = Some(PendingGrokCompaction {
                    tokens_before: None,
                    tokens_after: None,
                    failed_message: None,
                });
                Ok(())
            })
            .await;
        if let Err(outcome) = admitted {
            return outcome;
        }
        let (terminal_tx, terminal_rx) = oneshot::channel();
        let inner = Arc::clone(self);
        let operation_id = request.operation_id.clone();
        crate::backend::subprocess::spawn(async move {
            inner.run_grok_compact(request, terminal_tx).await;
            prompt_guard.finish().await;
        });
        crate::backend::BackendCompactionStart::Accepted(
            crate::backend::BackendAcceptedCompaction {
                operation_id,
                terminal: terminal_rx,
            },
        )
    }

    async fn run_grok_compact(
        self: Arc<Self>,
        request: crate::backend::BackendCompactionRequest,
        terminal_tx: oneshot::Sender<crate::backend::BackendCompactionResult>,
    ) {
        use crate::backend::{
            BackendCompactionDispatchState, BackendCompactionEvent, BackendCompactionFailure,
            BackendCompactionFailureKind, BackendCompactionMutationState,
            BackendCompactionObservationSource, BackendCompactionProgress, BackendCompactionResult,
            BackendCompactionSuccess, BackendCompactionTerminalEvidence,
            BackendCompactionUserFocus, BackendCompactionUserFocusProvenance,
            BackendObservedCompaction, PostCompactionTokenCount,
        };
        use protocol::{CompactionMethod, CompactionMetrics, CompactionStage, CompactionTrigger};

        self.emitter
            .compaction_event(&BackendCompactionEvent::Progress(
                BackendCompactionProgress {
                    operation_id: request.operation_id.clone(),
                    stage: CompactionStage::Dispatching,
                    elapsed_ms: None,
                },
            ));

        let focus = request
            .focus
            .as_deref()
            .map(str::trim)
            .filter(|focus| !focus.is_empty())
            .map(|focus| focus.split_whitespace().collect::<Vec<_>>().join(" "));
        let started_at = Instant::now();
        let outcome = tokio::time::timeout(
            GROK_COMPACTION_TIMEOUT,
            self.dispatch_grok_compact(focus.as_deref()),
        )
        .await;
        let elapsed_ms = started_at.elapsed().as_millis() as u64;

        self.emitter
            .compaction_event(&BackendCompactionEvent::Progress(
                BackendCompactionProgress {
                    operation_id: request.operation_id.clone(),
                    stage: CompactionStage::Finalizing,
                    elapsed_ms: Some(elapsed_ms),
                },
            ));

        let pending = self
            .state
            .with(|state| state.pending_compaction.take())
            .await;
        let session_id =
            protocol::SessionId(self.state.with(|state| state.session_id.clone()).await);
        let (tokens_before, tokens_after, failed_message) = match pending {
            Some(pending) => (
                pending.tokens_before,
                pending.tokens_after,
                pending.failed_message,
            ),
            None => (None, None, None),
        };
        let metrics = CompactionMetrics {
            before_tokens: tokens_before,
            after_tokens: tokens_after,
            duration_ms: Some(elapsed_ms),
            ..CompactionMetrics::default()
        };

        let timed_out = outcome.is_err();
        let (used_rpc, dispatch_error) = match outcome {
            Ok(Ok(used_rpc)) => (used_rpc, None),
            Ok(Err(error)) => (false, Some(error)),
            Err(_) => (
                false,
                Some("Timed out waiting for Grok compaction to finish".to_owned()),
            ),
        };
        let provider_failed = failed_message.clone();
        let error = dispatch_error.or(provider_failed);
        let completed = error.is_none();
        let result = BackendCompactionResult {
            operation_id: request.operation_id.clone(),
            dispatch: BackendCompactionDispatchState::Accepted,
            mutation: if completed {
                BackendCompactionMutationState::Completed
            } else {
                BackendCompactionMutationState::MayHaveMutated
            },
            outcome: if completed {
                Ok(BackendCompactionSuccess {
                    mechanism: if used_rpc {
                        CompactionMethod::NativeRpc
                    } else {
                        CompactionMethod::NativeTextCommand
                    },
                })
            } else {
                Err(BackendCompactionFailure {
                    kind: if timed_out {
                        BackendCompactionFailureKind::TimedOut
                    } else {
                        BackendCompactionFailureKind::ProviderFailed
                    },
                    message: error.clone().unwrap_or_else(|| {
                        "Grok compaction failed without a provider message".to_owned()
                    }),
                })
            },
            provider_session_id: Some(session_id.clone()),
            metrics: metrics.clone(),
            post_context_tokens: tokens_after
                .map(PostCompactionTokenCount::Trusted)
                .unwrap_or(PostCompactionTokenCount::Unknown),
            evidence: BackendCompactionTerminalEvidence::Grok {
                session_id: session_id.0.clone(),
                operation_id: request.operation_id.clone(),
                used_rpc,
            },
        };
        if completed {
            self.emitter
                .compaction_event(&BackendCompactionEvent::Observed(Box::new(
                    BackendObservedCompaction {
                        observation_id: crate::backend::compaction::stable_observation_id(
                            "grok",
                            &session_id.0,
                            &request.operation_id.0,
                        ),
                        trigger: CompactionTrigger::BackendObservedManual,
                        method: if used_rpc {
                            CompactionMethod::NativeRpc
                        } else {
                            CompactionMethod::NativeTextCommand
                        },
                        provider_session_id: Some(session_id),
                        metrics,
                        source: BackendCompactionObservationSource::GrokCommand {
                            session_id: result
                                .provider_session_id
                                .as_ref()
                                .map(|id| id.0.clone())
                                .unwrap_or_default(),
                            operation_id: request.operation_id.clone(),
                        },
                        user_focus: focus.map(|text| BackendCompactionUserFocus {
                            text,
                            provenance: BackendCompactionUserFocusProvenance::TydeRequest,
                        }),
                    },
                )));
        }
        let _ = terminal_tx.send(result);
    }

    async fn dispatch_grok_compact(&self, focus: Option<&str>) -> Result<bool, String> {
        let session_id = self.state.with(|state| state.session_id.clone()).await;
        let mut params = json!({ "sessionId": session_id });
        if let Some(focus) = focus {
            params["userContext"] = json!(focus);
        }
        match self
            .bridge
            .request("_x.ai/compact_conversation", params)
            .await
        {
            Ok(_) => {
                self.bridge.sync_inbound().await?;
                return Ok(true);
            }
            Err(error) if grok_compact_method_missing(&error) => {}
            Err(error) => return Err(error),
        }

        let prompt = match focus {
            Some(focus) => format!("/compact {focus}"),
            None => "/compact".to_owned(),
        };
        self.emitter.typing_status_changed(true);
        {
            self.state
                .with({
                    move |state| {
                        state.provider_turn_quarantined = false;
                        state.cancelled = false;
                    }
                })
                .await
        }
        let params = json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": prompt }],
        });
        let response = match self.run_prompt(params).await {
            Ok(value) => value,
            Err(error) => {
                if self.state.with(|state| state.cancelled).await {
                    self.bridge.sync_inbound().await?;
                    self.emitter.typing_status_changed(false);
                    return Err("Grok compaction was cancelled".to_owned());
                }
                self.emitter.typing_status_changed(false);
                return Err(error.to_string());
            }
        };
        self.bridge.sync_inbound().await?;
        if self
            .state
            .with(|state| state.provider_turn_quarantined)
            .await
        {
            self.emitter.typing_status_changed(false);
            return Err("Grok compaction was quarantined after a provider error".to_owned());
        }
        let stop_reason = response
            .get("stopReason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if stop_reason == "cancelled" {
            self.emitter.typing_status_changed(false);
            return Err("Grok compaction was cancelled".to_owned());
        }
        if stop_reason == "failed" || stop_reason == "error" {
            let message = response
                .get("error")
                .and_then(|value| value.get("message"))
                .and_then(Value::as_str)
                .or_else(|| response.get("message").and_then(Value::as_str))
                .unwrap_or("Grok compact prompt failed")
                .to_owned();
            self.emitter.typing_status_changed(false);
            return Err(message);
        }
        self.finalize_active_stream_if_any(Some(response), true)
            .await;
        Ok(false)
    }

    async fn record_grok_compact_started(&self, update: &Value) {
        let tokens = json_u64(update, &["tokens_used", "tokensUsed"]);
        self.state
            .with({
                move |state| {
                    if let Some(pending) = state.pending_compaction.as_mut() {
                        pending.tokens_before = tokens.or(pending.tokens_before);
                    }
                }
            })
            .await
    }

    async fn record_grok_compact_completed(&self, update: &Value) {
        let before = json_u64(update, &["tokens_before", "tokensBefore"]);
        let after = json_u64(update, &["tokens_after", "tokensAfter"]);
        self.state
            .with({
                move |state| {
                    if let Some(pending) = state.pending_compaction.as_mut() {
                        pending.tokens_before = before.or(pending.tokens_before);
                        pending.tokens_after = after.or(pending.tokens_after);
                    }
                }
            })
            .await
    }

    async fn record_grok_compact_failed(&self, update: &Value) {
        let message = update
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| update.get("reason").and_then(Value::as_str))
            .unwrap_or("Grok compaction failed")
            .to_owned();
        self.state
            .with({
                let message = message.clone();
                move |state| {
                    if let Some(pending) = state.pending_compaction.as_mut() {
                        pending.failed_message = Some(message);
                    }
                }
            })
            .await
    }

    async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.antigravity_continuation_wake.notify_waiters();
        self.state.apply(|state| state.prompt_steering.wake());

        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            let session_id = self.state.with(|state| state.session_id.clone()).await;
            if !session_id.is_empty() {
                let _ = self
                    .bridge
                    .request("session/close", json!({ "sessionId": session_id }))
                    .await;
            }
        }
        self.bridge.shutdown().await;
        let mut children = self
            .state
            .with(|state| std::mem::take(&mut state.native_owned_children))
            .await;
        self.native_sessions.apply(|routes| routes.children.clear());
        let mut relays = Vec::new();
        while let Some(child) = children.pop() {
            children.extend(
                child
                    .state
                    .with(|state| std::mem::take(&mut state.native_owned_children))
                    .await,
            );
            child.emitter.close("ACP parent session closed");
            relays.push(child);
        }
        for child in relays {
            let mut tasks = child
                .state
                .with(|state| std::mem::take(&mut state.native_relay_tasks))
                .await;
            while tasks.join_next().await.is_some() {}
        }
        let mut tasks = self
            .state
            .with(|state| std::mem::take(&mut state.native_relay_tasks))
            .await;
        while tasks.join_next().await.is_some() {}
        self.native_sessions.apply(|routes| routes.pending.clear());
        self.emitter.close("ACP session closed");
    }

    async fn handle_inbound(&self, inbound: AcpInbound) {
        let inbound_admission = self.state.admit(KiroAdmissionPhase::Inbound).await;
        match inbound {
            AcpInbound::Stderr(line) => {
                self.emitter.subprocess_stderr(&line);
            }
            AcpInbound::Closed { exit_code } => {
                self.closed.store(true, Ordering::Release);
                self.state.apply(|state| state.prompt_steering.wake());
                let code = if self.shutting_down.load(Ordering::Acquire) {
                    Some(0)
                } else {
                    exit_code
                };
                self.fail_pending_grok_exit_plan_mode().await;
                self.antigravity_continuation_wake.notify_waiters();
                self.emitter.subprocess_exit(code);
            }
            AcpInbound::Notification { method, params } => {
                self.handle_notification(&method, &params).await;
            }
            AcpInbound::ServerRequest {
                id,
                method,
                params,
                origin,
            } => {
                if self.adapter.backend_kind() == protocol::BackendKind::Antigravity
                    && method == "elicitation/create"
                {
                    self.handle_antigravity_question(origin, id, params).await;
                    return;
                }
                if self.adapter.backend_kind() == protocol::BackendKind::Grok
                    && is_grok_exit_plan_mode_method(&method)
                {
                    self.handle_grok_exit_plan_mode(id, params).await;
                    return;
                }
                if self.adapter.backend_kind() == protocol::BackendKind::Grok
                    && (method.starts_with("x.ai/") || method.starts_with("_x.ai/"))
                {
                    eprintln!(
                        "TYDE ACP GROK SERVER REQUEST method={method} params_present={}",
                        !params.is_null()
                    );
                }
                match self
                    .bridge
                    .handle_server_request(&origin, id.clone(), &method, &params)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = origin.respond(id, json!({ "ignored": true })).await;
                    }
                    Err(err) => {
                        self.emitter.subprocess_stderr(&format!(
                            "Failed to handle server request '{method}': {err}"
                        ));
                        let _ = origin.respond_error(id, -32_000, &err).await;
                    }
                }
            }
            AcpInbound::Barrier { ack } => {
                let _ = ack.send(());
            }
        }
        drop(inbound_admission);
    }
    fn handle_notification<'a>(
        &'a self,
        method: &'a str,
        params: &'a Value,
    ) -> futures_util::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            let actual = params
                .get("sessionId")
                .or_else(|| params.get("session_id"))
                .and_then(Value::as_str);
            let obsolete_startup_update_kind = params
                .get("update")
                .unwrap_or(params)
                .get("sessionUpdate")
                .or_else(|| params.get("update").unwrap_or(params).get("session_update"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let foreign = {
                match self.state.with({
                    let actual = actual.map(str::to_owned);
                    let method = method.to_owned();
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
let actual = actual.as_deref();
let method = &method;
std::ops::ControlFlow::Continue({
                let obsolete_startup_metadata = state.replaying_history
                    && actual == Some(state.session_id.as_str())
                    && state
                        .replay_session_id
                        .as_deref()
                        .is_some_and(|requested| requested != state.session_id)
                    && ((adapter.backend_kind() == protocol::BackendKind::Kiro
                        && method == "_kiro.dev/commands/available")
                        || (adapter.backend_kind() == protocol::BackendKind::Antigravity
                            && method == "session/update"
                            && matches!(
                                obsolete_startup_update_kind.as_deref(),
                                Some(
                                    "available_commands_update"
                                        | "config_option_update"
                                        | "usage_update"
                                        | "session_info_update"
                                )
                            )));
                let foreign = actual
                    .filter(|actual| {
                        *actual != state.session_id
                            && !(state.replaying_history
                                && state.replay_session_id.as_deref() == Some(*actual))
                    })
                    .map(str::to_owned);
                tracing::info!(
                    target: "tyde_acp_resume",
                    method = diagnostic_notification_method(method),
                    replaying_history = state.replaying_history,
                    identity_present = actual.is_some(),
                    requested_identity_present = state.replay_session_id.is_some(),
                    matches_current = actual == Some(state.session_id.as_str()),
                    matches_requested = actual.is_some() && actual == state.replay_session_id.as_deref(),
                    decision = if obsolete_startup_metadata {
                        "drop_obsolete_startup_metadata"
                    } else if foreign.is_some() {
                        "foreign_route"
                    } else {
                        "local_route"
                    },
                    "ACP notification identity routing before normalization"
                );
                // session/new metadata must not replace the requested session's
                // command or config state while session/load is replaying.
                if obsolete_startup_metadata {
                    return std::ops::ControlFlow::Break(());
                }
                foreign

})
                    }
                }).await {
                    std::ops::ControlFlow::Continue(value) => value,
                    std::ops::ControlFlow::Break(value) => return value,
                }
            };
            if let Some(session_id) = foreign {
                let child = self
                    .native_sessions
                    .with({
                        let method = method.to_owned();
                        let params = params.clone();
                        move |routes| {
                            let child = routes
                                .children
                                .get(&session_id)
                                .and_then(std::sync::Weak::upgrade);
                            if child.is_none() {
                                eprintln!("TYDE ACP BUFFER CHILD method={method}");
                                routes
                                    .pending
                                    .entry(session_id)
                                    .or_default()
                                    .push((method, params));
                            }
                            child
                        }
                    })
                    .await;
                if let Some(child) = child {
                    child.handle_notification(method, params).await;
                }
                return;
            }
            // session/load replays the existing transcript. Relocation must not
            // duplicate those messages and historical tool executions.
            if self.workspace_reload_in_progress.load(Ordering::Acquire) {
                return;
            }
            self.handle_local_notification(method, params).await;
        })
    }

    async fn handle_local_notification(&self, method: &str, params: &Value) {
        match method {
            "session/update" => {
                let update = params.get("update").unwrap_or(params);
                let update_kind = update
                    .get("sessionUpdate")
                    .or_else(|| update.get("session_update"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !self
                    .accept_replay_notification_session(method, update_kind, params)
                    .await
                {
                    return;
                }
                self.handle_standard_update(params).await;
            }
            other => {
                // Anything that isn't the standard notification is only
                // meaningful if this agent's adapter recognizes it.
                let Some(normalized) = self.adapter.normalize_notification(other, params) else {
                    return;
                };
                if !self
                    .accept_replay_notification_session(method, normalized.session_update, params)
                    .await
                {
                    return;
                }
                let mut normalized_params = normalized.params;
                if self.adapter.backend_kind() == protocol::BackendKind::Grok
                    && matches!(normalized.session_update, "response_end" | "turn_end")
                {
                    let (session_id, native_child) = self
                        .state
                        .with(|state| (state.session_id.clone(), state.native_child))
                        .await;
                    tracing::info!(target: "tyde_project_entry_diagnostic", native_child, update = normalized.session_update, "Grok native info entered");
                    if let Ok(info) = self
                        .bridge
                        .request("_x.ai/session/info", json!({ "sessionId": session_id }))
                        .await
                    {
                        normalized_params["_tydeSessionInfo"] = info;
                    }
                    tracing::info!(target: "tyde_project_entry_diagnostic", native_child, update = normalized.session_update, "Grok native info settled");
                    if normalized.session_update == "turn_end"
                        && let Ok(usage) = self
                            .bridge
                            .request("_x.ai/session/usage", json!({ "sessionId": session_id }))
                            .await
                    {
                        normalized_params["_tydeSessionUsage"] = usage;
                    }
                }
                self.handle_normalized_update(normalized.session_update, &normalized_params)
                    .await;
            }
        }
    }

    /// Routed children stay registered after their turns for late-output
    /// attribution, and transcript-replayed children are already complete when
    /// recorded. Only a routed child that has not finished its turn, or has
    /// reopened native work, is outstanding.
    async fn running_native_children(&self) -> usize {
        let mut pending = self
            .state
            .with(|state| state.native_owned_children.clone())
            .await;
        let mut running = 0;
        while let Some(child) = pending.pop() {
            let (busy, grandchildren) = child
                .state
                .with(|state| {
                    (
                        !state.native_child_turn_completed
                            || state.active_response.is_some()
                            || !state.active_tool_contexts.is_empty()
                            || state.grok_pending_turn_end.is_some(),
                        state.native_owned_children.clone(),
                    )
                })
                .await;
            running += usize::from(busy);
            pending.extend(grandchildren);
        }
        running
    }

    async fn register_native_child(
        &self,
        session_id: protocol::SessionId,
        name: String,
        tool_call_id: &str,
    ) {
        let Some(subagents) = self
            .state
            .with(|state| state.capacity.emitter.clone())
            .await
        else {
            return;
        };
        if self
            .native_sessions
            .with({
                let session_id = session_id.clone();
                move |routes| {
                    routes
                        .children
                        .get(&session_id.0)
                        .and_then(std::sync::Weak::upgrade)
                        .is_some()
                }
            })
            .await
        {
            return;
        }
        let handle = match subagents
            .on_subagent_spawned(
                tool_call_id.to_owned(),
                name.clone(),
                String::new(),
                self.adapter.agent_name().to_owned(),
                Some(session_id.clone()),
            )
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                self.emitter.backend_error(&error);
                return;
            }
        };
        let state = {
            self.state
                .with({
                    let session_id = session_id.clone();
                    let subagents = subagents.clone();
                    move |parent| KiroState {
                        session_id: session_id.0.clone(),
                        workspace_root: parent.workspace_root.clone(),
                        workspace_roots: parent.workspace_roots.clone(),
                        model: parent.model.clone(),
                        mode: parent.mode.clone(),
                        startup_mcp_servers: parent.startup_mcp_servers.clone(),
                        grok_turn_sequence: 1,
                        native_child: true,
                        capacity: KiroCapacityState {
                            emitter: Some(subagents),
                            ..Default::default()
                        },
                        ..Default::default()
                    }
                })
                .await
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let child = Arc::new(KiroInner {
            failure_emitter: Arc::clone(&self.failure_emitter),
            relocation_wake: self.relocation_wake.clone(),
            adapter: Arc::clone(&self.adapter),
            capabilities: self.capabilities.clone(),
            bridge: Arc::clone(&self.bridge),
            emitter: Arc::new(TurnEmitter::new_for_agent(
                events_tx,
                AgentName(self.adapter.agent_name()),
            )),
            state: KiroStateActor::spawn(state),
            shutting_down: Arc::clone(&self.shutting_down),
            closed: Arc::clone(&self.closed),
            workspace_reload_in_progress: AtomicBool::new(false),
            capacity_probe: None,
            in_flight_prompts: AtomicUsize::new(0),
            native_sessions: self.native_sessions.clone(),
            antigravity_continuation_wake: Arc::new(tokio::sync::Notify::new()),
        });
        self.state.apply({
            let child = Arc::clone(&child);
            move |state| state.native_owned_children.push(child)
        });
        let pending = self
            .native_sessions
            .with({
                let session_id = session_id.clone();
                let child = Arc::downgrade(&child);
                move |routes| {
                    routes.children.insert(session_id.0.clone(), child);
                    routes.pending.remove(&session_id.0).unwrap_or_default()
                }
            })
            .await;
        let progress = protocol::ToolProgressData {
            tool_call_id: tool_call_id.to_owned(),
            execution_mode: protocol::ToolExecutionMode::Background,
            cancellable: false,
            update: protocol::ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
                backend_kind: None,
                agent_id: handle.agent_id.clone(),
                agent_name: name,
                last_tool_name: None,
                tool_calls: 0,
                completed: false,
                status: protocol::SubAgentProgressStatus::Running,
            }),
        };
        self.emitter.tool_progress(&progress);
        let relay_owner = subagents;
        let relay_session = session_id.clone();
        let failure_emitter = Arc::clone(&self.failure_emitter);
        let shutting_down = Arc::clone(&self.shutting_down);
        let relay_name = progress.update.clone();
        let parent_emitter = Arc::clone(&self.emitter);
        self.state.apply(move |state| {
            state
                .native_relay_tasks
                .spawn(crate::backend::subprocess::inherit_execution(async move {
                    let mut progress = progress;
                    let mut handle = handle;
                    while let Some(raw) = events_rx.recv().await {
                        if raw.get("kind").and_then(Value::as_str) == Some("ModelRequestTokenUsage")
                        {
                            if let Some(data) = raw.get("data")
                                && let Ok(usage) = serde_json::from_value(data.clone())
                            {
                                let _ = handle.model_usage_tx.send(usage);
                            }
                            continue;
                        }
                        if let Some(event) = map_kiro_value_to_chat_event(&raw) {
                            if matches!(event, protocol::ChatEvent::TypingStatusChanged(true))
                                && handle.event_tx.is_closed()
                            {
                                let protocol::ToolProgressUpdate::SubAgent(metadata) = &relay_name
                                else {
                                    unreachable!("native relay progress")
                                };
                                match relay_owner
                                    .on_subagent_spawned(
                                        progress.tool_call_id.clone(),
                                        metadata.agent_name.clone(),
                                        String::new(),
                                        "grok".to_owned(),
                                        Some(relay_session.clone()),
                                    )
                                    .await
                                {
                                    Ok(reopened) => {
                                        if let protocol::ToolProgressUpdate::SubAgent(details) =
                                            &mut progress.update
                                        {
                                            details.agent_id = reopened.agent_id.clone();
                                        }
                                        handle = reopened;
                                    }
                                    Err(error) => {
                                        shutting_down.store(true, Ordering::Release);
                                        failure_emitter.backend_error(&error);
                                        failure_emitter.close(&error);
                                        return;
                                    }
                                }
                            }
                            if let protocol::ToolProgressUpdate::SubAgent(details) =
                                &mut progress.update
                            {
                                match &event {
                                    protocol::ChatEvent::ToolRequest(request) => {
                                        details.tool_calls += 1;
                                        details.last_tool_name = Some(request.tool_name.clone());
                                    }
                                    protocol::ChatEvent::TypingStatusChanged(active) => {
                                        details.completed = !active;
                                        details.status = if *active {
                                            protocol::SubAgentProgressStatus::Running
                                        } else {
                                            protocol::SubAgentProgressStatus::Completed
                                        };
                                    }
                                    _ => {}
                                }
                            }
                            let _ = handle.event_tx.send(event);
                            parent_emitter.tool_progress(&progress);
                        }
                    }
                }));
        });
        eprintln!("TYDE ACP NATIVE SESSION ROUTE registered=true");
        for (method, params) in pending {
            child.handle_notification(&method, &params).await;
        }
    }

    async fn accept_replay_notification_session(
        &self,
        method: &str,
        update_kind: &str,
        params: &Value,
    ) -> bool {
        let error = {
            match self.state.with({
                let method = method.to_owned();
                let update_kind = update_kind.to_owned();
                let params = params.to_owned();
                let adapter = Arc::clone(&self.adapter);
                move |state| {
let method = &method;
let update_kind = &update_kind;
let params = &params;
std::ops::ControlFlow::Continue({
            if !state.replaying_history {
                tracing::info!(
                    target: "tyde_acp_resume",
                    method = diagnostic_notification_method(method),
                    update_kind = diagnostic_update_kind(update_kind),
                    decision = "accept_non_replay",
                    "ACP recognized notification identity validation"
                );
                return std::ops::ControlFlow::Break(true);
            }
            let expected = state.replay_session_id.as_deref();
            let actual = params
                .get("sessionId")
                .or_else(|| params.get("session_id"))
                .and_then(Value::as_str);
            let error = match (expected, actual) {
                (Some(expected), Some(actual)) if expected == actual => None,
                (Some(_), Some(actual))
                    if matches!(
                        adapter.backend_kind(),
                        protocol::BackendKind::Grok | protocol::BackendKind::Opencode
                    ) && actual == state.session_id =>
                {
                    None
                }
                (Some(_), Some(actual)) => Some(format!(
                    "{} session replay identity mismatch: method={}, update_kind={}, \
                     matches_current={}, matches_requested=false",
                    adapter.display_name(),
                    diagnostic_notification_method(method),
                    diagnostic_update_kind(update_kind),
                    actual == state.session_id,
                )),
                (Some(_), None) => {
                    Some("ACP session replay event omitted its session identity".to_string())
                }
                (None, _) => {
                    Some("ACP session replay received an event outside session/load".to_string())
                }
            };
            tracing::info!(
                target: "tyde_acp_resume",
                phase = "replay",
                method = diagnostic_notification_method(method),
                update_kind = diagnostic_update_kind(update_kind),
                identity_present = actual.is_some(),
                requested_identity_present = expected.is_some(),
                matches_current = actual == Some(state.session_id.as_str()),
                matches_requested = actual.is_some() && actual == expected,
                decision = if error.is_some() { "reject" } else { "accept" },
                first_rejection = error.is_some() && state.replay_error.is_none(),
                prior_rejection = state.replay_error.is_some(),
                "ACP recognized notification identity validation"
            );
            error

})
                }
            }).await {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        };

        if let Some(error) = error {
            self.set_replay_error(error).await;
            false
        } else {
            true
        }
    }

    /// Ask the adapter to describe a tool call.
    ///
    /// ACP carries the classification in `kind`; everything else in the
    /// payload is agent-defined, which is why the adapter decides.
    async fn map_tool_request(
        &self,
        params: &Value,
        tool_name: &str,
        args: &Value,
        workspace_root: &str,
    ) -> Value {
        let wire_kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
        let normalized_kind = if self.adapter.backend_kind() == protocol::BackendKind::Antigravity
            || (self.adapter.backend_kind() == protocol::BackendKind::Grok
                && (tool_name == "spawn_subagent"
                    || super::adapters::grok::is_exit_plan_mode_tool(tool_name)))
        {
            tool_name.to_owned()
        } else if wire_kind == "other"
            && matches!(
                self.adapter.backend_kind(),
                protocol::BackendKind::Opencode | protocol::BackendKind::Grok
            )
        {
            self.adapter
                .normalize_tool_name(
                    params
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(wire_kind),
                    args,
                    params,
                )
                .into_owned()
        } else {
            wire_kind.to_owned()
        };
        let mapped = self
            .adapter
            .map_tool_request(&normalized_kind, args, workspace_root)
            .await;
        if normalized_kind == "read" && mapped.get("kind").and_then(Value::as_str) == Some("Other")
        {
            let tool_call_id = params
                .get("toolCallId")
                .or_else(|| params.get("tool_call_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("<missing>");
            let mut raw_input_keys = args
                .as_object()
                .map(|object| object.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            raw_input_keys.sort();
            tracing::warn!(
                message = "ACP read normalization degraded to Other",
                agent = self.adapter.display_name(),
                tool_call_id_present = !tool_call_id.is_empty(),
                raw_input_key_count = raw_input_keys.len(),
            );
        }
        mapped
    }

    /// Handle an update an adapter rewrote into standard terms.
    ///
    /// The payload is already flat (no `update` envelope), so it goes straight
    /// to the shared dispatch.
    async fn handle_normalized_update(&self, update_type: &str, params: &Value) {
        if update_type == "available_commands_update" {
            self.handle_available_commands_update(params).await;
            return;
        }
        if self.should_drop_quarantined_update(update_type).await {
            return;
        }
        self.dispatch_session_update(update_type, params).await;
    }

    /// A provider error quarantines the rest of the turn. Error updates still
    /// get through, because that is how the quarantine is lifted and reported.
    async fn should_drop_quarantined_update(&self, update_type: &str) -> bool {
        if update_type == "error" {
            return false;
        }
        self.state
            .with({
                let update_type = update_type.to_owned();
                move |state| {
                    let update_type = &update_type;
                    let suppressed = !state.replaying_history
                        && (state.provider_turn_quarantined || state.cancelled);
                    if suppressed && state.cancelled {
                        eprintln!("TYDE ACP DROP CANCELLED UPDATE type={update_type}");
                    }
                    suppressed
                }
            })
            .await
    }

    /// The one place a `session/update` discriminant is turned into behavior.
    ///
    /// Both the standard notification and anything an adapter normalized land
    /// here, so an agent with a proprietary notification family gets exactly
    /// the same handling as a conforming one.
    async fn dispatch_session_update(&self, update_type: &str, update: &Value) {
        if self.adapter.backend_kind() == protocol::BackendKind::Grok
            && matches!(update_type, "agent_message_chunk" | "agent_thought_chunk")
        {
            self.flush_pending_grok_response_end().await;
        }
        match update_type {
            "agent_message_chunk" => self.handle_agent_message_chunk(update).await,
            "user_message_chunk" => self.handle_user_message_chunk(update).await,
            "agent_thought_chunk" => self.handle_reasoning_chunk(update).await,
            "tool_call" => self.handle_tool_call(update).await,
            "tool_call_update" => self.handle_tool_call_update(update).await,
            "error" => self.handle_error_notification(update).await,
            "plan" => self.handle_plan_update(update),
            "usage_update"
                if matches!(
                    self.adapter.backend_kind(),
                    protocol::BackendKind::Opencode | protocol::BackendKind::Antigravity
                ) =>
            {
                let used = update.get("used").and_then(Value::as_u64);
                let size = update.get("size").and_then(Value::as_u64);
                let mut sync_antigravity = false;
                if let (Some(input_tokens), Some(context_window)) = (used, size)
                    && context_window >= input_tokens
                {
                    let kind = self.adapter.backend_kind();
                    sync_antigravity = self
                        .state
                        .with(move |state| {
                            let context = CurrentContextUsage::Known {
                                input_tokens,
                                context_window,
                            };
                            if kind == protocol::BackendKind::Antigravity {
                                state.antigravity_current_context_usage = Some(context);
                                return !state.replaying_history;
                            } else {
                                state.opencode_current_context_usage = Some(context);
                            }
                            false
                        })
                        .await;
                }
                if sync_antigravity {
                    self.sync_antigravity_requests(None, None, false, false)
                        .await;
                }
                if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
                    self.antigravity_continuation_wake.notify_waiters();
                }
            }
            "native_child_started" => {
                let Some(session_id) = update.get("child_session_id").and_then(Value::as_str)
                else {
                    self.emitter
                        .backend_error("Native child start omitted its conversation identity");
                    return;
                };
                let child = self
                    .native_sessions
                    .with({
                        let session_id = session_id.to_owned();
                        move |routes| {
                            routes
                                .children
                                .get(&session_id)
                                .and_then(std::sync::Weak::upgrade)
                        }
                    })
                    .await;
                // First registration initializes an unfinished turn. Later
                // attempts have this explicit native start before tool enrichment.
                if let Some(child) = child {
                    child
                        .state
                        .with(|state| state.native_child_turn_completed = false)
                        .await;
                    child.emitter.typing_status_changed(true);
                }
            }
            "response_end" => self.handle_grok_response_end(update).await,
            // Not part of the standard update family; adapters for agents that
            // signal end-of-turn out of band normalize onto this.
            "turn_end" => {
                if self.state.with(|state| state.replaying_history).await {
                    self.flush_replay_assistant_message().await;
                    return;
                }
                if self.adapter.backend_kind() == protocol::BackendKind::Grok {
                    self.handle_grok_turn_end(update).await;
                } else {
                    self.finalize_active_stream_if_any(Some(update.clone()), true)
                        .await;
                }
            }
            "grok_compact_started" => self.record_grok_compact_started(update).await,
            "grok_compact_completed" => self.record_grok_compact_completed(update).await,
            "grok_compact_failed" => self.record_grok_compact_failed(update).await,
            "grok_compact_cancelled" => self.record_grok_compact_failed(update).await,
            "current_mode_update" => {
                if let Some(mode) = extract_current_mode(update, self.adapter.backend_kind()) {
                    self.state
                        .with({
                            let mode = mode.clone();
                            move |state| {
                                state.mode = Some(mode);
                            }
                        })
                        .await
                }
            }
            "config_option_update" => {
                self.state
                    .with({
                        let response = update.clone();
                        let kind = self.adapter.backend_kind();
                        move |state| apply_acp_config_options(state, &response, kind)
                    })
                    .await;
            }
            _ => {}
        }
    }

    async fn handle_standard_update(&self, params: &Value) {
        let update = params.get("update").unwrap_or(params);
        let update_type = update
            .get("sessionUpdate")
            .or_else(|| update.get("session_update"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        // The command set is session state rather than turn output: agents
        // send it with session setup and after a cancel, so it must not be
        // dropped with a quarantined or cancelled turn's updates.
        if update_type == "available_commands_update" {
            self.handle_available_commands_update(update).await;
            return;
        }
        if self.should_drop_quarantined_update(update_type).await {
            return;
        }
        self.dispatch_session_update(update_type, update).await;
    }

    async fn handle_available_commands_update(&self, update: &Value) {
        let Some(commands) = acp_available_commands(update) else {
            tracing::warn!(
                update_present = !update.is_null(),
                "ACP available_commands_update carried no readable command list"
            );
            return;
        };
        let advertised = SlashCommandCatalog {
            commands: commands.clone(),
        };
        let catalog = SlashCommandCatalog {
            commands: self.adapter.normalize_slash_commands(commands),
        };
        {
            match self
                .state
                .with({
                    let catalog = catalog.clone();
                    move |state| {
                        state.advertised_slash_commands = Some(advertised);
                        if state.slash_commands.as_ref() == Some(&catalog) {
                            return std::ops::ControlFlow::Break(());
                        }
                        state.slash_commands = Some(catalog.clone());
                        std::ops::ControlFlow::Continue(())
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        }
        tracing::info!(
            target: "tyde_acp_resume",
            command_count = catalog.commands.len(),
            "ACP command catalog published"
        );
        self.emitter.slash_commands(catalog);
    }

    /// Shows a command answer Tyde obtained outside `session/prompt` as the
    /// response to the turn the command opened, then ends that turn.
    fn reply_to_slash_command(&self, reply: String, model: Option<&str>) {
        let response = self.emitter.stream_start(model);
        self.emitter.stream_delta(&response, &reply);
        self.emitter.stream_end(
            response,
            StreamEndPayload {
                content: reply,
                model_info: model.map(|model| ModelInfo {
                    model: model.to_owned(),
                }),
                ..Default::default()
            },
        );
        self.emitter.typing_status_changed(false);
    }

    async fn handle_user_message_chunk(&self, params: &Value) {
        let (replaying, session_id, user_message_index) = self
            .state
            .with(|state| {
                let idx = state.replay_user_message_index;
                (
                    state.replaying_history,
                    state
                        .replay_session_id
                        .clone()
                        .unwrap_or_else(|| state.session_id.clone()),
                    idx,
                )
            })
            .await;
        if !replaying {
            return;
        }

        let text = extract_text_from_update(params);
        let mut images = extract_images_from_update(params);
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        let mut next_user_message_index = user_message_index;
        if images.is_empty() {
            match self
                .adapter
                .user_message_images_for_replay(&session_id, user_message_index, &text)
                .await
            {
                Ok((recovered, next_idx)) => {
                    images = recovered;
                    next_user_message_index = next_idx;
                }
                Err(error) => {
                    self.set_replay_error(error).await;
                    return;
                }
            }
        }

        self.flush_replay_assistant_message().await;
        self.emitter.user_message(
            crate::backend::workspace_prompt_user_text(&text),
            (!images.is_empty()).then_some(images),
            None,
        );
        self.state
            .with(move |state| {
                state.replay_assistant_message_emitted_since_user = false;
                state.replay_user_message_index = next_user_message_index;
            })
            .await;
    }

    async fn handle_reasoning_chunk(&self, params: &Value) {
        let delta = extract_text_from_update(params);
        if delta.trim().is_empty() {
            return;
        }

        if self.state.with(|state| state.replaying_history).await {
            self.append_replay_assistant_chunk(extract_kiro_chat_message_id(params), &delta, true)
                .await;
            return;
        }

        self.transition_opencode_provider_message(extract_kiro_message_id(params))
            .await;
        self.finalize_antigravity_response_before_new_content()
            .await;

        let response = {
            match self
                .state
                .with({
                    let adapter = Arc::clone(&self.adapter);
                    let emitter = Arc::clone(&self.emitter);
                    move |state| {
                        std::ops::ControlFlow::Continue({
                            if state.replaying_history {
                                return std::ops::ControlFlow::Break(());
                            }
                            let started = state.active_response.is_none();
                            let model = state
                                .model
                                .clone()
                                .unwrap_or_else(|| adapter.display_name().to_string());
                            if started {
                                emitter.typing_status_changed(true);
                                let response = emitter.stream_start(Some(&model));
                                state.active_response = Some(response);
                                state.active_stream_text.clear();
                                state.active_stream_tool_calls.clear();
                                state.antigravity_active_response_start_terminal_responses =
                                    state.antigravity_seen_terminal_responses;
                            }
                            state.active_response.clone().expect("response just opened")
                        })
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        };
        self.emitter.stream_reasoning_delta(&response, &delta);
    }

    async fn append_replay_assistant_chunk(
        &self,
        provider_message_id: Option<ChatMessageId>,
        delta: &str,
        reasoning: bool,
    ) {
        let previous = {
            self.state
                .with({
                    let provider_message_id = provider_message_id.clone();
                    let delta = delta.to_owned();

                    move |state| {
                        let delta = &delta;
                        let active_identity = state.replay_assistant_identity.clone();
                        let identity = match active_identity {
                            Some(active)
                                if provider_message_id.is_none()
                                    || provider_message_id == active.message_id =>
                            {
                                active
                            }
                            _ => KiroReplayMessageIdentity::new(provider_message_id),
                        };

                        let previous = if state
                            .replay_assistant_identity
                            .as_ref()
                            .is_some_and(|active| active.message_id != identity.message_id)
                        {
                            state.replay_assistant_identity.take().map(|active| {
                                (
                                    active,
                                    std::mem::take(&mut state.replay_assistant_text),
                                    std::mem::take(&mut state.replay_assistant_reasoning),
                                )
                            })
                        } else {
                            None
                        };

                        state.replay_assistant_identity = Some(identity);
                        if reasoning {
                            state.replay_assistant_reasoning.push_str(delta);
                        } else {
                            state.replay_assistant_text.push_str(delta);
                        }
                        previous
                    }
                })
                .await
        };

        if let Some(previous) = previous {
            self.emit_replay_message(Some(previous)).await;
        }
    }

    async fn handle_agent_message_chunk(&self, params: &Value) {
        let raw_delta = extract_text_from_update(params);
        if raw_delta.is_empty() {
            return;
        }
        let delta = self.adapter.sanitize_stream_text(&raw_delta).into_owned();
        if delta.is_empty() {
            return;
        }

        if self.state.with(|state| state.replaying_history).await {
            self.append_replay_assistant_chunk(extract_kiro_chat_message_id(params), &delta, false)
                .await;
            return;
        }

        self.transition_opencode_provider_message(extract_kiro_message_id(params))
            .await;
        self.finalize_antigravity_response_before_new_content()
            .await;

        if !has_renderable_stream_text(&delta) {
            let has_active_stream = self
                .state
                .with(|state| state.active_response.is_some())
                .await;
            if !has_active_stream {
                return;
            }
        }

        let response = {
            self.state
                .with({
                    let delta = delta.clone();
                    let adapter = Arc::clone(&self.adapter);
                    let emitter = Arc::clone(&self.emitter);
                    move |state| {
                        if state.active_response.is_none() {
                            let model = state
                                .model
                                .clone()
                                .unwrap_or_else(|| adapter.display_name().to_string());
                            emitter.typing_status_changed(true);
                            state.active_response = Some(emitter.stream_start(Some(&model)));
                            state.active_stream_text.clear();
                            state.active_stream_tool_calls.clear();
                            state.antigravity_active_response_start_terminal_responses =
                                state.antigravity_seen_terminal_responses;
                        }
                        state.active_stream_text.push_str(&delta);
                        state.antigravity_turn_received_text_non_ws = state
                            .antigravity_turn_received_text_non_ws
                            .saturating_add(delta.chars().filter(|ch| !ch.is_whitespace()).count());
                        state.active_response.clone().expect("response just opened")
                    }
                })
                .await
        };
        self.emitter.stream_delta(&response, &delta);
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            self.antigravity_continuation_wake.notify_waiters();
        }
    }

    async fn set_replay_error(&self, message: String) {
        self.state
            .with({
                let message = message.clone();
                move |state| {
                    if state.replay_error.is_none() {
                        state.replay_error = Some(message);
                    }
                }
            })
            .await
    }

    async fn replay_error_is_set(&self) -> bool {
        self.state.with(|state| state.replay_error.is_some()).await
    }

    async fn ensure_replay_assistant_message_for_tool(
        &self,
        identity: KiroReplayMessageIdentity,
        tool_call: ToolUseData,
    ) {
        self.flush_replay_assistant_message().await;
        let should_emit = {
            self.state
                .with(move |state| state.replaying_history && state.replay_error.is_none())
                .await
        };
        if should_emit {
            self.emit_replay_assistant_message(
                identity,
                String::new(),
                String::new(),
                vec![tool_call],
                true,
            )
            .await;
        }
    }

    async fn handle_replay_tool_call(&self, params: &Value) {
        if self.replay_error_is_set().await {
            return;
        }

        let Some(mut request) = parse_tool_call_request(params) else {
            self.set_replay_error(format!(
                "ACP session replay contained tool_call without toolCallId: {params}"
            ))
            .await;
            return;
        };
        let raw_tool_name = request.tool_name.clone();
        let opencode_shell_missing_command = self.adapter.backend_kind()
            == protocol::BackendKind::Opencode
            && matches!(raw_tool_name.as_str(), "bash" | "shell")
            && request.args.get("command").is_none()
            && request.args.get("cmd").is_none();
        if opencode_shell_missing_command
            || request
                .args
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| (state.session_id.clone(), state.workspace_root.clone()))
                    .await
            };
            if let Some(args) = self
                .adapter
                .args_for_tool_request(&session_id, &workspace_root, &request.tool_call_id)
                .await
            {
                request.args = args;
            }
        }
        request.tool_name = self
            .adapter
            .normalize_tool_name(&request.tool_name, &request.args, params)
            .into_owned();
        if let Some(unwrapped) =
            self.adapter
                .unwrap_mcp_tool_args(&request.tool_name, &request.args, params)
        {
            request.args = unwrapped;
        }

        let raw_tool_call_id = normalize_tool_call_id_fragment(&request.tool_call_id);
        self.append_replay_assistant_chunk(extract_kiro_chat_message_id(params), "", false)
            .await;
        if self.replay_error_is_set().await {
            return;
        }
        let identity = {
            self.state
                .with(|state| state.replay_assistant_identity.clone())
                .await
        };
        let Some(identity) = identity else {
            self.set_replay_error(
                "ACP replay tool identity was not retained at the decode boundary".to_string(),
            )
            .await;
            return;
        };
        let (workspace_root, is_mcp_tool) = {
            self.state
                .with({
                    let request = request.clone();
                    let adapter = Arc::clone(&self.adapter);
                    let params = params.clone();
                    move |state| {
                        (
                            state.workspace_root.clone(),
                            kiro_is_startup_mcp_tool(
                                &request.tool_name,
                                &state.startup_mcp_servers,
                            ) || adapter.is_mcp_tool(
                                &request.tool_name,
                                &params,
                                &state.startup_mcp_servers,
                            ),
                        )
                    }
                })
                .await
        };
        let tool_type = self
            .map_tool_request(params, &request.tool_name, &request.args, &workspace_root)
            .await;
        let canonical_id = normalize_tool_call_id_fragment(&raw_tool_call_id);

        {
            match self
                .state
                .with({
                    let canonical_id = canonical_id.clone();
                    let request = request.clone();
                    let tool_type = tool_type.clone();

                    let raw_tool_call_id = raw_tool_call_id.clone();
                    let identity = identity.clone();
                    move |state| {
                        if state.active_tool_contexts.contains_key(&canonical_id) {
                            state.replay_error = Some(format!(
                                "ACP session replay contained duplicate tool_call id {canonical_id}"
                            ));
                            return std::ops::ControlFlow::Break(());
                        }

                        state.active_tool_contexts.insert(
                            canonical_id.clone(),
                            KiroToolContext {
                                tool_name: request.tool_name.clone(),
                                tool_type: tool_type.clone(),
                                is_mcp_tool,
                                request_emitted: true,
                                defer_request_until_completion: false,
                                pending_completion: None,
                            },
                        );
                        state
                            .tool_call_aliases
                            .insert(tool_alias_raw_key(&raw_tool_call_id), canonical_id.clone());
                        if let Some(message_id) = identity.message_id.as_ref() {
                            state.tool_call_aliases.insert(
                                tool_alias_message_key(&message_id.0, &raw_tool_call_id),
                                canonical_id.clone(),
                            );
                        }

                        std::ops::ControlFlow::Continue(())
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        }

        self.ensure_replay_assistant_message_for_tool(
            identity,
            ToolUseData {
                tool_call_id: canonical_id.clone(),
                name: request.tool_name.clone(),
                arguments: public_acp_tool_arguments(&request.args),
                content_offset: Some(0),
            },
        )
        .await;
        if self.replay_error_is_set().await {
            return;
        }

        self.emitter
            .tool_request(&canonical_id, kiro_tool_request_type(tool_type));
        if parse_tool_call_completion(params, Some(request.tool_name)).is_some() {
            self.handle_replay_tool_call_update(params).await;
        }
    }

    async fn handle_replay_tool_call_update(&self, params: &Value) {
        if self.replay_error_is_set().await {
            return;
        }

        let raw_tool_call_id =
            extract_kiro_tool_call_id(params).map(|raw| normalize_tool_call_id_fragment(&raw));
        let message_id = extract_kiro_message_id(params);

        let (resolved_tool_call_id, fallback_name) = {
            self.state
                .with({
                    let raw_tool_call_id = raw_tool_call_id.clone();
                    let message_id = message_id.clone();
                    move |state| {
                        let resolved_id = resolve_tool_call_id_alias(
                            state,
                            raw_tool_call_id.as_deref(),
                            message_id.as_deref(),
                        );
                        let fallback_name = resolved_id
                            .as_ref()
                            .and_then(|id| state.active_tool_contexts.get(id))
                            .map(|ctx| ctx.tool_name.clone());
                        (resolved_id, fallback_name)
                    }
                })
                .await
        };

        let Some(resolved_tool_call_id) = resolved_tool_call_id else {
            self.set_replay_error(format!(
                "ACP session replay contained tool_call_update for unknown toolCallId: {params}"
            ))
            .await;
            return;
        };
        let Some(mut completion) = parse_tool_call_completion(params, fallback_name) else {
            return;
        };
        completion.tool_call_id = resolved_tool_call_id;

        let enrich_mcp = if matches!(
            self.adapter.backend_kind(),
            protocol::BackendKind::Opencode | protocol::BackendKind::Antigravity
        ) {
            self.state
                .with({
                    let tool_call_id = completion.tool_call_id.clone();
                    move |state| {
                        state
                            .active_tool_contexts
                            .get(&tool_call_id)
                            .is_some_and(|context| context.is_mcp_tool)
                    }
                })
                .await
        } else {
            false
        };
        if enrich_mcp {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| {
                        (
                            state
                                .replay_session_id
                                .clone()
                                .unwrap_or_else(|| state.session_id.clone()),
                            state.workspace_root.clone(),
                        )
                    })
                    .await
            };
            let enriched = if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
                tokio::select! {
                    result = self.adapter.result_for_tool_completion(
                        &session_id,
                        &workspace_root,
                        &completion.tool_call_id,
                    ) => result,
                    _ = self.wait_until_antigravity_cancelled_or_closed() => return,
                }
            } else {
                self.adapter
                    .result_for_tool_completion(
                        &session_id,
                        &workspace_root,
                        &completion.tool_call_id,
                    )
                    .await
            };
            match enriched {
                Ok(Some(result)) => completion.tool_result = result,
                Ok(None) => {}
                Err(error) => {
                    self.set_replay_error(error).await;
                    return;
                }
            }
        }

        let completion_to_emit =
            {
                match self.state.with({
                let mut completion = completion.clone();
                let raw_tool_call_id = raw_tool_call_id.clone();
                let message_id = message_id.clone();
                let adapter = Arc::clone(&self.adapter);
                move |state| {

std::ops::ControlFlow::Continue({
            let Some(context) = state.active_tool_contexts.get(&completion.tool_call_id) else {
                state.replay_error = Some(format!(
                    "ACP session replay lost context for tool_call_update id {}",
                    completion.tool_call_id
                ));
                return std::ops::ControlFlow::Break(());
            };

            completion.tool_name = context.tool_name.clone();
            completion.is_mcp_tool = context.is_mcp_tool;
            let task_update = adapter
                .map_task_update(&completion, Some(&context.tool_type));
            let tool_result = adapter
                .map_tool_result(&completion, Some(&context.tool_type));
            let (success, error) = normalize_mapped_tool_outcome(
                &completion.tool_call_id,
                &completion.tool_name,
                &tool_result,
                completion.success,
                completion.error.clone(),
            );
            let output = (
                completion.tool_call_id.clone(),
                completion.tool_name.clone(),
                tool_result,
                success,
                error,
                task_update,
            );

            state.active_tool_contexts.remove(&completion.tool_call_id);
            // Recorded so a live call after replay that reuses a replayed id
            // mints a fresh occurrence instead of colliding with the retired
            // replayed identity.
            state
                .completed_tool_call_ids
                .insert(completion.tool_call_id.clone());
            remove_tool_call_aliases(
                &mut state.tool_call_aliases,
                &completion.tool_call_id,
                raw_tool_call_id.as_deref(),
                message_id.as_deref(),
            );
            output

})
                }
            }).await {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
            };

        let (tool_call_id, _tool_name, tool_result, success, error, task_update) =
            completion_to_emit;
        self.emitter.tool_completed(
            &tool_call_id,
            kiro_tool_execution_outcome(tool_result, success, error),
        );
        if let Some(tasks) = task_update {
            self.emitter.task_update(&tasks);
        }
    }

    async fn handle_tool_call(&self, params: &Value) {
        if self.state.with(|state| state.replaying_history).await {
            self.handle_replay_tool_call(params).await;
            return;
        }

        let Some(mut request) = parse_tool_call_request(params) else {
            self.emitter.subprocess_stderr(&format!(
                "Ignoring ACP tool_call without toolCallId: {params}"
            ));
            return;
        };
        if matches!(
            self.adapter.backend_kind(),
            protocol::BackendKind::Opencode | protocol::BackendKind::Antigravity
        ) {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| (state.session_id.clone(), state.workspace_root.clone()))
                    .await
            };
            let provider_message_id =
                if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
                    tokio::select! {
                        id = self.adapter.provider_message_id_for_tool(
                            &session_id,
                            &workspace_root,
                            &request.tool_call_id,
                        ) => id,
                        _ = self.wait_until_antigravity_cancelled_or_closed() => return,
                    }
                } else {
                    self.adapter
                        .provider_message_id_for_tool(
                            &session_id,
                            &workspace_root,
                            &request.tool_call_id,
                        )
                        .await
                };
            match provider_message_id {
                Ok(provider_message_id) => {
                    if self.adapter.backend_kind() == protocol::BackendKind::Opencode {
                        self.transition_opencode_provider_message(provider_message_id)
                            .await;
                    } else {
                        self.transition_antigravity_provider_message(provider_message_id)
                            .await;
                    }
                }
                Err(error) => {
                    self.emitter.backend_error(&error);
                }
            }
        }
        let raw_tool_name = request.tool_name.clone();
        let opencode_shell_missing_command = self.adapter.backend_kind()
            == protocol::BackendKind::Opencode
            && matches!(raw_tool_name.as_str(), "bash" | "shell")
            && request.args.get("command").is_none()
            && request.args.get("cmd").is_none();
        if opencode_shell_missing_command
            || request
                .args
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| (state.session_id.clone(), state.workspace_root.clone()))
                    .await
            };
            if let Some(args) = self
                .adapter
                .args_for_tool_request(&session_id, &workspace_root, &request.tool_call_id)
                .await
            {
                request.args = args;
            }
        }
        request.tool_name = self
            .adapter
            .normalize_tool_name(&request.tool_name, &request.args, params)
            .into_owned();
        if let Some(unwrapped) =
            self.adapter
                .unwrap_mcp_tool_args(&request.tool_name, &request.args, params)
        {
            request.args = unwrapped;
        }
        let raw_tool_call_id = normalize_tool_call_id_fragment(&request.tool_call_id);
        let defer_request_until_completion =
            self.adapter.defer_tool_request(
                params.get("kind").and_then(Value::as_str).unwrap_or(""),
                &request.args,
            ) || super::adapters::grok::is_exit_plan_mode_tool(&request.tool_name);

        let incoming_message_id = extract_kiro_message_id(params);
        let (workspace_root, is_mcp_tool) = {
            self.state
                .with({
                    let request = request.clone();
                    let adapter = Arc::clone(&self.adapter);
                    let params = params.clone();
                    move |state| {
                        (
                            state.workspace_root.clone(),
                            kiro_is_startup_mcp_tool(
                                &request.tool_name,
                                &state.startup_mcp_servers,
                            ) || adapter.is_mcp_tool(
                                &request.tool_name,
                                &params,
                                &state.startup_mcp_servers,
                            ),
                        )
                    }
                })
                .await
        };

        let tool_type = self
            .map_tool_request(params, &request.tool_name, &request.args, &workspace_root)
            .await;
        // Mapping can suspend on a file read while a cancellation runs, so the
        // commit rechecks the turn and emits its events in the same transition.
        self.state
            .with({
                let mut tool_type = tool_type;
                let adapter = Arc::clone(&self.adapter);
                let emitter = Arc::clone(&self.emitter);
                move |state| {
                    if state.cancelled || state.provider_turn_quarantined {
                        eprintln!(
                            "TYDE ACP DROP TOOL CALL MAPPED AFTER TURN END cancelled={} quarantined={}",
                            state.cancelled, state.provider_turn_quarantined
                        );
                        return;
                    }
                    let mut start_event: Option<String> = None;
                    let mut declaration: Option<(ToolUseData, String, Value)> = None;
                    let canonical_id = build_canonical_tool_call_id(
                        state,
                        incoming_message_id.as_deref().unwrap_or_default(),
                        &raw_tool_call_id,
                    );
                    let duplicate_request =
                        state.active_tool_contexts.contains_key(&canonical_id);

                    if super::adapters::grok::is_exit_plan_mode_tool(&request.tool_name) {
                        tool_type = super::adapters::grok::exit_plan_mode_tool_type(
                            super::adapters::grok::plan_from_tool_args(&request.args),
                            super::adapters::grok::plan_path_from_tool_args(&request.args),
                        );
                    }

                    let context = state
                        .active_tool_contexts
                        .entry(canonical_id.clone())
                        .or_insert_with(|| KiroToolContext {
                            tool_name: request.tool_name.clone(),
                            tool_type: tool_type.clone(),
                            is_mcp_tool,
                            request_emitted: false,
                            defer_request_until_completion,
                            pending_completion: None,
                        });
                    let prev_tool_type = context.tool_type.clone();
                    let request_already_emitted = context.request_emitted;
                    context.tool_type = tool_type.clone();
                    context.is_mcp_tool |= is_mcp_tool;

                    if duplicate_request && request_already_emitted {
                        let changed = prev_tool_type != tool_type;
                        if changed {
                            // The re-emitted request advances the emitted identity, so
                            // the stored context must advance with it: a titleless
                            // completion later falls back to `context.tool_name`, which
                            // has to name the card the user is actually looking at.
                            // "tool" is the parser's missing-title placeholder and must
                            // not overwrite a real name.
                            if request.tool_name != "tool" {
                                context.tool_name = request.tool_name.clone();
                            }
                        }
                    }

                    state
                        .tool_call_aliases
                        .insert(tool_alias_raw_key(&raw_tool_call_id), canonical_id.clone());
                    if let Some(message_id) = incoming_message_id.as_deref() {
                        state.tool_call_aliases.insert(
                            tool_alias_message_key(message_id, &raw_tool_call_id),
                            canonical_id.clone(),
                        );
                    }

                    if !duplicate_request {
                        if state.active_response.is_none() {
                            state.active_stream_text.clear();
                            state.active_stream_tool_calls.clear();
                            let model = state
                                .model
                                .clone()
                                .unwrap_or_else(|| adapter.display_name().to_string());
                            start_event = Some(model);
                        }

                        let tool_call_entry = ToolUseData {
                            tool_call_id: canonical_id.clone(),
                            name: request.tool_name.clone(),
                            arguments: public_acp_tool_arguments(&request.args),
                            content_offset: Some(
                                u32::try_from(state.active_stream_text.chars().count())
                                    .unwrap_or(u32::MAX),
                            ),
                        };
                        let already_present = state
                            .active_stream_tool_calls
                            .iter()
                            .any(|call| call.tool_call_id == canonical_id);
                        if !already_present {
                            state.active_stream_tool_calls.push(tool_call_entry.clone());
                            declaration =
                                Some((tool_call_entry, canonical_id.clone(), tool_type));
                        }
                    }
                    if let Some(model) = start_event {
                        emitter.typing_status_changed(true);
                        state.active_response = Some(emitter.stream_start(Some(&model)));
                    }

                    // Declare the call on the response that is still open rather than
                    // ending that response to declare it. Kiro delivers every call of a
                    // parallel batch before the first result, so ending here would give
                    // each one its own chat message; declaring keeps the card immediate,
                    // which waiting for the result would not — Kiro sends no in-progress
                    // update, only the completion.
                    if let Some((declaration, canonical_id, tool_type)) = declaration
                        && let Some(response) = state.active_response.as_ref()
                    {
                        let is_question = tool_type.get("kind").and_then(Value::as_str)
                            == Some("AskUserQuestion");
                        let antigravity_elicitation = is_question
                            && adapter.backend_kind() == protocol::BackendKind::Antigravity;
                        emitter.declare_streaming_tools(response, vec![declaration]);
                        if !defer_request_until_completion && !antigravity_elicitation {
                            emitter.tool_request(&canonical_id, kiro_tool_request_type(tool_type));
                            if let Some(context) = state.active_tool_contexts.get_mut(&canonical_id)
                            {
                                context.request_emitted = true;
                            }
                            if is_question && !state.pending_questions.contains(&canonical_id) {
                                state.pending_questions.push(canonical_id);
                            }
                        }
                    }
                }
            })
            .await;
        if parse_tool_call_completion(params, None).is_some() {
            self.handle_tool_call_update(params).await;
        }
    }

    async fn handle_tool_call_update(&self, params: &Value) {
        if self.state.with(|state| state.replaying_history).await {
            self.handle_replay_tool_call_update(params).await;
            return;
        }

        let raw_tool_call_id =
            extract_kiro_tool_call_id(params).map(|raw| normalize_tool_call_id_fragment(&raw));
        let message_id = extract_kiro_message_id(params);

        let (resolved_tool_call_id, fallback_name) = {
            self.state
                .with({
                    let raw_tool_call_id = raw_tool_call_id.clone();
                    let message_id = message_id.clone();
                    move |state| {
                        let resolved_id = resolve_tool_call_id_alias(
                            state,
                            raw_tool_call_id.as_deref(),
                            message_id.as_deref(),
                        );
                        let fallback_name = resolved_id
                            .as_ref()
                            .and_then(|id| state.active_tool_contexts.get(id))
                            .map(|ctx| ctx.tool_name.clone());
                        (resolved_id, fallback_name)
                    }
                })
                .await
        };

        let Some(resolved_tool_call_id) = resolved_tool_call_id else {
            return;
        };
        if self
            .state
            .with({
                let tool_call_id = resolved_tool_call_id.clone();
                move |state| state.completed_tool_call_ids.contains(&tool_call_id)
            })
            .await
        {
            return;
        }
        let Some(mut completion) = parse_tool_call_completion(params, fallback_name) else {
            return;
        };
        completion.tool_call_id = resolved_tool_call_id;

        let enrich_mcp = if matches!(
            self.adapter.backend_kind(),
            protocol::BackendKind::Opencode | protocol::BackendKind::Antigravity
        ) {
            self.state
                .with({
                    let tool_call_id = completion.tool_call_id.clone();
                    move |state| {
                        state
                            .active_tool_contexts
                            .get(&tool_call_id)
                            .is_some_and(|context| context.is_mcp_tool)
                    }
                })
                .await
        } else {
            false
        };
        if enrich_mcp {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| {
                        (
                            state
                                .replay_session_id
                                .clone()
                                .unwrap_or_else(|| state.session_id.clone()),
                            state.workspace_root.clone(),
                        )
                    })
                    .await
            };
            let enriched = if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
                tokio::select! {
                    result = self.adapter.result_for_tool_completion(
                        &session_id,
                        &workspace_root,
                        &completion.tool_call_id,
                    ) => result,
                    _ = self.wait_until_antigravity_cancelled_or_closed() => return,
                }
            } else {
                self.adapter
                    .result_for_tool_completion(
                        &session_id,
                        &workspace_root,
                        &completion.tool_call_id,
                    )
                    .await
            };
            match enriched {
                Ok(Some(result)) => completion.tool_result = result,
                Ok(None) => {}
                Err(error) => {
                    self.emitter.backend_error(&error);
                    completion.success = false;
                    completion.error = Some(error);
                }
            }
        }

        // The first result ends the response that issued the calls. Every call
        // of a batch has arrived by now, so the closing `StreamEnd` carries all
        // of them and the client can tell they came from one response.
        if self.adapter.backend_kind() == protocol::BackendKind::Grok {
            self.flush_pending_grok_response_end().await;
        } else if self.adapter.backend_kind() == protocol::BackendKind::Opencode {
            let (session_id, workspace_root) = {
                self.state
                    .with(move |state| (state.session_id.clone(), state.workspace_root.clone()))
                    .await
            };
            let usage = self
                .adapter
                .usage_for_tool_completion(&session_id, &workspace_root, &completion.tool_call_id)
                .await;
            self.state
                .with(move |state| state.opencode_pending_response_usage = usage)
                .await;
        } else if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            // Keep the active response open across tool completions from the
            // same PLANNER_RESPONSE so parallel tools stay on one ChatMessage.
        } else {
            self.finalize_active_stream_if_any(None, false).await;
        }

        let backfill_after_path = {
            self.state
                .with({
                    let completion = completion.clone();
                    move |state| {
                        if !completion.success {
                            None
                        } else if let Some(context) =
                            state.active_tool_contexts.get(&completion.tool_call_id)
                        {
                            let kind = context
                                .tool_type
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if kind != "ModifyFile" {
                                None
                            } else {
                                let file_path = context
                                    .tool_type
                                    .get("file_path")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let before = context
                                    .tool_type
                                    .get("before")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let after = context
                                    .tool_type
                                    .get("after")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if file_path.is_empty()
                                    || !has_visible_text(before)
                                    || has_visible_text(after)
                                {
                                    None
                                } else {
                                    let resolved =
                                        resolve_tool_file_path(file_path, &state.workspace_root);
                                    if resolved.is_empty() {
                                        None
                                    } else {
                                        Some(resolved)
                                    }
                                }
                            }
                        } else {
                            None
                        }
                    }
                })
                .await
        };

        let backfilled_after_contents =
            if let Some(path) = backfill_after_path.filter(|path| Path::new(path).exists()) {
                tokio::fs::read_to_string(&path)
                    .await
                    .ok()
                    .filter(|contents| has_visible_text(contents))
            } else {
                None
            };

        let (parent_session_id, workspace_root, native_tool_name) = {
            self.state
                .with({
                    let completion = completion.clone();
                    move |state| {
                        let name = state
                            .active_tool_contexts
                            .get(&completion.tool_call_id)
                            .map(|context| context.tool_name.clone())
                            .unwrap_or_else(|| completion.tool_name.clone());
                        (state.session_id.clone(), state.workspace_root.clone(), name)
                    }
                })
                .await
        };
        eprintln!(
            "TYDE ACP NATIVE CHILD LOOKUP id_present={} declared_present={} title_present={}",
            !completion.tool_call_id.is_empty(),
            !native_tool_name.is_empty(),
            !completion.tool_name.is_empty()
        );
        if let Some((session_id, name)) = self
            .adapter
            .native_child_session(&completion, &native_tool_name)
        {
            self.register_native_child(session_id, name, &completion.tool_call_id)
                .await;
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity
            && native_tool_name == "invoke_subagent"
        {
            let storage_root = self.adapter.storage_root().map(Path::to_path_buf);
            let descriptor = tokio::select! {
                result = crate::backend::antigravity::antigravity_native_child_descriptor(
                    storage_root.as_deref(),
                    &parent_session_id,
                    &completion.tool_call_id,
                ) => Some(result),
                _ = self.wait_until_antigravity_cancelled_or_closed() => None,
            };
            match descriptor {
                Some(Ok(Some((child_session_id, child_name)))) => {
                    self.state
                        .with(|state| {
                            state.antigravity_turn_spawned_children =
                                state.antigravity_turn_spawned_children.saturating_add(1);
                        })
                        .await;
                    let emitter = self
                        .state
                        .with(|state| state.capacity.emitter.clone())
                        .await;
                    if let Some(subagent_emitter) = emitter
                        && self
                            .state
                            .with({
                                let session_id = child_session_id.0.clone();
                                move |state| state.native_child_sessions.insert(session_id)
                            })
                            .await
                    {
                        match subagent_emitter
                            .on_subagent_spawned(
                                completion.tool_call_id.clone(),
                                child_name.clone(),
                                String::new(),
                                "native".to_owned(),
                                Some(child_session_id.clone()),
                            )
                            .await
                        {
                            Ok(handle) => {
                                let tool_call_id = completion.tool_call_id.clone();
                                let progress_tool_call_id = tool_call_id.clone();
                                let progress_agent_id = handle.agent_id.clone();
                                let progress_agent_name = child_name.clone();
                                let make_progress = move |status, completed, tool_calls| {
                                    protocol::ToolProgressData {
                                        tool_call_id: progress_tool_call_id.clone(),
                                        execution_mode: protocol::ToolExecutionMode::Foreground,
                                        cancellable: false,
                                        update: protocol::ToolProgressUpdate::SubAgent(
                                            protocol::SubAgentProgress {
                                                backend_kind: None,
                                                agent_id: progress_agent_id.clone(),
                                                agent_name: progress_agent_name.clone(),
                                                last_tool_name: None,
                                                tool_calls,
                                                completed,
                                                status,
                                            },
                                        ),
                                    }
                                };
                                self.emitter.tool_progress(&make_progress(
                                    protocol::SubAgentProgressStatus::Running,
                                    false,
                                    0,
                                ));
                                let relay_emitter = Arc::clone(&self.emitter);
                                let relay_state = self.state.clone();
                                let relay_shutting_down = Arc::clone(&self.shutting_down);
                                let relay_closed = Arc::clone(&self.closed);
                                let relay_wake = Arc::clone(&self.antigravity_continuation_wake);
                                self.state
                                    .with(move |state| {
                                        state.antigravity_active_child_relays =
                                            state.antigravity_active_child_relays.saturating_add(1);
                                        state.native_relay_tasks.spawn(async move {
                                            let outcome = tokio::select! {
                                                result = crate::backend::antigravity::antigravity_wait_native_child_events(
                                                    storage_root.as_deref(),
                                                    &child_session_id,
                                                ) => Some(result),
                                                _ = KiroInner::wait_until_antigravity_stopped(
                                                    &relay_shutting_down,
                                                    &relay_closed,
                                                    &relay_state,
                                                    &relay_wake,
                                                ) => None,
                                            };
                                            match outcome {
                                                Some(Ok(events)) => {
                                                    eprintln!(
                                                        "TYDE ACP NATIVE CHILD tool_present={} agent_present={} events={}",
                                                        !tool_call_id.is_empty(),
                                                        !handle.agent_id.0.is_empty(),
                                                        events.len()
                                                    );
                                                    let tool_calls = events
                                                        .iter()
                                                        .filter(|event| {
                                                            matches!(
                                                                event,
                                                                protocol::ChatEvent::ToolRequest(_)
                                                            )
                                                        })
                                                        .count()
                                                        as u64;
                                                    for event in events {
                                                        let _ = handle.event_tx.send(event);
                                                    }
                                                    relay_emitter.tool_progress(&make_progress(
                                                        protocol::SubAgentProgressStatus::Completed,
                                                        true,
                                                        tool_calls,
                                                    ));
                                                }
                                                Some(Err(error)) => {
                                                    relay_emitter.backend_error(&error);
                                                    relay_emitter.tool_progress(&make_progress(
                                                        protocol::SubAgentProgressStatus::Failed,
                                                        true,
                                                        0,
                                                    ));
                                                }
                                                None => {
                                                    relay_emitter.tool_progress(&make_progress(
                                                        protocol::SubAgentProgressStatus::Stopped,
                                                        true,
                                                        0,
                                                    ));
                                                }
                                            }
                                            relay_state
                                                .with(|state| {
                                                    state.antigravity_active_child_relays = state
                                                        .antigravity_active_child_relays
                                                        .saturating_sub(1);
                                                })
                                                .await;
                                            relay_wake.notify_waiters();
                                        });
                                    })
                                    .await;
                            }
                            Err(error) => self.emitter.backend_error(&error),
                        }
                    }
                }
                Some(Ok(None)) | None => {}
                Some(Err(error)) => self.emitter.backend_error(&error),
            }
        } else {
            match self
                .adapter
                .native_child_transcript(
                    &parent_session_id,
                    &workspace_root,
                    &completion.tool_call_id,
                    &native_tool_name,
                )
                .await
            {
                Ok(Some(child)) => {
                    let emitter = self
                        .state
                        .with(|state| state.capacity.emitter.clone())
                        .await;
                    if let Some(emitter) = emitter
                        && self
                            .state
                            .with({
                                let session_id = child.session_id.0.clone();
                                move |state| state.native_child_sessions.insert(session_id)
                            })
                            .await
                    {
                        match emitter
                            .on_subagent_spawned(
                                completion.tool_call_id.clone(),
                                child.name.clone(),
                                String::new(),
                                "native".to_owned(),
                                Some(child.session_id),
                            )
                            .await
                        {
                            Ok(handle) => {
                                eprintln!(
                                    "TYDE ACP NATIVE CHILD tool_present={} agent_present={} events={}",
                                    !completion.tool_call_id.is_empty(),
                                    !handle.agent_id.0.is_empty(),
                                    child.events.len()
                                );
                                let progress = |completed| protocol::ToolProgressData {
                                    tool_call_id: completion.tool_call_id.clone(),
                                    execution_mode: protocol::ToolExecutionMode::Foreground,
                                    cancellable: false,
                                    update: protocol::ToolProgressUpdate::SubAgent(
                                        protocol::SubAgentProgress {
                                            backend_kind: None,
                                            agent_id: handle.agent_id.clone(),
                                            agent_name: child.name.clone(),
                                            last_tool_name: None,
                                            tool_calls: child
                                                .events
                                                .iter()
                                                .filter(|event| {
                                                    matches!(
                                                        event,
                                                        protocol::ChatEvent::ToolRequest(_)
                                                    )
                                                })
                                                .count()
                                                as u64,
                                            completed,
                                            status: if completed {
                                                protocol::SubAgentProgressStatus::Completed
                                            } else {
                                                protocol::SubAgentProgressStatus::Running
                                            },
                                        },
                                    ),
                                };
                                self.emitter.tool_progress(&progress(false));
                                for event in &child.events {
                                    let _ = handle.event_tx.send(event.clone());
                                }
                                self.emitter.tool_progress(&progress(true));
                            }
                            Err(error) => self.emitter.backend_error(&error),
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => self.emitter.backend_error(&error),
            }
        }

        let (emit_request_now, emit_completion_now) = {
            match self
                .state
                .with({
                    let mut completion = completion.clone();
                    let backfilled_after_contents = backfilled_after_contents.clone();
                    let raw_tool_call_id = raw_tool_call_id.clone();
                    let message_id = message_id.clone();
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        std::ops::ControlFlow::Continue({
                            let mut emit_request_now: Option<(String, Value)> = None;
                            let mut emit_completion_now: Option<(String, PendingToolCompletion)> =
                                None;
                            let defer_opencode_completion = adapter.backend_kind()
                                == protocol::BackendKind::Opencode
                                && state.active_response.is_some();
                            if let Some(context) =
                                state.active_tool_contexts.get_mut(&completion.tool_call_id)
                            {
                                if let Some(refined) =
                                    adapter.refine_tool_request(&completion, &context.tool_type)
                                {
                                    context.tool_type = refined;
                                }
                                if let Some(after_contents) = backfilled_after_contents.clone() {
                                    let current_after = context
                                        .tool_type
                                        .get("after")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    if current_after != after_contents
                                        && let Some(obj) = context.tool_type.as_object_mut()
                                    {
                                        obj.insert(
                                            "after".to_string(),
                                            Value::String(after_contents),
                                        );
                                    }
                                }

                                if completion.tool_name == "tool" {
                                    completion.tool_name = context.tool_name.clone();
                                }
                                completion.is_mcp_tool = context.is_mcp_tool;
                                let task_update =
                                    adapter.map_task_update(&completion, Some(&context.tool_type));
                                let tool_result =
                                    adapter.map_tool_result(&completion, Some(&context.tool_type));
                                let (success, error) = normalize_mapped_tool_outcome(
                                    &completion.tool_call_id,
                                    &completion.tool_name,
                                    &tool_result,
                                    completion.success,
                                    completion.error.clone(),
                                );
                                let pending = PendingToolCompletion {
                                    tool_result,
                                    success,
                                    error,
                                    task_update,
                                };
                                if context.defer_request_until_completion
                                    && !context.request_emitted
                                {
                                    context.request_emitted = true;
                                    emit_request_now = Some((
                                        completion.tool_call_id.clone(),
                                        context.tool_type.clone(),
                                    ));
                                }
                                if context.request_emitted && !defer_opencode_completion {
                                    emit_completion_now =
                                        Some((completion.tool_call_id.clone(), pending));
                                } else {
                                    context.pending_completion = Some(pending);
                                }
                            } else {
                                return std::ops::ControlFlow::Break(());
                            }

                            if emit_completion_now.is_some() {
                                state.active_tool_contexts.remove(&completion.tool_call_id);
                                state
                                    .pending_questions
                                    .retain(|id| id != &completion.tool_call_id);
                                state
                                    .pending_antigravity_questions
                                    .remove(&completion.tool_call_id);
                                state
                                    .completed_tool_call_ids
                                    .insert(completion.tool_call_id.clone());
                                remove_tool_call_aliases(
                                    &mut state.tool_call_aliases,
                                    &completion.tool_call_id,
                                    raw_tool_call_id.as_deref(),
                                    message_id.as_deref(),
                                );
                            }
                            (emit_request_now, emit_completion_now)
                        })
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        };

        if let Some((tool_call_id, tool_type)) = emit_request_now {
            self.emitter
                .tool_request(&tool_call_id, kiro_tool_request_type(tool_type));
        }
        if let Some((tool_call_id, completion)) = emit_completion_now {
            self.emitter.tool_completed(
                &tool_call_id,
                kiro_tool_execution_outcome(
                    completion.tool_result,
                    completion.success,
                    completion.error,
                ),
            );
            if let Some(tasks) = completion.task_update {
                self.emitter.task_update(&tasks);
            }
        }
        let pending_turn_end = {
            self.state
                .with({
                    move |state| {
                        if state.active_tool_contexts.is_empty() {
                            state.grok_pending_turn_end.take()
                        } else {
                            None
                        }
                    }
                })
                .await
        };
        if let Some(update) = pending_turn_end {
            self.finalize_grok_turn_end(&update).await;
        }
        if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
            self.antigravity_continuation_wake.notify_waiters();
        }
    }

    fn handle_plan_update(&self, params: &Value) {
        let title = params
            .get("title")
            .or_else(|| params.get("summary"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("Plan")
            .to_string();

        let entries = params
            .get("entries")
            .or_else(|| params.get("tasks"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let tasks = entries
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let description = step
                    .get("title")
                    .or_else(|| step.get("description"))
                    .or_else(|| step.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("step")
                    .to_string();
                let status = kiro_plan_status_to_task_status(
                    step.get("status").and_then(Value::as_str).unwrap_or(""),
                );

                protocol::Task {
                    id: index as u64 + 1,
                    description,
                    status,
                }
            })
            .collect::<Vec<_>>();

        self.emitter
            .task_update(&protocol::TaskList { title, tasks });
    }

    async fn handle_error_notification(&self, params: &Value) {
        let message = params
            .get("message")
            .or_else(|| params.get("error").and_then(|v| v.get("message")))
            .and_then(Value::as_str)
            .unwrap_or("Agent error")
            .to_string();

        if self.state.with(|state| state.replaying_history).await {
            self.set_replay_error(format!(
                "{} session replay failed: {message}",
                self.adapter.display_name()
            ))
            .await;
            return;
        }

        {
            match self
                .state
                .with({
                    move |state| {
                        if state.provider_turn_quarantined {
                            return std::ops::ControlFlow::Break(());
                        }
                        state.provider_turn_quarantined = true;
                        std::ops::ControlFlow::Continue(())
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        }

        self.abort_active_turn(&message).await;
        self.emitter.backend_error(&message);
    }

    async fn emit_replay_message(
        &self,
        replay: Option<(KiroReplayMessageIdentity, String, String)>,
    ) {
        let Some((identity, text, reasoning)) = replay else {
            return;
        };
        let text = text.trim().to_string();
        let reasoning = reasoning.trim().to_string();
        self.emit_replay_assistant_message(identity, text, reasoning, Vec::new(), false)
            .await;
    }

    async fn emit_replay_assistant_message(
        &self,
        identity: KiroReplayMessageIdentity,
        text: String,
        reasoning: String,
        tool_calls: Vec<ToolUseData>,
        allow_empty: bool,
    ) {
        if text.is_empty() && reasoning.is_empty() && !allow_empty {
            return;
        }

        let model = {
            self.state
                .with(|state| state.model.clone())
                .await
                .unwrap_or_else(|| self.adapter.display_name().to_string())
        };
        self.emitter.replay_assistant_message(
            crate::backend::turn_emitter::AssistantMessagePayload {
                message_id: identity.message_id,
                content: text,
                reasoning: (!reasoning.is_empty()).then_some(ReasoningData {
                    text: reasoning,
                    tokens: None,
                    signature: None,
                    blob: None,
                }),
                tool_calls,
                model_info: Some(ModelInfo { model }),
                token_usage: None,
                context_breakdown: None,
                images: Vec::new(),
            },
        );
        self.state
            .with({
                move |state| {
                    state.replay_assistant_message_emitted_since_user = true;
                }
            })
            .await
    }

    async fn flush_replay_assistant_message(&self) {
        let replay = {
            self.state
                .with({
                    move |state| {
                        state.replay_assistant_identity.take().map(|identity| {
                            (
                                identity,
                                std::mem::take(&mut state.replay_assistant_text),
                                std::mem::take(&mut state.replay_assistant_reasoning),
                            )
                        })
                    }
                })
                .await
        };
        self.emit_replay_message(replay).await;
    }

    async fn handle_grok_response_end(&self, update: &Value) {
        self.flush_pending_grok_response_end().await;
        self.state
            .with({
                let update = update.clone();
                move |state| state.grok_pending_response_end = Some(update)
            })
            .await;
    }

    async fn flush_pending_grok_response_end(&self) {
        let Some(update) = self
            .state
            .with(|state| state.grok_pending_response_end.take())
            .await
        else {
            return;
        };
        let request_usage = normalize_token_usage(Some(&update))
            .and_then(|value| serde_json::from_value::<TokenUsage>(value).ok())
            .map(grok_request_usage_with_cache);
        let (current_context_usage, context_breakdown) = request_usage
            .as_ref()
            .map(|usage| grok_context_telemetry(&update, usage))
            .unwrap_or((None, None));
        let message_id = self
            .finalize_active_stream_if_any(Some(update.clone()), false)
            .await;

        self.state
            .with({
                let message_id = message_id.clone();
                let request_usage = request_usage.clone();
                let current_context_usage = current_context_usage.clone();
                let context_breakdown = context_breakdown.clone();
                move |state| {
                    state.grok_last_message_id = message_id;
                    if let Some(usage) = request_usage {
                        state.grok_request_usages.push(GrokRequestUsage {
                            usage,
                            current_context_usage,
                            context_breakdown,
                        });
                    }
                }
            })
            .await
    }

    async fn handle_grok_turn_end(&self, update: &Value) {
        self.flush_pending_grok_response_end().await;
        if !self
            .state
            .with(|state| state.active_tool_contexts.is_empty())
            .await
        {
            self.state
                .with({
                    let update = update.clone();
                    move |state| state.grok_pending_turn_end = Some(update)
                })
                .await;
            return;
        }
        self.finalize_grok_turn_end(update).await;
    }

    async fn finalize_grok_turn_end(&self, update: &Value) {
        let turn = normalize_token_usage(Some(update))
            .and_then(|value| serde_json::from_value::<TokenUsage>(value).ok());
        let cumulative = update
            .get("_tydeSessionUsage")
            .and_then(find_usage_object)
            .and_then(|value| normalize_token_usage(Some(value)))
            .and_then(|value| serde_json::from_value::<TokenUsage>(value).ok());

        let (turn_id, requests, last_message_id, model) = {
            self.state
                .with({
                    move |state| {
                        let turn_id = ModelTurnId(format!(
                            "{}:{}",
                            state.session_id, state.grok_turn_sequence
                        ));
                        if state.native_child {
                            state.grok_turn_sequence = state.grok_turn_sequence.saturating_add(1);
                            state.native_child_turn_completed = true;
                        }
                        (
                            turn_id,
                            std::mem::take(&mut state.grok_request_usages),
                            state.grok_last_message_id.take(),
                            state.model.clone().unwrap_or_else(|| "grok".to_owned()),
                        )
                    }
                })
                .await
        };

        if let Some(turn) = turn.as_ref() {
            let cumulative = cumulative.clone().unwrap_or_else(|| turn.clone());
            for (sequence, request) in requests.iter().enumerate() {
                self.emitter
                    .model_request_token_usage(&ModelRequestTokenUsage {
                        request_id: ModelRequestId {
                            turn_id: turn_id.clone(),
                            sequence: u32::try_from(sequence + 1).unwrap_or(u32::MAX),
                        },
                        request: request.usage.clone(),
                        turn: turn.clone(),
                        cumulative: cumulative.clone(),
                        model_context_window: request.current_context_usage.as_ref().and_then(
                            |usage| usage.known().map(|(_, context_window)| context_window),
                        ),
                        current_context_usage: request.current_context_usage.clone(),
                        estimated_context_breakdown: request.context_breakdown.clone(),
                    });
            }

            if let Some(message_id) = last_message_id {
                let request = requests.last().map(|request| request.usage.clone());
                self.emitter
                    .message_metadata_updated(MessageMetadataUpdateData {
                        message_id,
                        model_info: Some(ModelInfo { model }),
                        token_usage: Some(MessageTokenUsage {
                            session_meter: None,
                            request: request.map_or(
                                TokenUsageScope::Unavailable {
                                    reason: TokenUsageUnavailableReason::BackendDidNotReport,
                                },
                                |usage| TokenUsageScope::Known {
                                    usage: Box::new(usage),
                                },
                            ),
                            turn: TokenUsageScope::Known {
                                usage: Box::new(turn.clone()),
                            },
                            cumulative: TokenUsageScope::Known {
                                usage: Box::new(cumulative),
                            },
                        }),
                        context_breakdown: requests
                            .last()
                            .and_then(|request| request.context_breakdown.clone()),
                    });
            }
        }
        self.emitter.typing_status_changed(false);
        self.relocation_wake.send_replace(());
    }

    async fn record_opencode_request(
        &self,
        raw: Option<&Value>,
        message_id: Option<ChatMessageId>,
    ) {
        let Some(usage) = self
            .adapter
            .map_usage(raw)
            .and_then(|usage| usage.request.known_usage().cloned())
        else {
            return;
        };
        self.state
            .with({
                let usage = usage.clone();
                let message_id = message_id.clone();
                let emitter = Arc::clone(&self.emitter);
                move |state| {
                    state
                        .opencode_request_usages
                        .push((usage.clone(), message_id));
                    let mut turn = TokenUsage::default();
                    for (request, _) in &state.opencode_request_usages {
                        add_token_usage(&mut turn, request);
                    }
                    add_token_usage(&mut state.opencode_cumulative_usage, &usage);
                    let model = state.model.as_deref().unwrap_or("opencode");
                    let current_context_usage = state
                        .opencode_current_context_usage
                        .as_ref()
                        .and_then(|context| context.known())
                        .and_then(|(_, context_window)| {
                            let input_tokens = usage
                                .input_tokens
                                .saturating_add(usage.cached_prompt_tokens.unwrap_or(0))
                                .saturating_add(usage.cache_creation_input_tokens.unwrap_or(0));
                            (input_tokens > 0 && input_tokens <= context_window).then_some(
                                CurrentContextUsage::Known {
                                    input_tokens,
                                    context_window,
                                },
                            )
                        });
                    let request_id = ModelRequestId {
                        turn_id: ModelTurnId(format!(
                            "{}:{}",
                            state.session_id, state.opencode_turn_sequence
                        )),
                        sequence: u32::try_from(state.opencode_request_usages.len())
                            .unwrap_or(u32::MAX),
                    };
                    tracing::debug!(
                        model,
                        request_sequence = request_id.sequence,
                        request = ?usage,
                        ?current_context_usage,
                        "OpenCode request context usage diagnostic"
                    );
                    emitter.model_request_token_usage(&ModelRequestTokenUsage {
                        request_id,
                        request: usage,
                        turn,
                        cumulative: state.opencode_cumulative_usage.clone(),
                        model_context_window: current_context_usage
                            .as_ref()
                            .and_then(|usage| usage.known().map(|(_, window)| window)),
                        current_context_usage,
                        estimated_context_breakdown: None,
                    });
                }
            })
            .await
    }

    async fn transition_opencode_provider_message(&self, provider_message_id: Option<String>) {
        if self.adapter.backend_kind() != protocol::BackendKind::Opencode {
            return;
        }
        let Some(provider_message_id) = provider_message_id else {
            return;
        };
        let usage = {
            match self
                .state
                .with({
                    let provider_message_id = provider_message_id.clone();
                    move |state| {
                        std::ops::ControlFlow::Continue({
                            match state.opencode_active_provider_message_id.as_deref() {
                                None => {
                                    state.opencode_active_provider_message_id =
                                        Some(provider_message_id);
                                    return std::ops::ControlFlow::Break(());
                                }
                                Some(active) if active == provider_message_id => {
                                    return std::ops::ControlFlow::Break(());
                                }
                                Some(_) => {
                                    state.opencode_active_provider_message_id =
                                        Some(provider_message_id);
                                    state.opencode_pending_response_usage.take()
                                }
                            }
                        })
                    }
                })
                .await
            {
                std::ops::ControlFlow::Continue(value) => value,
                std::ops::ControlFlow::Break(value) => return value,
            }
        };
        let usage = self.dedupe_opencode_usage(usage).await;
        let message_id = self
            .finalize_active_stream_if_any(usage.clone(), false)
            .await;
        self.record_opencode_request(usage.as_ref(), message_id)
            .await;
    }

    async fn dedupe_opencode_usage(&self, raw: Option<Value>) -> Option<Value> {
        let raw = raw?;
        let Some(provider_message_id) = raw
            .get("_tyde_provider_message_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return Some(raw);
        };
        self.state
            .with(move |state| {
                state
                    .opencode_provider_request_ids
                    .insert(provider_message_id)
                    .then_some(raw)
            })
            .await
    }

    async fn finalize_opencode_turn(&self) {
        let (requests, turn, cumulative, model) = {
            self.state
                .with({
                    move |state| {
                        let requests = std::mem::take(&mut state.opencode_request_usages);
                        let mut turn = TokenUsage::default();
                        for (usage, _) in &requests {
                            add_token_usage(&mut turn, usage);
                        }
                        let cumulative = state.opencode_cumulative_usage.clone();
                        let model = state.model.clone().unwrap_or_else(|| "opencode".to_owned());
                        (requests, turn, cumulative, model)
                    }
                })
                .await
        };

        if let Some((request, Some(message_id))) = requests.last() {
            self.emitter
                .message_metadata_updated(MessageMetadataUpdateData {
                    message_id: message_id.clone(),
                    model_info: Some(ModelInfo { model }),
                    token_usage: Some(
                        MessageTokenUsage::request_and_turn_known(request.clone(), turn)
                            .with_cumulative(cumulative),
                    ),
                    context_breakdown: None,
                });
        }
        self.emitter.typing_status_changed(false);
    }

    async fn finalize_antigravity_response_before_new_content(&self) {
        if self.adapter.backend_kind() != protocol::BackendKind::Antigravity {
            return;
        }
        let (should_finalize, target_provider_id) = self
            .state
            .with(|state| {
                let finalize =
                    state.active_response.is_some() && !state.active_stream_tool_calls.is_empty();
                let provider_id = finalize
                    .then(|| state.antigravity_active_provider_message_id.take())
                    .flatten();
                (finalize, provider_id)
            })
            .await;
        if should_finalize {
            let message_id = self.finalize_active_stream_if_any(None, false).await;
            self.sync_antigravity_requests(message_id, target_provider_id, true, false)
                .await;
        }
    }

    async fn transition_antigravity_provider_message(&self, provider_message_id: Option<String>) {
        if self.adapter.backend_kind() != protocol::BackendKind::Antigravity {
            return;
        }
        let Some(provider_message_id) = provider_message_id else {
            return;
        };
        let (should_finalize, previous_provider_id, had_tool_calls) = self
            .state
            .with({
                let provider_message_id = provider_message_id.clone();
                move |state| match state.antigravity_active_provider_message_id.as_deref() {
                    None => {
                        state.antigravity_active_provider_message_id = Some(provider_message_id);
                        (false, None, false)
                    }
                    Some(active) if active == provider_message_id => (false, None, false),
                    Some(_) => {
                        let finalize = state.active_response.is_some();
                        let had_tools = !state.active_stream_tool_calls.is_empty();
                        let previous = finalize
                            .then(|| state.antigravity_active_provider_message_id.take())
                            .flatten();
                        (finalize, previous, had_tools)
                    }
                }
            })
            .await;
        if should_finalize {
            let message_id = self.finalize_active_stream_if_any(None, false).await;
            self.sync_antigravity_requests(message_id, previous_provider_id, had_tool_calls, false)
                .await;
        }
        self.state
            .with(move |state| {
                state.antigravity_active_provider_message_id = Some(provider_message_id);
            })
            .await;
    }

    async fn wait_for_antigravity_continuation(
        &self,
        mut required_system_messages: usize,
    ) -> Result<(), String> {
        let (session_id, baseline_system_messages, baseline_planner_responses) = self
            .state
            .with(|state| {
                (
                    state.session_id.clone(),
                    state.antigravity_turn_baseline_system_messages,
                    state.antigravity_turn_baseline_planner_responses,
                )
            })
            .await;
        let storage_root = self.adapter.storage_root();
        loop {
            if self.shutting_down.load(Ordering::Acquire)
                || self.closed.load(Ordering::Acquire)
                || self.state.with(|state| state.cancelled).await
            {
                return Ok(());
            }
            let spawned_children = self
                .state
                .with(|state| state.antigravity_turn_spawned_children)
                .await;
            required_system_messages = required_system_messages
                .max(baseline_system_messages.saturating_add(spawned_children));
            let settled = tokio::select! {
                result = crate::backend::antigravity::watch_antigravity_continuation_settled(
                    storage_root,
                    &session_id,
                    required_system_messages,
                    baseline_planner_responses,
                ) => result,
                _ = self.wait_until_antigravity_cancelled_or_closed() => return Ok(()),
            };
            let settled = match settled {
                Ok(settled) => settled,
                Err(error) => {
                    self.abort_active_turn(&error).await;
                    self.emitter.backend_error(&error);
                    return Err(error);
                }
            };
            if let Err(err) = self.bridge.sync_inbound().await {
                let message = format!(
                    "{} response stream failed: {err}",
                    self.adapter.display_name()
                );
                if !self.shutting_down.load(Ordering::Acquire) {
                    self.abort_active_turn(&message).await;
                    self.emitter.backend_error(&message);
                }
                return Err(message);
            }
            if self.shutting_down.load(Ordering::Acquire)
                || self.closed.load(Ordering::Acquire)
                || self.state.with(|state| state.cancelled).await
            {
                return Ok(());
            }
            let (updated_spawned, active_child_relays) = self
                .state
                .with(|state| {
                    (
                        state.antigravity_turn_spawned_children,
                        state.antigravity_active_child_relays,
                    )
                })
                .await;
            let updated_target = baseline_system_messages.saturating_add(updated_spawned);
            if updated_target > required_system_messages {
                required_system_messages = updated_target;
                continue;
            }
            if !self.emitter.open_foreground_tool_ids().is_empty() {
                let notified = self.antigravity_continuation_wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.shutting_down.load(Ordering::Acquire)
                    && !self.closed.load(Ordering::Acquire)
                    && !self.state.with(|state| state.cancelled).await
                    && !self.emitter.open_foreground_tool_ids().is_empty()
                {
                    notified.await;
                }
                continue;
            }
            if active_child_relays > 0 {
                let notified = self.antigravity_continuation_wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let still_waiting = !self.shutting_down.load(Ordering::Acquire)
                    && !self.closed.load(Ordering::Acquire)
                    && self
                        .state
                        .with(|state| !state.cancelled && state.antigravity_active_child_relays > 0)
                        .await;
                if still_waiting {
                    notified.await;
                }
                continue;
            }
            let received_text_non_ws = self
                .state
                .with(|state| state.antigravity_turn_received_text_non_ws)
                .await;
            if received_text_non_ws < settled.expected_turn_text_non_ws {
                let notified = self.antigravity_continuation_wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let expected_turn_text_non_ws = settled.expected_turn_text_non_ws;
                let still_waiting = !self.shutting_down.load(Ordering::Acquire)
                    && !self.closed.load(Ordering::Acquire)
                    && self
                        .state
                        .with(move |state| {
                            !state.cancelled
                                && state.antigravity_turn_received_text_non_ws
                                    < expected_turn_text_non_ws
                        })
                        .await;
                if still_waiting {
                    notified.await;
                }
                continue;
            }
            let (target_provider_id, had_tool_calls) = self
                .state
                .with(|state| {
                    (
                        state.antigravity_active_provider_message_id.take(),
                        !state.active_stream_tool_calls.is_empty(),
                    )
                })
                .await;
            let message_id = self.finalize_active_stream_if_any(None, false).await;
            self.sync_antigravity_requests(message_id, target_provider_id, had_tool_calls, true)
                .await;
            self.emitter.typing_status_changed(false);
            return Ok(());
        }
    }

    async fn wait_until_antigravity_cancelled_or_closed(&self) {
        Self::wait_until_antigravity_stopped(
            &self.shutting_down,
            &self.closed,
            &self.state,
            &self.antigravity_continuation_wake,
        )
        .await;
    }

    async fn wait_until_antigravity_stopped(
        shutting_down: &AtomicBool,
        closed: &AtomicBool,
        state: &KiroStateActor,
        wake: &tokio::sync::Notify,
    ) {
        loop {
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if shutting_down.load(Ordering::Acquire)
                || closed.load(Ordering::Acquire)
                || state.with(|state| state.cancelled).await
            {
                return;
            }
            notified.await;
        }
    }

    async fn sync_antigravity_requests(
        &self,
        message_id: Option<ChatMessageId>,
        target_provider_message_id: Option<String>,
        had_tool_calls: bool,
        is_turn_end: bool,
    ) {
        // A response that emitted tool calls must identify its provider message
        // ID via `provider_message_id_for_tool`. If that lookup failed (already
        // reported via `backend_error`), do not fall back to order-based waiting
        // or order-based usage attachment.
        let attach_message_id = if had_tool_calls && target_provider_message_id.is_none() {
            None
        } else {
            message_id
        };
        let (session_id, workspace_root, min_text_only_ordinal, wait) = self
            .state
            .with({
                let has_message = attach_message_id.is_some();
                let target_provider_message_id = target_provider_message_id.clone();
                move |state| {
                    let min_text_only_ordinal = state
                        .antigravity_active_response_start_terminal_responses
                        .saturating_add(1);
                    let wait = if !has_message {
                        None
                    } else if let Some(target_id) = target_provider_message_id {
                        (!state.antigravity_emitted_request_ids.contains(&target_id)).then_some(
                            super::adapter::AcpRequestUsageWait::ProviderMessageId(target_id),
                        )
                    } else {
                        let has_matching_text_only =
                            state.antigravity_turn_requests.iter().any(|record| {
                                !record.has_tool_calls
                                    && record.terminal_ordinal >= min_text_only_ordinal
                                    && !state
                                        .antigravity_attached_request_ids
                                        .contains(&record.provider_message_id)
                            });
                        (!has_matching_text_only).then_some(
                            super::adapter::AcpRequestUsageWait::TextOnlyAtOrAfter(
                                min_text_only_ordinal,
                            ),
                        )
                    };
                    (
                        state.session_id.clone(),
                        state.workspace_root.clone(),
                        min_text_only_ordinal,
                        wait,
                    )
                }
            })
            .await;
        let snapshot = tokio::select! {
            result = self.adapter.request_usages_for_session(
                &session_id,
                &workspace_root,
                wait,
            ) => match result {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.emitter.backend_error(&error);
                    return;
                }
            },
            _ = self.wait_until_antigravity_cancelled_or_closed() => return,
        };
        self.state
            .with({
                let emitter = Arc::clone(&self.emitter);
                let message_id = attach_message_id.clone();
                move |state| {
                    state.antigravity_seen_terminal_responses = state
                        .antigravity_seen_terminal_responses
                        .max(snapshot.terminal_responses);
                    let mut turn = TokenUsage::default();
                    for record in &state.antigravity_turn_requests {
                        add_token_usage(&mut turn, &record.usage);
                    }
                    let model_context_window = state
                        .antigravity_current_context_usage
                        .as_ref()
                        .and_then(|ctx| ctx.known().map(|(_, window)| window));
                    for record in snapshot.records {
                        if !state
                            .antigravity_emitted_request_ids
                            .insert(record.provider_message_id.clone())
                        {
                            continue;
                        }
                        let usage = record.usage.clone();
                        state.antigravity_turn_requests.push(record);
                        add_token_usage(&mut turn, &usage);
                        add_token_usage(&mut state.antigravity_cumulative_usage, &usage);
                        let current_context_usage = model_context_window
                            .filter(|&window| window >= usage.total_tokens)
                            .map(|context_window| CurrentContextUsage::Known {
                                input_tokens: usage.total_tokens,
                                context_window,
                            });
                        let Ok(sequence) = u32::try_from(state.antigravity_turn_requests.len())
                        else {
                            emitter.backend_error(
                                "Antigravity model request sequence exceeded u32 range",
                            );
                            break;
                        };
                        emitter.model_request_token_usage(&ModelRequestTokenUsage {
                            request_id: ModelRequestId {
                                turn_id: ModelTurnId(format!(
                                    "{}:{}",
                                    state.session_id, state.antigravity_turn_sequence
                                )),
                                sequence,
                            },
                            request: usage,
                            turn: turn.clone(),
                            cumulative: state.antigravity_cumulative_usage.clone(),
                            model_context_window,
                            current_context_usage,
                            estimated_context_breakdown: None,
                        });
                    }
                    if let Some(message_id) = message_id {
                        let matched = match target_provider_message_id.as_deref() {
                            Some(target_id) => state
                                .antigravity_turn_requests
                                .iter()
                                .find(|record| {
                                    record.provider_message_id == target_id
                                        && !state
                                            .antigravity_attached_request_ids
                                            .contains(&record.provider_message_id)
                                })
                                .map(|record| {
                                    (record.provider_message_id.clone(), record.usage.clone())
                                }),
                            None => state
                                .antigravity_turn_requests
                                .iter()
                                .find(|record| {
                                    !record.has_tool_calls
                                        && record.terminal_ordinal >= min_text_only_ordinal
                                        && !state
                                            .antigravity_attached_request_ids
                                            .contains(&record.provider_message_id)
                                })
                                .map(|record| {
                                    (record.provider_message_id.clone(), record.usage.clone())
                                }),
                        };
                        if let Some((provider_id, request_usage)) = matched {
                            state.antigravity_attached_request_ids.insert(provider_id);
                            let model_info = state.model.clone().map(|model| ModelInfo { model });
                            let token_usage = if is_turn_end {
                                MessageTokenUsage::request_and_turn_known(request_usage, turn)
                                    .with_cumulative(state.antigravity_cumulative_usage.clone())
                            } else {
                                MessageTokenUsage::request_known(request_usage)
                            };
                            emitter.message_metadata_updated(MessageMetadataUpdateData {
                                message_id,
                                model_info,
                                token_usage: Some(token_usage),
                                context_breakdown: None,
                            });
                        }
                    }
                }
            })
            .await;
    }

    async fn finalize_active_stream_if_any(
        &self,
        usage: Option<Value>,
        end_typing: bool,
    ) -> Option<ChatMessageId> {
        let active = {
            self.state
                .with({
                    move |state| {
                        state.antigravity_active_provider_message_id = None;
                        state.active_response.take().map(|response| {
                            (
                                response,
                                std::mem::take(&mut state.active_stream_text),
                                std::mem::take(&mut state.active_stream_tool_calls),
                            )
                        })
                    }
                })
                .await
        };

        if let Some((response, text, tool_calls)) = active {
            let message_id = response.message_id();
            self.emit_stream_end(response, text, usage, tool_calls, end_typing)
                .await;
            Some(message_id)
        } else if end_typing {
            self.emitter.typing_status_changed(false);
            None
        } else {
            None
        }
    }

    async fn clear_active_stream(&self, cancellation: Option<&str>) {
        let cancellation = cancellation.map(str::to_owned);
        let emitter = Arc::clone(&self.emitter);
        self.state
            .with({
                move |state| {
                    state.active_response = None;
                    state.active_stream_text.clear();
                    state.active_stream_tool_calls.clear();
                    state.active_tool_contexts.clear();
                    state.tool_call_aliases.clear();
                    state.pending_antigravity_questions.clear();
                    state.antigravity_active_provider_message_id = None;
                    if let Some(message) = cancellation {
                        emitter.operation_cancelled(&message);
                    }
                }
            })
            .await
    }

    async fn abort_active_turn(&self, message: &str) {
        self.fail_pending_grok_exit_plan_mode().await;
        self.clear_active_stream(Some(message)).await;
    }

    async fn handle_grok_exit_plan_mode(&self, rpc_id: Value, params: Value) {
        let raw_tool_call_id = params
            .get("toolCallId")
            .or_else(|| params.get("tool_call_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_tool_call_id_fragment);
        let Some(raw_tool_call_id) = raw_tool_call_id else {
            let _ = self
                .bridge
                .respond_error(rpc_id, -32_602, "x.ai/exit_plan_mode requires toolCallId")
                .await;
            return;
        };
        let plan = params
            .get("planContent")
            .or_else(|| params.get("plan_content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let tool_type = super::adapters::grok::exit_plan_mode_tool_type(plan, None);
        let previous = self
            .state
            .with(|state| state.pending_grok_exit_plan_mode.take())
            .await;
        if let Some(previous) = previous {
            let _ = self
                .bridge
                .respond(
                    previous.rpc_id,
                    super::adapters::grok::exit_plan_mode_ext_response(
                        ExitPlanModeDecision::Reject,
                        None,
                    ),
                )
                .await;
        }

        let (canonical_id, emit_request, interjected) = {
            self.state
                .with({
                    let raw_tool_call_id = raw_tool_call_id.clone();
                    let tool_type = tool_type.clone();
                    let rpc_id = rpc_id.clone();
                    move |state| {
                        let canonical_id =
                            resolve_tool_call_id_alias(state, Some(&raw_tool_call_id), None)
                                .unwrap_or_else(|| raw_tool_call_id.clone());
                        // After session/load Grok re-asks an approval its previous process
                        // left unanswered, outside any response and with no tool call
                        // announcing it.
                        let interjected = !state.active_tool_contexts.contains_key(&canonical_id)
                            && state.active_response.is_none();
                        let context = state
                            .active_tool_contexts
                            .entry(canonical_id.clone())
                            .or_insert_with(|| KiroToolContext {
                                tool_name: "exit_plan_mode".to_owned(),
                                tool_type: tool_type.clone(),
                                is_mcp_tool: false,
                                request_emitted: false,
                                defer_request_until_completion: true,
                                pending_completion: None,
                            });
                        context.tool_name = "exit_plan_mode".to_owned();
                        context.tool_type = tool_type.clone();
                        let emit_request = !context.request_emitted;
                        context.request_emitted = true;
                        state.pending_grok_exit_plan_mode = Some(PendingGrokExitPlanMode {
                            rpc_id,
                            tool_call_id: canonical_id.clone(),
                        });
                        (canonical_id, emit_request, interjected)
                    }
                })
                .await
        };

        self.flush_pending_grok_response_end().await;
        if interjected {
            tracing::info!(
                tool_call_id_present = !canonical_id.is_empty(),
                "Grok asked for plan approval without declaring the tool call"
            );
            self.emitter.typing_status_changed(true);
            self.emitter.interjected_plan_approval_request(
                &canonical_id,
                "exit_plan_mode",
                kiro_tool_request_type(tool_type),
            );
        } else if emit_request {
            self.emitter
                .tool_request(&canonical_id, kiro_tool_request_type(tool_type));
        }
        self.emitter.typing_status_changed(false);
    }

    async fn handle_antigravity_question(
        &self,
        origin: AcpRequestOrigin,
        rpc_id: Value,
        params: Value,
    ) {
        let parsed = super::adapters::antigravity::QuestionForm::parse(&params);
        let session_id = params["sessionId"].as_str().unwrap_or_default().to_owned();
        let raw_id = params["toolCallId"].as_str().map(str::to_owned);
        let result = match parsed {
            Ok(form) => {
                let emitter = Arc::clone(&self.emitter);
                let request = PendingAntigravityQuestion {
                    origin: origin.clone(),
                    rpc_id: rpc_id.clone(),
                    form,
                };
                self.state
                    .with(move |state| {
                        let id = resolve_tool_call_id_alias(state, raw_id.as_deref(), None);
                        let candidate = id
                            .as_ref()
                            .and_then(|id| state.active_tool_contexts.get_mut(id));
                        let (Some(id), Some(tool)) = (id, candidate) else {
                            return Err(
                                "Antigravity elicitation is not attached to an active tool"
                                    .to_owned(),
                            );
                        };
                        if session_id != state.session_id
                            || tool.tool_name != "ask_question"
                            || tool.tool_type["kind"] != "AskUserQuestion"
                            || tool.request_emitted
                        {
                            return Err(
                                "Antigravity elicitation does not match an unanswered question"
                                    .to_owned(),
                            );
                        }
                        let tool_type = ToolRequestType::AskUserQuestion {
                            questions: request.form.questions(),
                            mode: protocol::UserQuestionMode::Blocking,
                        };
                        tool.request_emitted = true;
                        tool.tool_type = serde_json::to_value(&tool_type)
                            .expect("serialize Antigravity question");
                        state
                            .pending_antigravity_questions
                            .insert(id.clone(), request);
                        emitter.tool_request(&id, tool_type);
                        Ok(())
                    })
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(reason = %error, "Rejected invalid Antigravity question elicitation");
            let _ = origin.respond_error(rpc_id, -32_602, &error).await;
        }
    }

    async fn answer_antigravity_question(
        &self,
        tool_call_id: String,
        answer: String,
        structured: Option<Vec<protocol::UserQuestionAnswer>>,
    ) -> Result<(), String> {
        let emitter = Arc::clone(&self.emitter);
        let response = self
            .state
            .with(move |state| {
                let response = state
                    .pending_antigravity_questions
                    .get(&tool_call_id)
                    .ok_or_else(|| {
                        "Antigravity received an answer for a question that is not waiting on one"
                            .to_owned()
                    })
                    .and_then(|request| request.form.answer(&answer, structured.as_deref()))
                    .map(|answer| {
                        let request = state
                            .pending_antigravity_questions
                            .remove(&tool_call_id)
                            .expect("checked pending form");
                        (request, answer)
                    });
                if let Err(error) = &response {
                    // The cancelled prompt may still be unwinding in agy after Tyde
                    // has settled the turn. Its lease does not own the stale answer.
                    let active = state.active_response.is_some()
                        || (!state.cancelled && state.prompt_admission.active.is_some());
                    if !active {
                        emitter.typing_status_changed(true);
                    }
                    emitter.backend_error(error);
                    if !active {
                        emitter.typing_status_changed(false);
                    }
                }
                response
            })
            .await;
        match response {
            Ok((request, answer)) => request.origin.respond(request.rpc_id, answer).await,
            Err(_) => Ok(()),
        }
    }

    async fn answer_pending_tool_response(
        self: &Arc<Self>,
        payload: SendMessagePayload,
    ) -> Result<(), String> {
        let Some(tool_response) = payload.tool_response else {
            return Err("ACP tool response was missing".to_owned());
        };
        if let SendMessageToolResponse::AskUserQuestion {
            tool_call_id,
            answer,
            structured_answers,
        } = tool_response
        {
            if self.adapter.backend_kind() == protocol::BackendKind::Antigravity {
                return self
                    .answer_antigravity_question(tool_call_id, answer, structured_answers)
                    .await;
            }
            let (held, turn_active) = self
                .state
                .with({
                    let tool_call_id = tool_call_id.clone();
                    move |state| {
                        let held = if let Some(pos) = state
                            .pending_questions
                            .iter()
                            .position(|id| id == &tool_call_id)
                        {
                            state.pending_questions.remove(pos);
                            state.active_tool_contexts.remove(&tool_call_id);
                            state.completed_tool_call_ids.insert(tool_call_id);
                            true
                        } else {
                            false
                        };
                        let active = state.prompt_admission.active.is_some()
                            || state.active_response.is_some();
                        (held, active)
                    }
                })
                .await;
            if !held {
                let message = format!(
                    "{} received an answer for a question that is not waiting on one",
                    self.adapter.display_name()
                );
                if !turn_active {
                    self.emitter.typing_status_changed(true);
                }
                self.emitter.backend_error(&message);
                if !turn_active {
                    self.emitter.typing_status_changed(false);
                }
                return Ok(());
            }
            self.emitter.tool_completed(
                &tool_call_id,
                ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::Other {
                        result: json!({ "answer": answer }),
                    },
                },
            );
            return self
                .send_prompt(
                    payload.origin,
                    payload.message,
                    crate::backend::protocol_images_to_attachments(payload.images),
                    false,
                )
                .await;
        }
        let SendMessageToolResponse::ExitPlanMode {
            tool_call_id,
            decision,
            feedback,
        } = tool_response
        else {
            return Err(
                "this ACP backend can only answer pending ExitPlanMode or AskUserQuestion tool responses".to_owned(),
            );
        };

        let pending = self
            .state
            .with(move |state| {
                let Some(pending) = state.pending_grok_exit_plan_mode.as_ref() else {
                    return Err(
                        "Grok received a plan approval with no pending ExitPlanMode request"
                            .to_owned(),
                    );
                };
                if pending.tool_call_id != tool_call_id {
                    return Err(format!(
                        "ExitPlanMode response targeted stale tool_call_id {tool_call_id}"
                    ));
                }
                Ok(state
                    .pending_grok_exit_plan_mode
                    .take()
                    .expect("pending approval checked in this transition"))
            })
            .await?;

        tracing::debug!(
            ?decision,
            feedback_present = feedback
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty()),
            "sending Grok plan approval response"
        );
        self.bridge
            .respond(
                pending.rpc_id,
                super::adapters::grok::exit_plan_mode_ext_response(decision, feedback.clone()),
            )
            .await?;
        let plan_info = self
            .state
            .with({
                let tool_call_id = pending.tool_call_id.clone();
                move |state| {
                    state
                        .active_tool_contexts
                        .get(&tool_call_id)
                        .map(|context| context.tool_type.clone())
                }
            })
            .await;
        let result = ToolExecutionResult::ExitPlanMode {
            decision,
            feedback: feedback.filter(|text| !text.trim().is_empty()),
            plan: plan_info
                .as_ref()
                .and_then(|info| info.get("plan"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            plan_path: plan_info
                .as_ref()
                .and_then(|info| info.get("plan_path"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        {
            self.state
                .with({
                    let tool_call_id = pending.tool_call_id.clone();
                    move |state| {
                        state.completed_tool_call_ids.insert(tool_call_id.clone());
                        state.active_tool_contexts.remove(&tool_call_id);
                    }
                })
                .await
        }
        self.emitter.tool_completed(
            &pending.tool_call_id,
            ToolExecutionOutcome::Succeeded { result },
        );
        self.emitter.typing_status_changed(true);
        Ok(())
    }

    async fn fail_pending_grok_exit_plan_mode(&self) {
        let pending = self
            .state
            .with(|state| state.pending_grok_exit_plan_mode.take())
            .await;
        if let Some(pending) = pending {
            let _ = self
                .bridge
                .respond(
                    pending.rpc_id,
                    super::adapters::grok::exit_plan_mode_ext_response(
                        ExitPlanModeDecision::Reject,
                        None,
                    ),
                )
                .await;
        }
    }

    async fn emit_stream_end(
        &self,
        response: ResponseHandle,
        text: String,
        token_usage: Option<Value>,
        tool_calls: Vec<ToolUseData>,
        end_typing: bool,
    ) {
        let cleaned_text = self.adapter.sanitize_stream_text(&text).into_owned();

        let (session_id, model) = {
            self.state
                .with({
                    let adapter = Arc::clone(&self.adapter);
                    move |state| {
                        (
                            state.session_id.clone(),
                            state
                                .model
                                .clone()
                                .unwrap_or_else(|| adapter.display_name().to_string()),
                        )
                    }
                })
                .await
        };
        tracing::debug!(
            session_id_present = !session_id.is_empty(),
            text_bytes = cleaned_text.len(),
            tool_call_count = tool_calls.len(),
            "Finalizing ACP response stream"
        );
        let normalized_usage = normalize_token_usage(token_usage.as_ref());
        let context_breakdown = if self.adapter.backend_kind() == protocol::BackendKind::Grok {
            normalized_usage
                .as_ref()
                .and_then(|usage| serde_json::from_value::<TokenUsage>(usage.clone()).ok())
                .and_then(|usage| {
                    grok_context_telemetry(token_usage.as_ref().unwrap_or(&Value::Null), &usage).1
                })
        } else if self.adapter.backend_kind() == protocol::BackendKind::Opencode {
            None
        } else {
            normalized_usage
                .as_ref()
                .map(estimate_context_breakdown_from_usage)
                .and_then(|value| serde_json::from_value::<ContextBreakdown>(value).ok())
        };
        let mut message_token_usage = self
            .adapter
            .map_usage(token_usage.as_ref())
            .or_else(|| normalized_usage.as_ref().map(kiro_message_token_usage))
            .unwrap_or_else(|| {
                MessageTokenUsage::unavailable(TokenUsageUnavailableReason::BackendDidNotReport)
            });
        if end_typing && token_usage.is_some() {
            match self.adapter.session_meter(&self.bridge, &session_id).await {
                Ok(meter) => message_token_usage.session_meter = meter.map(Box::new),
                Err(error) => {
                    message_token_usage.session_meter =
                        Some(Box::new(protocol::types::SessionMeter::Unavailable));
                    self.emitter.warning_message(&error);
                }
            }
        }
        let tool_calls_for_events = tool_calls.clone();

        self.emitter.stream_end(
            response,
            StreamEndPayload {
                content: cleaned_text,
                model_info: Some(ModelInfo { model }),
                token_usage: Some(message_token_usage),
                reasoning: None,
                tool_calls: tool_calls.clone(),
                context_breakdown,
                images: Vec::new(),
            },
        );
        self.flush_tool_events_after_stream_end(&tool_calls_for_events)
            .await;
        if end_typing {
            self.emitter.typing_status_changed(false);
        }
    }

    async fn flush_tool_events_after_stream_end(&self, tool_calls: &[ToolUseData]) {
        let (completions_to_emit, requests_to_emit) = {
            self.state
                .with({
                    let tool_calls = tool_calls.to_owned();
                    move |state| {
                        let tool_calls = &tool_calls;
                        let mut completions_to_emit: Vec<(String, PendingToolCompletion)> =
                            Vec::new();
                        let mut requests_to_emit: Vec<(String, String, Value)> = Vec::new();
                        for tool_call in tool_calls {
                            let tool_call_id = tool_call.tool_call_id.clone();

                            if let Some(context) = state.active_tool_contexts.get_mut(&tool_call_id)
                            {
                                if !context.request_emitted {
                                    requests_to_emit.push((
                                        tool_call_id.clone(),
                                        context.tool_name.clone(),
                                        context.tool_type.clone(),
                                    ));
                                    context.request_emitted = true;
                                }
                                if let Some(completion) = context.pending_completion.take() {
                                    completions_to_emit.push((tool_call_id.clone(), completion));
                                }
                            }
                        }

                        for (tool_call_id, _) in &completions_to_emit {
                            state.active_tool_contexts.remove(tool_call_id);
                            state.completed_tool_call_ids.insert(tool_call_id.clone());
                            remove_tool_call_aliases(
                                &mut state.tool_call_aliases,
                                tool_call_id,
                                None,
                                None,
                            );
                        }
                        (completions_to_emit, requests_to_emit)
                    }
                })
                .await
        };

        for (tool_call_id, tool_name, tool_type) in requests_to_emit {
            let _ = tool_name;
            self.emitter
                .tool_request(&tool_call_id, kiro_tool_request_type(tool_type));
        }

        for (tool_call_id, completion) in completions_to_emit {
            self.emitter.tool_completed(
                &tool_call_id,
                kiro_tool_execution_outcome(
                    completion.tool_result,
                    completion.success,
                    completion.error,
                ),
            );
            if let Some(tasks) = completion.task_update {
                self.emitter.task_update(&tasks);
            }
        }
    }

    fn emit_user_message_added(
        &self,
        content: &str,
        images: Option<&[ImageAttachment]>,
        origin: Option<protocol::MessageOrigin>,
    ) {
        let image_payload = images.map(|images| {
            images
                .iter()
                .map(|image| ImageData {
                    media_type: image.media_type.clone(),
                    data: image.data.clone(),
                })
                .collect::<Vec<_>>()
        });
        self.emitter.user_message(content, image_payload, origin);
    }
}

fn kiro_plan_status_to_task_status(raw: &str) -> protocol::TaskStatus {
    match map_plan_status(raw) {
        "completed" => protocol::TaskStatus::Completed,
        "in_progress" => protocol::TaskStatus::InProgress,
        "failed" => protocol::TaskStatus::Failed,
        _ => protocol::TaskStatus::Pending,
    }
}

pub(crate) fn resolve_local_kiro_sessions_dir() -> Result<std::path::PathBuf, String> {
    let home = tyde_process_env::launch::environment_var("HOME")
        .or_else(|_| tyde_process_env::launch::environment_var("USERPROFILE"))
        .map_err(|_| "Could not determine home directory for Kiro sessions".to_string())?;
    Ok(std::path::PathBuf::from(home)
        .join(".kiro")
        .join("sessions")
        .join("cli"))
}

pub(crate) struct KiroSessionRoots {
    pub(crate) session_cwd: String,
    pub(crate) scope_root: String,
}

pub(crate) async fn resolve_kiro_session_roots(
    workspace_roots: &[String],
    admin_session: bool,
    ephemeral: bool,
) -> Result<KiroSessionRoots, String> {
    let scope_root = pick_workspace_root(workspace_roots)?;
    let session_cwd = if admin_session {
        let dir = PathBuf::from(&scope_root).join(".tyde").join("kiro-admin");
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            format!(
                "Failed to create Kiro admin directory '{}': {err}",
                dir.display()
            )
        })?;
        dir.to_string_lossy().to_string()
    } else if ephemeral {
        let dir = PathBuf::from(&scope_root)
            .join(".tyde")
            .join("kiro-ephemeral");
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            format!(
                "Failed to create Kiro ephemeral directory '{}': {err}",
                dir.display()
            )
        })?;
        dir.to_string_lossy().to_string()
    } else {
        scope_root.clone()
    };

    Ok(KiroSessionRoots {
        session_cwd,
        scope_root,
    })
}

pub(crate) fn strip_ansi_and_controls(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if matches!(chars.peek(), Some('[')) {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(ch, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}') {
            continue;
        }
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') {
            continue;
        }
        output.push(ch);
    }
    output
}

fn has_visible_text(input: &str) -> bool {
    input.chars().any(|ch| !ch.is_whitespace())
}

pub(crate) fn kiro_tool_request_type(value: Value) -> ToolRequestType {
    serde_json::from_value(value.clone()).unwrap_or(ToolRequestType::Other { args: value })
}

fn kiro_tool_execution_outcome(
    result: Value,
    success: bool,
    error: Option<String>,
) -> ToolExecutionOutcome {
    if success {
        let result =
            serde_json::from_value(result.clone()).unwrap_or(ToolExecutionResult::Other { result });
        ToolExecutionOutcome::Succeeded { result }
    } else {
        ToolExecutionOutcome::Failed {
            message: error.unwrap_or_else(|| "Tool execution failed".to_string()),
            details: (!result.is_null()).then(|| result.to_string()),
            normalization_failure: None,
            result: None,
        }
    }
}

fn kiro_message_token_usage(value: &Value) -> MessageTokenUsage {
    let usage = serde_json::from_value::<TokenUsage>(value.clone()).unwrap_or_default();
    MessageTokenUsage::request_and_turn_known(usage.clone(), usage)
}

fn is_grok_exit_plan_mode_method(method: &str) -> bool {
    method == "x.ai/exit_plan_mode"
        || method == "_x.ai/exit_plan_mode"
        || method.ends_with("/exit_plan_mode")
}

fn normalize_tool_call_id_fragment(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed.to_string()
    }
}

fn tool_alias_raw_key(raw_tool_call_id: &str) -> String {
    format!("raw:{}", normalize_tool_call_id_fragment(raw_tool_call_id))
}

fn tool_alias_message_key(message_id: &str, raw_tool_call_id: &str) -> String {
    format!(
        "msg:{}:{}",
        message_id.trim(),
        normalize_tool_call_id_fragment(raw_tool_call_id)
    )
}

fn build_canonical_tool_call_id(
    state: &mut KiroState,
    _message_id: &str,
    raw_tool_call_id: &str,
) -> String {
    let base = normalize_tool_call_id_fragment(raw_tool_call_id);
    // Progressive `tool_call` frames for a live call keep merging into its
    // context — that refresh flow is intentional.
    if state.active_tool_contexts.contains_key(&base) {
        return base;
    }
    if let Some(canonical) = state.tool_call_aliases.get(&tool_alias_raw_key(&base))
        && state.active_tool_contexts.contains_key(canonical)
    {
        return canonical.clone();
    }
    // The id was already used by a call that completed: this frame starts a
    // new logical call, so mint a distinct occurrence id (mirroring Codex's
    // reused-provider-id disambiguation) rather than merging it into the
    // dead identity, which downstream would treat as a duplicate and drop.
    if state.completed_tool_call_ids.contains(&base) {
        let occurrence = state.tool_call_occurrences.entry(base.clone()).or_insert(1);
        *occurrence = occurrence.saturating_add(1);
        return format!("{base}:occurrence-{occurrence}");
    }
    base
}

fn resolve_tool_call_id_alias(
    state: &KiroState,
    raw_tool_call_id: Option<&str>,
    _message_id: Option<&str>,
) -> Option<String> {
    let raw_tool_call_id = raw_tool_call_id.map(normalize_tool_call_id_fragment)?;

    if state.active_tool_contexts.contains_key(&raw_tool_call_id) {
        return Some(raw_tool_call_id);
    }

    let raw_key = tool_alias_raw_key(&raw_tool_call_id);
    state
        .tool_call_aliases
        .get(&raw_key)
        .cloned()
        .or(Some(raw_tool_call_id))
}

fn remove_tool_call_aliases(
    aliases: &mut HashMap<String, String>,
    canonical_tool_call_id: &str,
    raw_tool_call_id: Option<&str>,
    message_id: Option<&str>,
) {
    if let Some(raw_id) = raw_tool_call_id {
        aliases.remove(&tool_alias_raw_key(raw_id));
        if let Some(message_id) = message_id {
            aliases.remove(&tool_alias_message_key(message_id, raw_id));
        }
    }
    aliases.retain(|_, mapped| mapped != canonical_tool_call_id);
}

pub(crate) fn has_renderable_stream_text(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return false;
    }
    !trimmed.chars().all(is_stream_artifact_char)
}

fn is_stream_artifact_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{2500}'..='\u{259F}' | '\u{25A0}' | '\u{25AA}' | '\u{25AB}' | '\u{FFFD}' | '|'
    )
}

/// Maps Kiro ACP tool_call params to Tyde's internal tool type representation.
fn public_acp_tool_arguments(args: &Value) -> Value {
    let mut arguments = args.clone();
    if let Some(arguments) = arguments.as_object_mut() {
        arguments.remove("__tool_use_purpose");
    }
    arguments
}

fn extract_kiro_message_id(value: &Value) -> Option<String> {
    extract_message_id(value).or_else(|| {
        extract_first_string_deep(
            value,
            &[
                "messageId",
                "message_id",
                "assistantMessageId",
                "assistant_message_id",
                "itemId",
                "item_id",
                "responseMessageId",
                "response_message_id",
            ],
        )
    })
}

fn extract_kiro_chat_message_id(value: &Value) -> Option<ChatMessageId> {
    extract_kiro_message_id(value)
        .map(|message_id| message_id.trim().to_string())
        .filter(|message_id| !message_id.is_empty())
        .map(ChatMessageId)
}

fn extract_kiro_tool_call_id(value: &Value) -> Option<String> {
    extract_tool_call_id(value).or_else(|| {
        extract_first_string_deep(value, &["toolCallId", "tool_call_id", "callId", "call_id"])
    })
}

fn normalize_mapped_tool_outcome(
    tool_call_id: &str,
    tool_name: &str,
    tool_result: &Value,
    provider_success: bool,
    provider_error: Option<String>,
) -> (bool, Option<String>) {
    let nonzero_exit = tool_result
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| *kind == "RunCommand")
        .and_then(|_| tool_result.get("exit_code"))
        .and_then(Value::as_i64)
        .filter(|exit_code| *exit_code != 0);
    if provider_success && let Some(exit_code) = nonzero_exit {
        tracing::warn!(
            tool_call_id_present = !tool_call_id.is_empty(),
            exit_code,
            "ACP provider marked a nonzero command completion successful; normalized to failure"
        );
        return (
            false,
            Some(format!("{tool_name} exited with status {exit_code}")),
        );
    }
    (provider_success, provider_error)
}

/// Maps a Kiro ACP tool completion to Tyde's internal result representation.
/// Uses the ACP `kind` field: "execute" → RunCommand, "edit" → ModifyFile, "read" → ReadFiles.
/// The `rawOutput` for execute completions is: `{"items": [{"Json": {"exit_status": "exit status: N", "stdout": "...", "stderr": "..."}}]}`
/// The `rawOutput` for read completions is: `{"items": [{"Text": "..."}]}`
/// The `rawOutput` for edit completions is: `{"items": [{"Text": ""}]}`
pub(crate) fn map_tool_completion_result(
    completion: &crate::acp::AcpToolCallCompletion,
    request_payload: Option<&Value>,
) -> Value {
    if completion.is_mcp_tool {
        let normalized = normalize_mcp_call_tool_result(&completion.tool_result);
        if normalized.success && !completion.success {
            let canonical = normalized
                .tool_result
                .get("result")
                .cloned()
                .unwrap_or(Value::Null);
            return json!({
                "kind": "Error",
                "short_message": completion.error.clone().unwrap_or_else(|| format!("{} failed", completion.tool_name)),
                "detailed_message": serde_json::to_string_pretty(&canonical)
                    .unwrap_or_else(|_| canonical.to_string()),
            });
        }
        return normalized.tool_result;
    }
    if !completion.success {
        let short_message = completion
            .error
            .clone()
            .unwrap_or_else(|| format!("{} failed", completion.tool_name));
        let detailed_message = serde_json::to_string_pretty(&completion.tool_result)
            .unwrap_or_else(|_| completion.tool_result.to_string());
        return json!({
            "kind": "Error",
            "short_message": short_message,
            "detailed_message": detailed_message,
        });
    }

    match request_payload
        .and_then(|payload| payload.get("kind"))
        .and_then(Value::as_str)
    {
        Some("WebSearch") => return json!({ "kind": "WebSearch" }),
        Some("ViewImage") => return json!({ "kind": "ViewImage" }),
        _ => {}
    }

    match completion.kind.as_str() {
        "execute" => {
            let json_obj = extract_first_item_json(&completion.tool_result);
            let exit_code = json_obj
                .and_then(|obj| obj.get("exit_status").and_then(Value::as_str))
                .and_then(|s| s.rsplit(':').next())
                .and_then(|n| n.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let stdout = json_obj
                .and_then(|obj| obj.get("stdout").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let stderr = json_obj
                .and_then(|obj| obj.get("stderr").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            json!({
                "kind": "RunCommand",
                "exit_code": exit_code,
                "stdout": stdout,
                "stderr": stderr,
            })
        }
        "edit" => {
            eprintln!(
                "TYDE KIRO EDIT COMPLETION request_present={} result_present={}",
                request_payload.is_some(),
                !completion.tool_result.is_null()
            );
            let before = request_payload
                .and_then(|payload| payload.get("before"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let after = request_payload
                .and_then(|payload| payload.get("after"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (lines_added, lines_removed) = crate::backend::estimate_line_delta(before, after);
            json!({
                "kind": "ModifyFile",
                "lines_added": lines_added,
                "lines_removed": lines_removed,
            })
        }
        "read" => {
            let other = || {
                json!({
                    "kind": "Other",
                    "result": completion.tool_result,
                })
            };
            let Some(file_paths) = request_payload
                .filter(|payload| payload.get("kind").and_then(Value::as_str) == Some("ReadFiles"))
                .and_then(|payload| payload.get("file_paths"))
                .and_then(Value::as_array)
                .filter(|paths| !paths.is_empty())
                .and_then(|paths| {
                    paths
                        .iter()
                        .map(|path| {
                            path.as_str()
                                .filter(|path| !path.trim().is_empty())
                                .map(str::to_string)
                        })
                        .collect::<Option<Vec<_>>>()
                })
            else {
                return other();
            };
            let Some(texts) = completion
                .tool_result
                .get("items")
                .and_then(Value::as_array)
                .filter(|items| items.len() == file_paths.len())
                .and_then(|items| {
                    items
                        .iter()
                        .map(|item| item.get("Text").and_then(Value::as_str))
                        .collect::<Option<Vec<_>>>()
                })
            else {
                return other();
            };
            let files = file_paths
                .into_iter()
                .zip(texts)
                .map(|(path, text)| json!({ "path": path, "bytes": text.len() as u64 }))
                .collect::<Vec<_>>();
            json!({
                "kind": "ReadFiles",
                "files": files,
            })
        }
        _ => json!({
            "kind": "Other",
            "result": completion.tool_result,
        }),
    }
}

/// Extracts the first `{"Json": {...}}` item from `{"items": [{"Json": {...}}]}`.
fn extract_first_item_json(value: &Value) -> Option<&Value> {
    value
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("Json"))
}

fn extract_first_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(raw) = value.get(*key) else {
            continue;
        };
        if let Some(text) = raw.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_first_string_deep(value: &Value, keys: &[&str]) -> Option<String> {
    extract_first_string_recursive(value, keys, 0, 5)
}

fn extract_first_string_recursive(
    value: &Value,
    keys: &[&str],
    depth: usize,
    max_depth: usize,
) -> Option<String> {
    if depth > max_depth {
        return None;
    }
    if let Some(found) = extract_first_string(value, keys) {
        return Some(found);
    }

    match value {
        Value::Object(map) => {
            for child in map.values() {
                if let Some(parsed) = parse_json_value_from_string(child)
                    && let Some(found) =
                        extract_first_string_recursive(&parsed, keys, depth + 1, max_depth)
                {
                    return Some(found);
                }
                if let Some(found) =
                    extract_first_string_recursive(child, keys, depth + 1, max_depth)
                {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => {
            for child in items {
                if let Some(parsed) = parse_json_value_from_string(child)
                    && let Some(found) =
                        extract_first_string_recursive(&parsed, keys, depth + 1, max_depth)
                {
                    return Some(found);
                }
                if let Some(found) =
                    extract_first_string_recursive(child, keys, depth + 1, max_depth)
                {
                    return Some(found);
                }
            }
            None
        }
        _ => {
            if let Some(parsed) = parse_json_value_from_string(value) {
                return extract_first_string_recursive(&parsed, keys, depth + 1, max_depth);
            }
            None
        }
    }
}

fn parse_json_value_from_string(value: &Value) -> Option<Value> {
    let raw = value.as_str()?.trim();
    if !(raw.starts_with('{') || raw.starts_with('[')) {
        return None;
    }
    serde_json::from_str::<Value>(raw).ok()
}

fn add_token_usage(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
    add_optional_token_usage(&mut total.cached_prompt_tokens, usage.cached_prompt_tokens);
    add_optional_token_usage(
        &mut total.cache_creation_input_tokens,
        usage.cache_creation_input_tokens,
    );
    add_optional_token_usage(&mut total.reasoning_tokens, usage.reasoning_tokens);
}

fn add_optional_token_usage(total: &mut Option<u64>, usage: Option<u64>) {
    if let Some(usage) = usage {
        *total = Some(total.unwrap_or(0).saturating_add(usage));
    }
}

fn resolve_tool_file_path(file_path: &str, workspace_root: &str) -> String {
    let trimmed = file_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return trimmed.to_string();
    }
    PathBuf::from(workspace_root)
        .join(path)
        .to_string_lossy()
        .to_string()
}

const KIRO_ESTIMATED_BYTES_PER_TOKEN: u64 = 4;
const KIRO_ESTIMATED_CONTEXT_WINDOW: u64 = 200_000;
const KIRO_MIN_SYSTEM_PROMPT_BYTES: u64 = 1_024;

pub(crate) fn normalize_token_usage(raw: Option<&Value>) -> Option<Value> {
    let raw = raw?;
    let source = raw
        .get("last")
        .or_else(|| raw.get("usage"))
        .or_else(|| raw.get("tokenUsage"))
        .or_else(|| raw.get("token_usage"))
        .filter(|value| value.is_object())
        .unwrap_or(raw);

    let cached_prompt_tokens = usage_u64(
        source,
        &[
            "cached_prompt_tokens",
            "cachedInputTokens",
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "cachedReadTokens",
        ],
    )
    .unwrap_or(0);
    let cache_creation_input_tokens = usage_u64(
        source,
        &[
            "cache_creation_input_tokens",
            "cacheCreationInputTokens",
            "cacheWriteInputTokens",
            "cache_write_input_tokens",
        ],
    )
    .unwrap_or(0);

    let has_total_prompt_input = source.get("inputTokens").is_some()
        || source.get("promptTokens").is_some()
        || source.get("prompt_tokens").is_some();
    let raw_prompt_input = usage_u64(
        source,
        &[
            "inputTokens",
            "promptTokens",
            "prompt_tokens",
            "input_tokens_total",
            "inputTokenCount",
            "promptTokenCount",
        ],
    )
    .unwrap_or(0);
    let input_tokens = if has_total_prompt_input {
        raw_prompt_input
            .saturating_sub(cached_prompt_tokens)
            .saturating_sub(cache_creation_input_tokens)
    } else {
        usage_u64(source, &["input_tokens", "inputTokens"]).unwrap_or(raw_prompt_input)
    };

    let output_tokens = usage_u64(
        source,
        &[
            "output_tokens",
            "outputTokens",
            "completion_tokens",
            "completionTokens",
            "outputTokenCount",
            "completionTokenCount",
        ],
    )
    .unwrap_or(0);
    let reasoning_tokens = usage_u64(
        source,
        &[
            "reasoning_tokens",
            "reasoningTokens",
            "reasoningOutputTokens",
            "reasoningTokenCount",
        ],
    )
    .unwrap_or(0);
    let total_tokens = usage_u64(source, &["total_tokens", "totalTokens", "totalTokenCount"])
        .unwrap_or(input_tokens.saturating_add(output_tokens));
    let context_window = usage_u64(
        raw,
        &[
            "context_window",
            "contextWindow",
            "maxInputTokens",
            "max_input_tokens",
            "maxTokens",
            "max_tokens",
            "contextLength",
        ],
    )
    .or_else(|| {
        usage_u64(
            source,
            &[
                "context_window",
                "contextWindow",
                "maxInputTokens",
                "max_input_tokens",
                "maxTokens",
                "max_tokens",
                "contextLength",
            ],
        )
    });

    if input_tokens == 0
        && output_tokens == 0
        && total_tokens == 0
        && cached_prompt_tokens == 0
        && cache_creation_input_tokens == 0
        && reasoning_tokens == 0
    {
        return None;
    }

    Some(json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens,
        "cached_prompt_tokens": cached_prompt_tokens,
        "cache_creation_input_tokens": cache_creation_input_tokens,
        "reasoning_tokens": reasoning_tokens,
        "context_window": context_window,
    }))
}

pub(crate) fn grok_request_usage_with_cache(mut usage: TokenUsage) -> TokenUsage {
    usage.total_tokens = usage
        .total_tokens
        .saturating_add(usage.cached_prompt_tokens.unwrap_or(0))
        .saturating_add(usage.cache_creation_input_tokens.unwrap_or(0));
    usage
}

fn usage_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        let Some(raw) = value.get(*key) else {
            continue;
        };
        if let Some(number) = raw.as_u64() {
            return Some(number);
        }
        if let Some(number) = raw.as_i64()
            && number >= 0
        {
            return Some(number as u64);
        }
        if let Some(text) = raw.as_str()
            && let Ok(parsed) = text.trim().parse::<u64>()
        {
            return Some(parsed);
        }
    }
    None
}

fn find_usage_object(value: &Value) -> Option<&Value> {
    if value.is_object()
        && ["input_tokens", "inputTokens", "total_tokens", "totalTokens"]
            .iter()
            .any(|key| value.get(*key).is_some())
    {
        return Some(value);
    }
    match value {
        Value::Object(object) => object.values().find_map(find_usage_object),
        Value::Array(values) => values.iter().find_map(find_usage_object),
        _ => None,
    }
}

fn find_context_object(value: &Value) -> Option<&Value> {
    if value.is_object()
        && value.get("used").is_some()
        && value.get("total").is_some()
        && value.get("systemPromptTokens").is_some()
    {
        return Some(value);
    }
    match value {
        Value::Object(object) => object.values().find_map(find_context_object),
        Value::Array(values) => values.iter().find_map(find_context_object),
        _ => None,
    }
}

fn grok_context_telemetry(
    value: &Value,
    request_usage: &TokenUsage,
) -> (Option<CurrentContextUsage>, Option<ContextBreakdown>) {
    let Some(context) = value.get("_tydeSessionInfo").and_then(find_context_object) else {
        return (None, None);
    };
    let used = context.get("used").and_then(Value::as_u64).unwrap_or(0);
    let total = context.get("total").and_then(Value::as_u64).unwrap_or(0);
    if used == 0 || total < used {
        return (None, None);
    }

    let input_tokens = request_usage.prompt_tokens();
    let system_tokens = context
        .get("systemPromptTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input_tokens);
    let remaining = input_tokens.saturating_sub(system_tokens);
    let tool_tokens = context
        .get("toolDefinitionsTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(remaining);
    let conversation_tokens = remaining.saturating_sub(tool_tokens);
    let breakdown = ContextBreakdown {
        system_prompt_bytes: system_tokens.saturating_mul(4),
        tool_io_bytes: tool_tokens.saturating_mul(4),
        conversation_history_bytes: conversation_tokens.saturating_mul(4),
        reasoning_bytes: 0,
        context_injection_bytes: 0,
        input_tokens,
        context_window: total,
    };
    (
        Some(CurrentContextUsage::Known {
            input_tokens: used,
            context_window: total,
        }),
        Some(breakdown),
    )
}

pub(crate) fn estimate_context_breakdown_from_usage(token_usage: &Value) -> Value {
    let base_input_tokens = token_usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_prompt_tokens = token_usage
        .get("cached_prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_input_tokens = token_usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning_tokens = token_usage
        .get("reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let input_tokens = base_input_tokens
        .saturating_add(cached_prompt_tokens)
        .saturating_add(cache_creation_input_tokens);
    let context_window = token_usage
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
        .unwrap_or_else(|| std::cmp::max(KIRO_ESTIMATED_CONTEXT_WINDOW, input_tokens.max(1)));

    let total_prompt_bytes = input_tokens.saturating_mul(KIRO_ESTIMATED_BYTES_PER_TOKEN);
    let system_prompt_bytes = if total_prompt_bytes == 0 {
        0
    } else {
        std::cmp::min(
            total_prompt_bytes,
            std::cmp::max(KIRO_MIN_SYSTEM_PROMPT_BYTES, total_prompt_bytes / 10),
        )
    };

    let mut remaining = total_prompt_bytes.saturating_sub(system_prompt_bytes);
    let reasoning_bytes = std::cmp::min(
        remaining,
        reasoning_tokens.saturating_mul(KIRO_ESTIMATED_BYTES_PER_TOKEN),
    );
    remaining = remaining.saturating_sub(reasoning_bytes);

    let tool_io_bytes = std::cmp::min(remaining, total_prompt_bytes / 20);
    remaining = remaining.saturating_sub(tool_io_bytes);
    let conversation_history_bytes = remaining;

    json!({
        "system_prompt_bytes": system_prompt_bytes,
        "tool_io_bytes": tool_io_bytes,
        "conversation_history_bytes": conversation_history_bytes,
        "reasoning_bytes": reasoning_bytes,
        "context_injection_bytes": 0,
        "input_tokens": input_tokens,
        "context_window": context_window,
    })
}

fn acp_mode_category(backend: protocol::BackendKind) -> &'static str {
    match backend {
        protocol::BackendKind::Grok => "thought_level",
        _ => "mode",
    }
}

fn acp_thought_level_config_id(value: &Value, backend: protocol::BackendKind) -> Option<String> {
    if backend == protocol::BackendKind::Grok {
        return None;
    }
    acp_config_id(value, "thought_level")
}

fn extract_current_thought_level(value: &Value, backend: protocol::BackendKind) -> Option<String> {
    if backend == protocol::BackendKind::Grok {
        return None;
    }
    acp_config_option(value, "thought_level")?
        .get("currentValue")?
        .as_str()
        .map(str::to_owned)
}

fn extract_known_thought_levels(value: &Value, backend: protocol::BackendKind) -> Vec<Value> {
    if backend == protocol::BackendKind::Grok {
        return Vec::new();
    }
    acp_config_choices(value, "thought_level")
}

/// Derives per-model thinking-level options from ACP `models.availableModels`
/// (which lists `<modelId>-<level>` pairs) combined with `configOptions[model]`.
fn extract_thought_levels_by_model(
    value: &Value,
    backend: protocol::BackendKind,
) -> std::collections::BTreeMap<String, Vec<protocol::SelectOption>> {
    let mut by_model = std::collections::BTreeMap::new();
    if backend == protocol::BackendKind::Grok {
        return by_model;
    }
    let models = acp_config_choices(value, "model");
    let Some(available) = value
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
    else {
        return by_model;
    };
    const LEVEL_ORDER: &[(&str, &str)] = &[
        ("low", "Low"),
        ("medium", "Medium"),
        ("high", "High"),
        ("xhigh", "Extra"),
        ("max", "Max"),
    ];
    let available_ids: Vec<&str> = available
        .iter()
        .filter_map(|entry| entry.get("modelId").and_then(Value::as_str))
        .collect();
    for model in &models {
        let Some(model_id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        let mut options = Vec::new();
        for &(level_id, level_label) in LEVEL_ORDER {
            let candidate = format!("{model_id}-{level_id}");
            if available_ids.contains(&candidate.as_str()) {
                options.push(protocol::SelectOption {
                    value: level_id.to_owned(),
                    label: level_label.to_owned(),
                });
            }
        }
        by_model.insert(model_id.to_owned(), options);
    }
    by_model
}

fn acp_settings_json(state: &KiroState, backend: protocol::BackendKind) -> Value {
    let mut settings = json!({
        "model": state.model,
        "mode": state.mode,
    });
    if backend == protocol::BackendKind::Antigravity
        || state.thought_level_config_id.is_some()
        || state.thought_level.is_some()
    {
        settings["reasoning_effort"] = match &state.thought_level {
            Some(level) => Value::String(level.clone()),
            None => Value::Null,
        };
    }
    settings
}

fn acp_config_option<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value
        .get("configOptions")?
        .as_array()?
        .iter()
        .find(|option| {
            let category = option.get("category").and_then(Value::as_str);
            category == Some(key)
        })
}

fn acp_config_id(value: &Value, key: &str) -> Option<String> {
    acp_config_option(value, key)?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

fn acp_config_choices(value: &Value, key: &str) -> Vec<Value> {
    let Some(option) = acp_config_option(value, key) else {
        return Vec::new();
    };
    let Some(choices) = option.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };
    choices
        .iter()
        .flat_map(
            |choice| match choice.get("options").and_then(Value::as_array) {
                Some(group) => group.iter().collect::<Vec<_>>(),
                None => vec![choice],
            },
        )
        .map(|choice| {
            json!({
                "id": choice.get("value"),
                "displayName": choice.get("name"),
                "isDefault": choice.get("value") == option.get("currentValue"),
            })
        })
        .collect()
}

fn apply_acp_config_options(state: &mut KiroState, value: &Value, backend: protocol::BackendKind) {
    if value.get("configOptions").is_none() {
        return;
    }
    state.model_config_id = acp_config_id(value, "model");
    state.mode_config_id = acp_config_id(value, acp_mode_category(backend));
    state.thought_level_config_id = acp_thought_level_config_id(value, backend);
    let model = extract_current_model(value);
    if model != state.model {
        state.opencode_current_context_usage = None;
        state.antigravity_current_context_usage = None;
    }
    state.model = model;
    state.mode = extract_current_mode(value, backend);
    state.thought_level = extract_current_thought_level(value, backend);
    state.known_models = extract_known_models(value);
    state.known_modes = extract_known_modes(value, backend);
    state.known_thought_levels = extract_known_thought_levels(value, backend);
    let by_model = extract_thought_levels_by_model(value, backend);
    if !by_model.is_empty() {
        state.thought_levels_by_model = by_model;
    }
    tracing::debug!(
        model_count = state.known_models.len(),
        mode_count = state.known_modes.len(),
        "Applied ACP native config options"
    );
}

fn extract_current_model(value: &Value) -> Option<String> {
    if value.get("configOptions").is_some() {
        return acp_config_option(value, "model")?
            .get("currentValue")?
            .as_str()
            .map(str::to_owned);
    }

    value
        .get("model")
        .or_else(|| value.get("currentModelId"))
        .or_else(|| value.get("modelId"))
        .or_else(|| {
            value
                .get("models")
                .and_then(|models| models.get("currentModelId"))
        })
        .and_then(Value::as_str)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
}

/// The command list of an `available_commands_update`, in the agent's order.
/// Names are stored without a leading slash; a hint describes the input the
/// command takes, when the agent says it takes any.
fn acp_available_commands(update: &Value) -> Option<Vec<SlashCommand>> {
    let commands = update
        .get("availableCommands")
        .or_else(|| update.get("available_commands"))?
        .as_array()?;
    let nonempty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    Some(
        commands
            .iter()
            .filter_map(|command| {
                let name = command.get("name")?.as_str()?.trim_start_matches('/');
                (!name.is_empty()).then(|| SlashCommand {
                    name: name.to_owned(),
                    description: nonempty(command.get("description")),
                    input_hint: nonempty(command.get("input").and_then(|input| input.get("hint"))),
                })
            })
            .collect(),
    )
}

fn extract_current_mode(value: &Value, backend: protocol::BackendKind) -> Option<String> {
    if value.get("configOptions").is_some() {
        return acp_config_option(value, acp_mode_category(backend))?
            .get("currentValue")?
            .as_str()
            .map(str::to_owned);
    }

    value
        .get("mode")
        .or_else(|| value.get("currentModeId"))
        .or_else(|| value.get("modeId"))
        .or_else(|| {
            value
                .get("modes")
                .and_then(|modes| modes.get("currentModeId"))
        })
        .and_then(Value::as_str)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
}

fn extract_known_models(value: &Value) -> Vec<Value> {
    if value.get("configOptions").is_some() {
        return acp_config_choices(value, "model");
    }

    let current_model = extract_current_model(value);
    let models = value
        .get("models")
        .and_then(|models| {
            models
                .get("availableModels")
                .or_else(|| models.get("models"))
                .or_else(|| models.get("available"))
        })
        .or_else(|| value.get("availableModels"));

    let raw_models = models
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut deduped: Vec<Value> = Vec::new();
    let mut indexes = HashMap::new();

    for model in &raw_models {
        let Some(id) = model
            .get("id")
            .or_else(|| model.get("modelId"))
            .or_else(|| model.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        else {
            continue;
        };
        let display_name = model
            .get("name")
            .or_else(|| model.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
            .unwrap_or(id);
        let is_default = model
            .get("isDefault")
            .or_else(|| model.get("default"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || current_model.as_deref() == Some(id);
        let normalized_id = id.to_ascii_lowercase();
        let preferred_id = id.to_string();

        match indexes.get(&normalized_id).copied() {
            Some(index) => {
                let existing = deduped
                    .get_mut(index)
                    .and_then(Value::as_object_mut)
                    .expect("deduped Kiro model entry must be an object");
                if preferred_id == normalized_id {
                    existing.insert("id".to_string(), Value::String(normalized_id.clone()));
                }
                if is_default {
                    existing.insert("isDefault".to_string(), Value::Bool(true));
                }
            }
            None => {
                let id_value = if id == normalized_id {
                    normalized_id.clone()
                } else {
                    preferred_id
                };
                indexes.insert(normalized_id, deduped.len());
                deduped.push(json!({
                    "id": id_value,
                    "displayName": display_name,
                    "isDefault": is_default,
                }));
            }
        }
    }

    deduped
}

fn extract_known_modes(value: &Value, backend: protocol::BackendKind) -> Vec<Value> {
    if value.get("configOptions").is_some() {
        return acp_config_choices(value, acp_mode_category(backend));
    }

    let current_mode = extract_current_mode(value, backend);
    let raw_modes = value
        .get("modes")
        .and_then(|modes| {
            modes
                .get("availableModes")
                .or_else(|| modes.get("modes"))
                .or_else(|| modes.get("available"))
        })
        .or_else(|| value.get("availableModes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for mode in &raw_modes {
        let Some(id) = mode
            .get("id")
            .or_else(|| mode.get("modeId"))
            .or_else(|| mode.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let display_name = mode
            .get("name")
            .or_else(|| mode.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        deduped.push(json!({
            "id": id,
            "displayName": display_name,
            "isDefault": current_mode.as_deref() == Some(id),
        }));
    }
    deduped
}

fn session_settings_schema_from_known_options(
    known_models: &[Value],
    known_modes: &[Value],
    known_thought_levels: &[Value],
    thought_levels_by_model: &std::collections::BTreeMap<String, Vec<protocol::SelectOption>>,
) -> Result<protocol::SessionSettingsSchema, String> {
    fn select_field(
        key: &str,
        label: &str,
        entries: &[Value],
        use_slider: bool,
        select_options_by_setting: Option<protocol::SelectOptionsBySetting>,
    ) -> Result<protocol::SessionSettingField, String> {
        let mut options = Vec::new();
        let mut default = None;
        for entry in entries {
            let id = entry
                .get("id")
                .or_else(|| entry.get("modelId"))
                .or_else(|| entry.get("modeId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("ACP agent {key} entry missing id"))?;
            let option_label = entry
                .get("displayName")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or(id);
            if entry
                .get("isDefault")
                .or_else(|| entry.get("default"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                default = Some(id.to_string());
            }
            options.push(protocol::SelectOption {
                value: id.to_string(),
                label: option_label.to_string(),
            });
        }
        Ok(protocol::SessionSettingField {
            key: key.to_string(),
            label: label.to_string(),
            description: None,
            use_slider,
            select_options_by_setting,
            field_type: protocol::SessionSettingFieldType::Select {
                options,
                default,
                nullable: true,
            },
        })
    }

    if known_models.is_empty() && known_modes.is_empty() && known_thought_levels.is_empty() {
        return Err("ACP agent reported no selectable models or modes".to_string());
    }
    let mut fields = Vec::new();
    if !known_models.is_empty() {
        fields.push(select_field("model", "Model", known_models, false, None)?);
    }
    if !known_thought_levels.is_empty() {
        let conditional =
            (!thought_levels_by_model.is_empty()).then(|| protocol::SelectOptionsBySetting {
                setting_key: "model".to_owned(),
                values: thought_levels_by_model
                    .iter()
                    .map(|(model_id, options)| protocol::SelectOptionsForValue {
                        setting_value: model_id.clone(),
                        options: options.clone(),
                    })
                    .collect(),
            });
        fields.push(select_field(
            "reasoning_effort",
            "Thinking Level",
            known_thought_levels,
            true,
            conditional,
        )?);
    }
    if !known_modes.is_empty() {
        fields.push(select_field("mode", "Mode", known_modes, false, None)?);
    }
    Ok(protocol::SessionSettingsSchema {
        model_resolutions: Default::default(),
        backend_kind: protocol::BackendKind::Kiro,
        fields,
    })
}

/// Probes one ACP agent for its session settings schema.
///
/// The schema comes from the agent's own `ModelsList`, so each configured agent
/// has to be probed separately — `agent` selects which one. `None` probes the
/// built-in Kiro agent, optionally with `program_override` pointing at a
/// different binary (used by tests and the Kiro probe-path setting).
/// Reads Kiro's account capacity with no conversation and no live agent.
///
/// `kiro-cli-chat … /usage` prints subscription credits and exits without
/// starting a model turn, so this only needs a working directory to run in.
pub(crate) async fn read_kiro_capacity_out_of_band(
    workspace_roots: &[String],
    agent: Option<&protocol::AcpAgentSpec>,
    program_override: Option<String>,
) -> BackendCapacityState {
    let adapter = match agent {
        Some(spec) => adapter_for_spec(spec),
        None => kiro_adapter(program_override),
    };
    let roots = match adapter
        .resolve_roots(
            workspace_roots,
            AcpSessionKind {
                admin_session: true,
                ephemeral: true,
            },
        )
        .await
    {
        Ok(roots) => roots,
        Err(error) => {
            tracing::debug!("Kiro capacity probe could not resolve a working directory: {error}");
            return BackendCapacityState::Unavailable {
                reason: CapacityUnavailableReason::SourceUnreachable,
            };
        }
    };
    let Some(spec) = adapter.capacity_probe_spec(&roots) else {
        return BackendCapacityState::Unsupported {
            reason: protocol::CapacityUnsupportedReason::ExternalProvider,
        };
    };
    read_capacity_from_spec(&spec).await
}

/// Reads Grok's account capacity with no conversation and no live agent.
///
/// `_x.ai/billing` takes no `sessionId` — it is a connection-scoped account
/// read, unlike `_x.ai/session/usage` — so an ephemeral admin connection
/// answers it. Admin sessions are excluded from `session/list`, so the probe
/// never surfaces as a user-visible conversation, and it sends no prompt, so it
/// spends no tokens.
pub(crate) async fn read_grok_capacity_out_of_band(
    workspace_roots: &[String],
    agent: Option<&protocol::AcpAgentSpec>,
) -> BackendCapacityState {
    let adapter = match agent {
        Some(spec) => adapter_for_spec(spec),
        None => adapter_for_spec(&crate::backend::grok::agent_spec()),
    };
    let deadline = tokio::time::Instant::now() + KIRO_SCHEMA_PROBE_TIMEOUT;
    let (session, _raw_events) =
        match KiroSession::spawn_schema_probe(workspace_roots, adapter, deadline).await {
            Ok(spawned) => spawned,
            Err(error) => {
                tracing::debug!("Grok capacity probe failed to start: {error}");
                return BackendCapacityState::Unavailable {
                    reason: CapacityUnavailableReason::SourceUnreachable,
                };
            }
        };
    let capacity = session.inner.read_grok_capacity().await;
    if tokio::time::timeout(KIRO_SCHEMA_PROBE_SHUTDOWN_TIMEOUT, session.shutdown())
        .await
        .is_err()
    {
        tracing::debug!("Grok capacity probe shutdown timed out");
    }
    capacity
}

pub(crate) async fn probe_session_settings_schema(
    workspace_roots: &[String],
    program_override: Option<String>,
    agent: Option<&protocol::AcpAgentSpec>,
) -> Result<protocol::SessionSettingsSchema, BackendDiscoveryError> {
    let adapter = match agent {
        Some(spec) => adapter_for_spec(spec),
        None => kiro_adapter(program_override),
    };
    let deadline = tokio::time::Instant::now() + KIRO_SCHEMA_PROBE_TIMEOUT;
    let (session, mut raw_events) =
        KiroSession::spawn_schema_probe(workspace_roots, adapter, deadline).await?;
    let handle = session.command_handle();

    let probe_result = await_kiro_stage(Some(deadline), KiroSchemaProbeStage::ModelsList, async {
        handle.execute(SessionCommand::ListModels).await?;
        loop {
            let raw = raw_events
                .recv()
                .await
                .ok_or_else(|| "ACP schema probe ended before ModelsList".to_string())?;
            if raw.get("kind").and_then(Value::as_str) != Some("ModelsList") {
                continue;
            }
            let known_models = raw
                .get("data")
                .and_then(|data| data.get("models"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    "ACP schema probe ModelsList response missing data.models array".to_string()
                })?;
            let (known_modes, known_thought_levels, thought_levels_by_model) = session
                .inner
                .state
                .with(|state| {
                    (
                        state.known_modes.clone(),
                        state.known_thought_levels.clone(),
                        state.thought_levels_by_model.clone(),
                    )
                })
                .await;
            return session_settings_schema_from_known_options(
                known_models,
                &known_modes,
                &known_thought_levels,
                &thought_levels_by_model,
            );
        }
    })
    .await;

    tracing::debug!(
        stage = KiroSchemaProbeStage::Shutdown.label(),
        "ACP schema probe stage started"
    );
    let shutdown_result =
        tokio::time::timeout(KIRO_SCHEMA_PROBE_SHUTDOWN_TIMEOUT, session.shutdown())
            .await
            .map_err(|_| {
                format!(
                    "ACP schema probe stage '{}' timed out",
                    KiroSchemaProbeStage::Shutdown.label()
                )
            });
    if shutdown_result.is_ok() {
        tracing::debug!(
            stage = KiroSchemaProbeStage::Shutdown.label(),
            "ACP schema probe stage completed"
        );
    }

    match (probe_result, shutdown_result) {
        (Ok(schema), Ok(())) => Ok(schema),
        (Ok(_), Err(shutdown_error)) => Err(shutdown_error.into()),
        (Err(probe_error), Ok(())) => Err(probe_error.into()),
        (Err(probe_error), Err(shutdown_error)) => {
            tracing::warn!(
                error = %shutdown_error,
                "ACP schema probe cleanup failed after an earlier probe failure"
            );
            Err(probe_error.into())
        }
    }
}

fn normalize_optional_string(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    value
        .as_str()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(|raw| raw.to_string())
}

pub(crate) fn find_in_path(binary: &str) -> Option<String> {
    process_env::find_executable_in_path(binary).map(|path| path.to_string_lossy().to_string())
}

/// Toolbox-style wrappers often symlink only the primary binary (kiro-cli)
/// without creating links for companion binaries (kiro-cli-chat). Resolve
/// the real install directory by following symlinks, then look for the
/// companion as a sibling.
fn resolve_sibling_binary(known_binary: &str, sibling_name: &str) -> Option<String> {
    let known_path = find_in_path(known_binary)?;
    let real_path = std::fs::canonicalize(&known_path).ok()?;
    let dir = real_path.parent()?;
    let sibling = dir.join(sibling_name);
    if sibling.exists() {
        Some(sibling.to_string_lossy().to_string())
    } else {
        None
    }
}

pub(crate) fn resolve_kiro_chat_binary() -> String {
    if let Some(path) = find_in_path("kiro-cli-chat") {
        return path;
    }
    if let Some(path) = resolve_sibling_binary("kiro-cli", "kiro-cli-chat") {
        return path;
    }
    "kiro-cli-chat".to_string()
}

pub(crate) fn pick_workspace_root(workspace_roots: &[String]) -> Result<String, String> {
    crate::backend::pick_workspace_root(workspace_roots, "Kiro")
}

pub(crate) async fn list_native_sessions(
    adapter: &dyn AcpAgentAdapter,
    workspace_roots: &[String],
) -> Result<Vec<BackendSession>, String> {
    let roots = adapter
        .resolve_roots(
            workspace_roots,
            AcpSessionKind {
                admin_session: true,
                ephemeral: true,
            },
        )
        .await?;
    let (bridge, _inbound) = AcpBridge::spawn(adapter.spawn_spec(&roots)?).await?;
    let result = async {
        let init = bridge
            .request("initialize", acp_initialize_params(adapter))
            .await?;
        let mut caps = parse_capabilities(&init);
        adapter.normalize_capabilities(&mut caps);
        if !caps.session_list {
            return Err("ACP agent did not advertise session listing".into());
        }
        authenticate_if_required(&bridge, &caps, adapter)
            .await
            .map_err(String::from)?;
        list_acp_pages(&bridge, &roots.scope_root, adapter.backend_kind()).await
    }
    .await;
    bridge.shutdown().await;
    result
}

async fn list_acp_pages(
    bridge: &AcpBridge,
    workspace_root: &str,
    kind: BackendKind,
) -> Result<Vec<BackendSession>, String> {
    let mut seen = HashSet::new();
    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;

    loop {
        let mut params = json!({});
        if !workspace_root.is_empty() {
            params["cwd"] = Value::String(
                tyde_process_env::launch::WorkspacePath::host(workspace_root)?
                    .execution_string()?,
            );
        }
        if let Some(cursor) = &cursor {
            params["cursor"] = Value::String(cursor.clone());
        }

        let response = bridge.request("session/list", params).await?;
        let page_sessions = response
            .get("sessions")
            .and_then(Value::as_array)
            .ok_or("ACP session/list response missing sessions")?;
        for (index, session) in page_sessions.iter().enumerate() {
            let entry = acp_session_info_to_backend_session(session, kind).ok_or_else(|| {
                format!(
                    "Invalid ACP session identity on page {}, row {}",
                    seen.len() + 1,
                    index + 1
                )
            })?;
            sessions.push(entry);
        }

        match response.get("nextCursor") {
            None | Some(Value::Null) => return Ok(sessions),
            Some(Value::String(next)) if !next.is_empty() && seen.insert(next.clone()) => {
                cursor = Some(next.clone());
            }
            _ => return Err("ACP session listing returned an invalid or repeated cursor".into()),
        }
    }
}

/// Maps one ACP `SessionInfo` onto Tyde's `BackendSession`.
///
/// `sessionId` is the only required field. `updatedAt` is ISO 8601 in the
/// spec; the spec carries no created-at or token count, so those stay unset
/// instead of being invented from the timestamp we do have.
///
/// `resumable` is reported as true because `session/list` exists to enumerate
/// sessions for resuming. An agent that lists a session it cannot load is
/// misbehaving, and `session/load` reports that at the point it happens.
fn acp_session_info_to_backend_session(
    info: &Value,
    backend_kind: BackendKind,
) -> Option<BackendSession> {
    let session_id = info
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let cwd = info
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty());
    let updated_at_ms = info
        .get("updatedAt")
        .and_then(Value::as_str)
        .and_then(parse_iso8601_to_unix_ms);

    Some(BackendSession {
        id: SessionId(session_id.to_string()),
        backend_kind,
        workspace_roots: cwd.map(|cwd| vec![cwd.to_string()]).unwrap_or_default(),
        title: info
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string),
        token_count: None,
        created_at_ms: None,
        updated_at_ms,
        resumable: true,
    })
}

pub(crate) fn parse_iso8601_to_unix_ms(s: &str) -> Option<u64> {
    let utc = s.trim().strip_suffix('Z').unwrap_or(s.trim());
    let (date, time) = utc.split_once('T')?;
    let mut dp = date.splitn(3, '-');
    let y: u64 = dp.next()?.parse().ok()?;
    let m: u64 = dp.next()?.parse().ok()?;
    let d: u64 = dp.next()?.parse().ok()?;
    let (hms, _frac) = time.split_once('.').unwrap_or((time, ""));
    let mut tp = hms.splitn(3, ':');
    let h: u64 = tp.next()?.parse().ok()?;
    let min: u64 = tp.next()?.parse().ok()?;
    let sec: u64 = tp.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let month_days: [u64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut days: u64 = 0;
    for yr in 1970..y {
        days += if yr.is_multiple_of(4) && (!yr.is_multiple_of(100) || yr.is_multiple_of(400)) {
            366
        } else {
            365
        };
    }
    for mo in 1..m {
        days += month_days.get((mo - 1) as usize).copied().unwrap_or(30);
        if mo == 2 && y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) {
            days += 1;
        }
    }
    days += d.saturating_sub(1);
    Some((days * 86400 + h * 3600 + min * 60 + sec) * 1000)
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0))
        .as_millis() as u64
}

fn map_grok_capacity(response: &Value) -> Result<CapacityReport, CapacityUnavailableReason> {
    let config = response
        .get("config")
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let period = config.get("currentPeriod");
    let period_type = period
        .and_then(|period| period.get("type"))
        .and_then(Value::as_str);
    let observed_at_ms = unix_now_ms();
    let period_stamp = |field| {
        period?
            .get(field)?
            .as_str()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .and_then(|stamp| u64::try_from(stamp.timestamp_millis()).ok())
    };
    let percent = match config.get("creditUsagePercent") {
        Some(value) => value
            .as_f64()
            .filter(|percent| (0.0..=100.0).contains(percent)),
        // Grok omits the proto3 zero scalar on its unified credits snapshot.
        // An absent scalar on a legacy, partial or expired config is not zero.
        None if config.get("isUnifiedBillingUser").and_then(Value::as_bool) == Some(true)
            && config.get("used").is_none()
            && config.get("monthlyLimit").is_none()
            && matches!(
                period_type,
                Some("USAGE_PERIOD_TYPE_WEEKLY" | "USAGE_PERIOD_TYPE_MONTHLY")
            )
            && period_stamp("start").is_some_and(|start| start <= observed_at_ms)
            && period_stamp("end").is_some_and(|end| observed_at_ms < end) =>
        {
            Some(0.0)
        }
        None => None,
    }
    .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let used_percent = percent.round() as u8;
    let (bucket, label) = match period_type {
        Some("USAGE_PERIOD_TYPE_WEEKLY") => ("weekly", "weekly limit"),
        Some("USAGE_PERIOD_TYPE_MONTHLY") => ("monthly", "monthly limit"),
        _ => ("subscription", "subscription limit"),
    };
    let reset_at_ms = period
        .and_then(|period| period.get("end"))
        .and_then(Value::as_str)
        .or_else(|| config.get("billingPeriodEnd").and_then(Value::as_str))
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
        .and_then(|stamp| u64::try_from(stamp.timestamp_millis()).ok());
    let plan = response
        .get("subscription_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty() && plan.len() <= 128)
        .map(|plan| CapacityPlanLabel {
            label: plan.to_owned(),
        });

    Ok(CapacityReport {
        retired_buckets: Vec::new(),
        source: CapacitySource::GrokBilling,
        observed_at_ms: Some(observed_at_ms),
        plan,
        buckets: vec![CapacityBucket {
            id: CapacityBucketId::Grok {
                bucket: bucket.to_owned(),
            },
            label: label.to_owned(),
            measure: CapacityMeasure::UsedPercent {
                used_percent,
                remaining_percent: 100 - used_percent,
                provenance: ValueProvenance {
                    vendor_reported: true,
                },
            },
            scope: CapacityScope::Account,
            window: CapacityWindow::NotReported,
            reset: reset_at_ms
                .map(|at_ms| CapacityReset::At { at_ms })
                .unwrap_or(CapacityReset::NotReported),
            status: None,
        }],
        coverage: CapacityCoverage::RepresentativeBucketOnly,
    })
}

fn map_kiro_capacity(capture: &str) -> Result<CapacityReport, CapacityUnavailableReason> {
    let clean = strip_ansi_and_controls(capture);
    let lines = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let plan = lines
        .iter()
        .find_map(|line| {
            let (label, value) = line.split_once(':')?;
            label.eq_ignore_ascii_case("plan").then(|| value.trim())
        })
        .or_else(|| {
            lines.iter().find_map(|line| {
                line.to_ascii_lowercase()
                    .starts_with("estimated usage")
                    .then(|| line.rsplit('|').next().map(str::trim))
                    .flatten()
            })
        });
    let plan = match plan {
        Some(value)
            if !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control) =>
        {
            Some(CapacityPlanLabel {
                label: value.to_string(),
            })
        }
        Some(_) => return Err(CapacityUnavailableReason::MalformedReport),
        None => None,
    };

    let reported_percent = lines.iter().find_map(|line| {
        line.split_whitespace().find_map(|token| {
            token
                .trim_matches(|ch: char| !ch.is_ascii_digit() && ch != '.' && ch != '%')
                .strip_suffix('%')
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|value| (0.0..=100.0).contains(value))
        })
    });
    let covered = kiro_covered_credits(&clean);
    let percent = reported_percent.or_else(|| {
        covered.and_then(|(used, total)| (total > 0.0).then_some((used / total) * 100.0))
    });
    let Some(percent) = percent else {
        return Err(CapacityUnavailableReason::MalformedReport);
    };
    let used_percent = percent.round().clamp(0.0, 100.0) as u8;
    tracing::debug!(
        plan_reported = plan.is_some(),
        exact_percent_reported = reported_percent.is_some(),
        covered_totals_reported = covered.is_some(),
        used_percent,
        "Parsed Kiro subscription capacity"
    );
    Ok(CapacityReport {
        retired_buckets: Vec::new(),
        source: CapacitySource::KiroUsageCommand,
        observed_at_ms: None,
        plan,
        buckets: vec![CapacityBucket {
            id: CapacityBucketId::Kiro {
                bucket: "credits".to_string(),
            },
            label: "plan credits".to_string(),
            measure: match covered {
                Some((used, limit)) => CapacityMeasure::CreditUsage {
                    used: format_capacity_decimal(used),
                    limit: format_capacity_decimal(limit),
                    used_percent,
                    remaining_percent: 100 - used_percent,
                    provenance: ValueProvenance {
                        vendor_reported: reported_percent.is_some(),
                    },
                },
                None => CapacityMeasure::UsedPercent {
                    used_percent,
                    remaining_percent: 100 - used_percent,
                    provenance: ValueProvenance {
                        vendor_reported: true,
                    },
                },
            },
            scope: CapacityScope::Account,
            window: CapacityWindow::NotReported,
            reset: CapacityReset::NotReported,
            status: None,
        }],
        coverage: CapacityCoverage::RepresentativeBucketOnly,
    })
}

fn format_capacity_decimal(value: f64) -> String {
    let formatted = format!("{value:.6}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

fn kiro_covered_credits(input: &str) -> Option<(f64, f64)> {
    let normalized = input.replace(',', "");
    let lower = normalized.to_ascii_lowercase();
    let covered = lower.find("covered in plan")?;
    let prefix = &normalized[..covered];
    let separator = prefix.to_ascii_lowercase().rfind(" of ")?;
    let used = numeric_tokens(&prefix[..separator]).pop()?.parse().ok()?;
    let total = numeric_tokens(&prefix[separator + 4..])
        .into_iter()
        .next()?
        .parse()
        .ok()?;
    Some((used, total))
}

fn numeric_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in input.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> Result<bool, String> {
    let pid = libc::pid_t::try_from(pid)
        .map_err(|_| "invalid session lock process identifier".to_owned())?;
    if pid <= 0 {
        return Err("invalid session lock process identifier".to_owned());
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(format!("query session lock process: {error}")),
    }
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> Result<bool, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(code) if code == ERROR_INVALID_PARAMETER as i32 => Ok(false),
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => Ok(true),
            _ => Err(format!("query session lock process: {error}")),
        };
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    let mut status = 0;
    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut status) } == 0 {
        return Err(format!(
            "read session lock process status: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(status == 259)
}

pub(crate) async fn clear_local_kiro_session_lock(session_id: &str) -> Result<(), String> {
    let sessions_dir = resolve_local_kiro_sessions_dir()?;
    let lock_path = sessions_dir.join(format!("{session_id}.lock"));
    if !lock_path.exists() {
        return Ok(());
    }
    let content = match tokio::fs::read_to_string(&lock_path).await {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };
    if let Ok(pid) = content.trim().parse::<u32>()
        && is_pid_alive(pid)?
    {
        return Ok(());
    }
    tokio::fs::remove_file(&lock_path)
        .await
        .map_err(|err| format!("Failed to remove stale lock {}: {err}", lock_path.display()))?;
    Ok(())
}

pub(crate) async fn delete_local_kiro_session(session_id: &str) -> Result<(), String> {
    let sessions_dir = resolve_local_kiro_sessions_dir()?;
    for ext in &["json", "jsonl", "lock"] {
        let path = sessions_dir.join(format!("{session_id}.{ext}"));
        if path.exists() {
            tokio::fs::remove_file(&path)
                .await
                .map_err(|err| format!("Failed to delete {}: {err}", path.display()))?;
        }
    }
    Ok(())
}

pub(crate) async fn load_local_kiro_sessions() -> Result<Vec<(String, Value)>, String> {
    let dir = resolve_local_kiro_sessions_dir()?;
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    let mut entries = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| format!("Failed to read kiro sessions directory: {e:?}"))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| format!("Failed to read directory entry: {e:?}"))?
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let session_id = match path.file_stem().and_then(|s| s.to_str()) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => continue,
        };
        let content = match tokio::fs::read_to_string(&path).await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(
                    "Skipping unreadable kiro session file {}: {e:?}",
                    path.display()
                );
                continue;
            }
        };
        let metadata: Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(
                    "Skipping unparseable kiro session file {}: {e:?}",
                    path.display()
                );
                continue;
            }
        };
        result.push((session_id, metadata));
    }
    Ok(result)
}

pub(crate) fn extract_session_title(metadata: &Value) -> String {
    metadata
        .get("title")
        .or_else(|| {
            metadata
                .get("conversation_metadata")
                .and_then(|cm| cm.get("title"))
        })
        .or_else(|| metadata.get("name"))
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("Kiro Session")
        .to_string()
}

pub(crate) fn extract_session_timestamp(metadata: &Value) -> u64 {
    let ts_field = metadata
        .get("updatedAt")
        .or_else(|| metadata.get("updated_at"))
        .or_else(|| metadata.get("createdAt"))
        .or_else(|| metadata.get("created_at"));
    if let Some(s) = ts_field.and_then(Value::as_str)
        && let Some(ms) = parse_iso8601_to_unix_ms(s)
    {
        return ms;
    }
    ts_field.and_then(Value::as_u64).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Backend trait implementation
// ---------------------------------------------------------------------------

use protocol::{
    AgentInput, BackendKind, ChatEvent, ChatMessage, MessageSender, SessionId, SpawnCostHint,
    StreamEndData, StreamStartData, StreamTextDeltaData,
};

use crate::backend::{
    Backend, BackendCompactionCapability, BackendEvent, BackendSession, BackendSpawnConfig,
    EventStream, protocol_images_to_attachments, resolve_settings as resolve_backend_settings,
    session_settings_to_json,
};

const BACKEND_AGENT_NAME: &str = "kiro";

pub struct KiroBackend {
    command_handle: KiroCommandHandle,
    input_tx: mpsc::UnboundedSender<AgentInput>,
    interrupt_tx: mpsc::UnboundedSender<()>,
    session_id: Arc<std::sync::Mutex<Option<SessionId>>>,
}

struct KiroStartupTaskGuard(Option<tokio::task::AbortHandle>);

impl KiroStartupTaskGuard {
    fn new(task: &tokio::task::JoinHandle<()>) -> Self {
        Self(Some(task.abort_handle()))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KiroStartupTaskGuard {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

pub(crate) fn kiro_cost_hint_defaults(cost_hint: SpawnCostHint) -> protocol::SessionSettingsValues {
    match cost_hint {
        SpawnCostHint::Low | SpawnCostHint::Medium | SpawnCostHint::High => {
            protocol::SessionSettingsValues::default()
        }
    }
}

pub(crate) fn resolve_session_settings(
    config: &BackendSpawnConfig,
) -> protocol::SessionSettingsValues {
    resolve_backend_settings(
        config,
        &KiroBackend::session_settings_schema(),
        kiro_cost_hint_defaults,
    )
}

fn resolve_agent_session_settings(config: &BackendSpawnConfig) -> protocol::SessionSettingsValues {
    match config.acp_agent.as_ref().map(|agent| agent.adapter) {
        Some(protocol::AcpAdapterId::Grok) => {
            crate::backend::grok::resolve_session_settings(config)
        }
        Some(protocol::AcpAdapterId::Opencode) => {
            crate::backend::opencode::resolve_session_settings(config)
        }
        Some(protocol::AcpAdapterId::Antigravity) => {
            crate::backend::antigravity::resolve_session_settings(config)
        }
        _ => resolve_session_settings(config),
    }
}

impl KiroBackend {
    /// `Backend::steer` for an agent that takes a `session/prompt` sent during
    /// a turn into that turn. ACP does not define this, so each backend whose
    /// agent does it opts in.
    pub(crate) async fn steer_with_prompt(&self, payload: SendMessagePayload) -> SteerOutcome {
        self.command_handle.inner.steer(payload).await
    }
}

impl Backend for KiroBackend {
    async fn relocate_stopped_session(
        _session_id: &SessionId,
        _relocation: &crate::backend::BackendSessionRelocation,
    ) -> Result<(), String> {
        // ACP `session/load` finds the session by its id alone.
        Ok(())
    }

    fn reserved_launch_profile_error(id: &protocol::LaunchProfileId) -> Option<String> {
        (id.0 == protocol::KIRO_LAUNCH_PROFILE_ID)
            .then(|| format!("launch profile {id} conflicts with the built-in Kiro agent profile"))
    }

    fn validate_launch_config(
        id: &protocol::LaunchProfileId,
        config: Option<&protocol::AcpAgentSpec>,
    ) -> Result<(), String> {
        let Some(spec) = config else {
            return Err(format!(
                "launch profile {id} targets the ACP backend but has no agent command configured"
            ));
        };
        if spec.adapter == protocol::AcpAdapterId::Bob {
            return Err(format!(
                "launch profile {id} must use the IBM Bob backend, not a custom ACP profile"
            ));
        }
        if spec.adapter == protocol::AcpAdapterId::Stock && spec.command.trim().is_empty() {
            return Err(format!(
                "launch profile {id} must specify the ACP agent command to run"
            ));
        }
        Ok(())
    }

    fn default_launch_profile() -> protocol::LaunchProfile {
        builtin_kiro_launch_profile()
    }

    fn default_launch_config() -> Option<protocol::AcpAgentSpec> {
        Some(builtin_kiro_agent_spec())
    }

    fn discovery_policy() -> crate::backend::DiscoveryPolicy {
        crate::backend::DiscoveryPolicy {
            profile_scope: Some(protocol::LaunchProfileId(
                protocol::KIRO_LAUNCH_PROFILE_ID.to_owned(),
            )),
            ..Default::default()
        }
    }

    fn has_dynamic_session_schema() -> bool {
        true
    }

    async fn discover_in_workspace(
        context: &crate::backend::BackendProbeContext,
    ) -> Result<crate::backend::BackendDiscovery, BackendDiscoveryError> {
        Ok(crate::backend::BackendDiscovery {
            schema: probe_session_settings_schema(
                &context.workspace_roots,
                context.program.clone(),
                context.launch.as_ref(),
            )
            .await?,
            launch_profiles: Vec::new(),
        })
    }

    fn resolve_session_settings(config: &BackendSpawnConfig) -> protocol::SessionSettingsValues {
        resolve_session_settings(config)
    }

    fn builtin_tier_config() -> settings_model::BackendTierConfig {
        settings_model::BackendTierConfig {
            low: kiro_cost_hint_defaults(SpawnCostHint::Low),
            high: kiro_cost_hint_defaults(SpawnCostHint::High),
        }
    }

    async fn read_capacity_out_of_band(
        context: &crate::backend::BackendProbeContext,
    ) -> protocol::BackendCapacityState {
        read_kiro_capacity_out_of_band(
            &context.workspace_roots,
            context.launch.as_ref(),
            context.program.clone(),
        )
        .await
    }

    fn capabilities() -> tyde_agent_adapter::BackendCapabilities {
        // Kiro 2.20.1 acknowledges session/cancel but lets an active shell
        // command finish, so it does not satisfy the interrupt contract.
        [
            tyde_agent_adapter::BackendCapability::ListSessions,
            tyde_agent_adapter::BackendCapability::ResumeSession,
            tyde_agent_adapter::BackendCapability::StatusUpdateText,
            tyde_agent_adapter::BackendCapability::SetWorkspaceRoots,
            tyde_agent_adapter::BackendCapability::RestartInWorkspace,
            tyde_agent_adapter::BackendCapability::SetMultipleWorkspaceRoots,
            tyde_agent_adapter::BackendCapability::ImageInput,
            tyde_agent_adapter::BackendCapability::SessionSettings,
            tyde_agent_adapter::BackendCapability::StartupMcpServers,
            tyde_agent_adapter::BackendCapability::McpErrorResults,
            tyde_agent_adapter::BackendCapability::AgentControlTools,
            tyde_agent_adapter::BackendCapability::WorkspaceInstructions,
            tyde_agent_adapter::BackendCapability::Customization,
            tyde_agent_adapter::BackendCapability::GenericModifyFile,
            tyde_agent_adapter::BackendCapability::GenericReadFiles,
            tyde_agent_adapter::BackendCapability::GenericOtherTool,
            tyde_agent_adapter::BackendCapability::RetryTelemetry,
            tyde_agent_adapter::BackendCapability::TaskUpdates,
            tyde_agent_adapter::BackendCapability::TaskListReplacement,
            tyde_agent_adapter::BackendCapability::TaskListClear,
            tyde_agent_adapter::BackendCapability::GenericWebSearch,
            tyde_agent_adapter::BackendCapability::GenericViewImage,
            tyde_agent_adapter::BackendCapability::CapacityTelemetry,
            tyde_agent_adapter::BackendCapability::OutOfBandCapacity,
            tyde_agent_adapter::BackendCapability::SlashCommands,
        ]
        .into()
    }

    fn session_settings_schema() -> protocol::SessionSettingsSchema {
        protocol::SessionSettingsSchema {
            model_resolutions: Default::default(),
            backend_kind: BackendKind::Kiro,
            fields: [("model", "Model"), ("mode", "Mode")]
                .into_iter()
                .map(|(key, label)| protocol::SessionSettingField {
                    key: key.to_string(),
                    label: label.to_string(),
                    description: None,
                    use_slider: false,
                    select_options_by_setting: None,
                    field_type: protocol::SessionSettingFieldType::Select {
                        options: Vec::new(),
                        default: None,
                        nullable: true,
                    },
                })
                .collect(),
        }
    }

    fn compaction_capability(&self) -> BackendCompactionCapability {
        self.command_handle.inner.compaction_capability()
    }

    async fn begin_compaction(
        &self,
        request: crate::backend::BackendCompactionRequest,
    ) -> crate::backend::BackendCompactionStart {
        self.command_handle.inner.begin_compaction(request).await
    }

    async fn spawn_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), String> {
        let initial_origin = initial_input.origin;
        let initial_message = initial_input.message;
        let initial_images = protocol_images_to_attachments(initial_input.images);
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<AgentInput>();
        let (interrupt_tx, mut interrupt_rx) = mpsc::unbounded_channel::<()>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let events_tx_task = events_tx.clone();
        let session_id = Arc::new(std::sync::Mutex::new(None));
        let session_id_task = Arc::clone(&session_id);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<KiroCommandHandle, String>>();
        let initial_emitter = config.subagent_emitter.clone();

        let startup_task = crate::backend::subprocess::spawn(async move {
            let mut ready_tx: Option<oneshot::Sender<Result<KiroCommandHandle, String>>> =
                Some(ready_tx);
            let (session, mut raw_events) = match KiroSession::spawn_for_agent(
                &workspace_roots,
                config.acp_agent.as_ref(),
                None,
                None,
                &config.startup_mcp_servers,
                &config.resolved_spawn_config,
                config
                    .acp_agent
                    .as_ref()
                    .filter(|spec| spec.adapter == protocol::AcpAdapterId::Antigravity)
                    .and_then(|_| config.backend_storage.root(BackendKind::Antigravity)),
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    tracing::error!("Failed to spawn ACP session: {err}");
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(format!("Failed to spawn ACP session: {err}")));
                    }
                    return;
                }
            };
            let initialized_session_id = session
                .inner
                .state
                .with(|state| state.session_id.clone())
                .await;
            *session_id_task
                .lock()
                .expect("kiro session_id mutex poisoned") = Some(SessionId(initialized_session_id));

            let handle = session.command_handle();
            let resolved_settings = resolve_agent_session_settings(&config);
            if !resolved_settings.0.is_empty()
                && let Err(err) = handle
                    .execute(SessionCommand::UpdateSettings {
                        settings: session_settings_to_json(&resolved_settings),
                        persist: false,
                    })
                    .await
            {
                tracing::error!("Failed to configure ACP session: {err}");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(format!("Failed to configure ACP session: {err}")));
                }
                session.shutdown().await;
                return;
            }
            if let Some(emitter) = initial_emitter {
                session.set_subagent_emitter(emitter).await;
            }
            // The initial prompt is accepted before the caller can steer it.
            handle
                .inner
                .state
                .apply(|state| state.prompt_steering.accepted_inputs += 1);
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Ok(handle.clone()));
            }

            let events_tx_forward = events_tx_task.clone();
            let mut forward_task = crate::backend::subprocess::spawn(async move {
                while let Some(raw) = raw_events.recv().await {
                    if let Some(event) = map_kiro_value_to_backend_event(&raw)
                        && events_tx_forward.send(event).is_err()
                    {
                        return;
                    }
                }
            });

            let (command_error_tx, mut command_error_rx) = mpsc::unbounded_channel::<String>();
            let initial_handle = handle.clone();
            let initial_command_error_tx = command_error_tx.clone();
            crate::backend::subprocess::spawn(async move {
                let result = initial_handle
                    .execute(SessionCommand::SendMessage {
                        origin: initial_origin,
                        message: initial_message,
                        images: initial_images,
                    })
                    .await;
                initial_handle
                    .inner
                    .state
                    .apply(|state| state.prompt_steering.input_finished());
                if let Err(err) = result {
                    let _ = initial_command_error_tx
                        .send(format!("Failed to send initial ACP prompt: {err}"));
                }
            });

            let mut forwarder_finished = false;
            loop {
                tokio::select! {
                    result = &mut forward_task => {
                        forwarder_finished = true;
                        if result.is_err() {
                            tracing::error!("ACP output forwarder failed");
                        }
                        break;
                    }
                    maybe_error = command_error_rx.recv() => {
                        let Some(error) = maybe_error else {
                            break;
                        };
                        tracing::error!("{error}");
                        break;
                    }
                    input = input_rx.recv() => {
                        let Some(input) = input else { break };
                        match input {
                            AgentInput::SendMessage(payload) => {
                                let handle = handle.clone();
                                let command_error_tx = command_error_tx.clone();
                                crate::backend::subprocess::spawn(async move {
                                    let result = handle.handle_follow_up(payload).await;
                                    handle
                                        .inner
                                        .in_flight_prompts
                                        .fetch_sub(1, Ordering::SeqCst);
                                    handle
                                        .inner
                                        .state
                                        .apply(|state| state.prompt_steering.input_finished());
                                    if let Err(err) = result {
                                        let _ = command_error_tx.send(format!(
                                            "Failed to send ACP follow-up prompt: {err}"
                                        ));
                                    }
                                });
                            }
                            AgentInput::UpdateSessionSettings(payload) => {
                                if let Err(err) = handle
                                    .execute(SessionCommand::UpdateSettings {
                                        settings: session_settings_to_json(&payload.values),
                                        persist: false,
                                    })
                                    .await
                                {
                                    tracing::error!("Failed to update ACP session settings: {err}");
                                    break;
                                }
                            }
                            AgentInput::GoalControl(_) | AgentInput::EditQueuedMessage(_)
                            | AgentInput::CancelQueuedMessage(_)
                            | AgentInput::SendQueuedMessageNow(_)
                            | AgentInput::SteerMessage(_) => {
                                panic!(
                                    "queued-message inputs must be handled by the agent actor before reaching the backend"
                                );
                            }
                        }
                    }
                    interrupt = interrupt_rx.recv() => {
                        let Some(()) = interrupt else { break };
                        if let Err(err) = handle.execute(SessionCommand::CancelConversation).await {
                            tracing::error!("Failed to interrupt ACP turn: {err}");
                            break;
                        }
                    }
                }
            }

            session.shutdown().await;
            if !forwarder_finished {
                let _ = forward_task.await;
            }
            drop(events_tx_task);
        });

        let mut startup_guard = KiroStartupTaskGuard::new(&startup_task);
        let command_handle = match ready_rx.await {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err("ACP spawn initialization task ended early".to_string()),
        };
        startup_guard.disarm();

        Ok((
            Self {
                command_handle,
                input_tx,
                interrupt_tx,
                session_id,
            },
            EventStream::new_backend(events_rx),
        ))
    }

    async fn resume_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> Result<(Self, EventStream), String> {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<AgentInput>();
        let (interrupt_tx, mut interrupt_rx) = mpsc::unbounded_channel::<()>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let events_tx_task = events_tx.clone();
        let known_session_id = Arc::new(std::sync::Mutex::new(Some(session_id.clone())));
        let known_session_id_task = Arc::clone(&known_session_id);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<KiroCommandHandle, String>>();
        let initial_emitter = config.subagent_emitter.clone();

        let startup_task = crate::backend::subprocess::spawn(async move {
            let mut ready_tx: Option<oneshot::Sender<Result<KiroCommandHandle, String>>> =
                Some(ready_tx);
            let (session, mut raw_events) = match KiroSession::spawn_for_agent(
                &workspace_roots,
                config.acp_agent.as_ref(),
                Some(&session_id.0),
                None,
                &config.startup_mcp_servers,
                &config.resolved_spawn_config,
                config
                    .acp_agent
                    .as_ref()
                    .filter(|spec| spec.adapter == protocol::AcpAdapterId::Antigravity)
                    .and_then(|_| config.backend_storage.root(BackendKind::Antigravity)),
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    tracing::error!("Failed to spawn ACP resume session: {err}");
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(format!("Failed to spawn ACP resume session: {err}")));
                    }
                    return;
                }
            };

            let handle = session.command_handle();
            if let Err(err) = handle
                .execute(SessionCommand::ResumeSession {
                    session_id: session_id.0.clone(),
                })
                .await
            {
                tracing::error!("Failed to resume ACP session: {err}");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(format!("Failed to resume ACP session: {err}")));
                }
                session.shutdown().await;
                return;
            }
            *known_session_id_task
                .lock()
                .expect("kiro session_id mutex poisoned") = Some(session_id);

            let resolved_settings = resolve_agent_session_settings(&config);
            if !resolved_settings.0.is_empty()
                && let Err(err) = handle
                    .execute(SessionCommand::UpdateSettings {
                        settings: session_settings_to_json(&resolved_settings),
                        persist: false,
                    })
                    .await
            {
                tracing::error!("Failed to configure resumed ACP session: {err}");
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(format!(
                        "Failed to configure resumed ACP session: {err}"
                    )));
                }
                session.shutdown().await;
                return;
            }
            if let Some(emitter) = initial_emitter {
                session.set_subagent_emitter(emitter).await;
            }

            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Ok(handle.clone()));
            }

            let events_tx_forward = events_tx_task.clone();
            let mut forward_task = crate::backend::subprocess::spawn(async move {
                while let Some(raw) = raw_events.recv().await {
                    if let Some(event) = map_kiro_value_to_backend_event(&raw)
                        && events_tx_forward.send(event).is_err()
                    {
                        return;
                    }
                }
            });

            let (command_error_tx, mut command_error_rx) = mpsc::unbounded_channel::<String>();
            let mut forwarder_finished = false;
            loop {
                tokio::select! {
                    result = &mut forward_task => {
                        forwarder_finished = true;
                        if result.is_err() {
                            tracing::error!("ACP output forwarder failed");
                        }
                        break;
                    }
                    maybe_error = command_error_rx.recv() => {
                        let Some(error) = maybe_error else {
                            break;
                        };
                        tracing::error!("{error}");
                        break;
                    }
                    input = input_rx.recv() => {
                        let Some(input) = input else { break };
                        match input {
                            AgentInput::SendMessage(payload) => {
                                let handle = handle.clone();
                                let command_error_tx = command_error_tx.clone();
                                crate::backend::subprocess::spawn(async move {
                                    let result = handle.handle_follow_up(payload).await;
                                    handle
                                        .inner
                                        .in_flight_prompts
                                        .fetch_sub(1, Ordering::SeqCst);
                                    handle
                                        .inner
                                        .state
                                        .apply(|state| state.prompt_steering.input_finished());
                                    if let Err(err) = result {
                                        let _ = command_error_tx.send(format!(
                                            "Failed to send resumed ACP follow-up prompt: {err}"
                                        ));
                                    }
                                });
                            }
                            AgentInput::UpdateSessionSettings(payload) => {
                                if let Err(err) = handle
                                    .execute(SessionCommand::UpdateSettings {
                                        settings: session_settings_to_json(&payload.values),
                                        persist: false,
                                    })
                                    .await
                                {
                                    tracing::error!("Failed to update resumed ACP session settings: {err}");
                                    break;
                                }
                            }
                            AgentInput::GoalControl(_) | AgentInput::EditQueuedMessage(_)
                            | AgentInput::CancelQueuedMessage(_)
                            | AgentInput::SendQueuedMessageNow(_)
                            | AgentInput::SteerMessage(_) => {
                                panic!(
                                    "queued-message inputs must be handled by the agent actor before reaching the backend"
                                );
                            }
                        }
                    }
                    interrupt = interrupt_rx.recv() => {
                        let Some(()) = interrupt else { break };
                        if let Err(err) = handle.execute(SessionCommand::CancelConversation).await {
                            tracing::error!("Failed to interrupt resumed ACP turn: {err}");
                            break;
                        }
                    }
                }
            }

            session.shutdown().await;
            if !forwarder_finished {
                let _ = forward_task.await;
            }
            drop(events_tx_task);
        });

        let mut startup_guard = KiroStartupTaskGuard::new(&startup_task);
        let command_handle = match ready_rx.await {
            Ok(Ok(handle)) => handle,
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err("ACP resume initialization task ended early".to_string()),
        };
        startup_guard.disarm();

        Ok((
            Self {
                command_handle,
                input_tx,
                interrupt_tx,
                session_id: known_session_id,
            },
            EventStream::new_backend(events_rx),
        ))
    }

    async fn fork_in_workspace(
        _workspace_roots: Vec<String>,
        _config: BackendSpawnConfig,
        _from_session_id: SessionId,
        _initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), BackendStartupError> {
        Err(BackendStartupError::unsupported(
            backend_fork_unsupported_message(BackendKind::Kiro),
        ))
    }

    async fn list_sessions_in_workspace(
        context: &crate::backend::BackendProbeContext,
    ) -> Result<Vec<BackendSession>, String> {
        let adapter = context
            .launch
            .as_ref()
            .map_or_else(|| kiro_adapter(context.program.clone()), adapter_for_spec);
        let mut sessions = adapter.list_sessions().await?;
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
        Ok(sessions)
    }

    async fn update_session_settings(
        &mut self,
        payload: protocol::SetSessionSettingsPayload,
    ) -> Result<(), String> {
        self.command_handle
            .execute(SessionCommand::UpdateSettings {
                settings: session_settings_to_json(&payload.values),
                persist: false,
            })
            .await
    }

    #[cfg(feature = "test-support")]
    async fn native_process_id_for_test(&self) -> Result<u32, String> {
        self.command_handle
            .inner
            .bridge
            .native_process_id_for_test()
            .await
    }

    fn workspace_relocation_wake(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        Some(self.command_handle.inner.relocation_wake.subscribe())
    }

    fn set_workspace_roots(
        &mut self,
        workspace_roots: Vec<String>,
    ) -> impl std::future::Future<Output = Result<(), crate::backend::WorkspaceRelocationError>>
    + Send
    + 'static {
        let inner = self.command_handle.inner.clone();
        async move { inner.set_workspace_roots(workspace_roots).await }
    }

    async fn read_session_settings(&self) -> Result<protocol::SessionSettingsValues, String> {
        let kind = self.command_handle.inner.adapter.backend_kind();
        self.command_handle
            .inner
            .state
            .with(move |state| {
                crate::backend::session_settings_from_json(acp_settings_json(state, kind))
            })
            .await
    }

    async fn send(&self, input: AgentInput) -> bool {
        if self
            .command_handle
            .inner
            .shutting_down
            .load(Ordering::Acquire)
        {
            return false;
        }
        match input {
            input @ AgentInput::SendMessage(_) => {
                self.command_handle
                    .inner
                    .in_flight_prompts
                    .fetch_add(1, Ordering::SeqCst);
                self.command_handle
                    .inner
                    .state
                    .apply(|state| state.prompt_steering.accepted_inputs += 1);
                if self.input_tx.send(input).is_ok() {
                    true
                } else {
                    self.command_handle
                        .inner
                        .in_flight_prompts
                        .fetch_sub(1, Ordering::SeqCst);
                    self.command_handle
                        .inner
                        .state
                        .apply(|state| state.prompt_steering.input_finished());
                    false
                }
            }
            input @ AgentInput::UpdateSessionSettings(_) => self.input_tx.send(input).is_ok(),
            AgentInput::GoalControl(_)
            | AgentInput::EditQueuedMessage(_)
            | AgentInput::CancelQueuedMessage(_)
            | AgentInput::SendQueuedMessageNow(_)
            | AgentInput::SteerMessage(_) => {
                panic!(
                    "queued-message inputs must be handled by the agent actor before reaching the backend"
                );
            }
        }
    }

    async fn interrupt(&self) -> bool {
        self.interrupt_tx.send(()).is_ok()
    }

    async fn shutdown(self) {
        drop(self);
    }

    fn session_id(&self) -> SessionId {
        self.session_id
            .lock()
            .expect("kiro session_id mutex poisoned")
            .clone()
            .expect("kiro session_id not initialized")
    }
}

fn map_kiro_value_to_chat_event(value: &Value) -> Option<ChatEvent> {
    if let Ok(event) = serde_json::from_value::<ChatEvent>(value.clone()) {
        return Some(event);
    }

    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match kind {
        "Error" => Some(ChatEvent::MessageAdded(ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: None,
            timestamp: unix_now_ms(),
            sender: MessageSender::Error,
            content: value.get("data")?.as_str()?.to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        })),
        "StreamStart" => {
            let data = value.get("data").unwrap_or(&Value::Null);
            Some(ChatEvent::StreamStart(StreamStartData {
                agent: data
                    .get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or(BACKEND_AGENT_NAME)
                    .to_string(),
                model: data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string()),
            }))
        }
        "StreamDelta" => {
            let data = value.get("data").unwrap_or(&Value::Null);
            let text = data
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if text.is_empty() {
                return None;
            }
            Some(ChatEvent::StreamDelta(StreamTextDeltaData { text }))
        }
        "StreamEnd" => {
            let data = value.get("data").unwrap_or(&Value::Null);
            let msg = data.get("message").unwrap_or(&Value::Null);
            let content = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let model = msg
                .get("model_info")
                .or_else(|| msg.get("modelInfo"))
                .and_then(|v| v.get("model"))
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            Some(ChatEvent::StreamEnd(StreamEndData {
                message: ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: msg
                        .get("message_id")
                        .or_else(|| msg.get("messageId"))
                        .and_then(Value::as_str)
                        .map(|message_id| ChatMessageId(message_id.to_string())),
                    timestamp: msg
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .unwrap_or_else(unix_now_ms),
                    sender: MessageSender::Assistant {
                        agent: BACKEND_AGENT_NAME.to_string(),
                    },
                    content,
                    reasoning: None,
                    tool_calls: Vec::new(),
                    model_info: model.map(|m| ModelInfo { model: m }),
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                },
            }))
        }
        _ => None,
    }
}

fn grok_compact_method_missing(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("method not found") || error.contains("(code -32601)")
}

fn json_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_u64))
}

fn map_kiro_value_to_backend_event(value: &Value) -> Option<BackendEvent> {
    if value.get("kind").and_then(Value::as_str) == Some("ResumeReplayComplete") {
        return Some(BackendEvent::ResumeReplayComplete(Ok(())));
    }
    match value.get("kind").and_then(Value::as_str) {
        Some("ModelRequestTokenUsage") => serde_json::from_value(value.get("data")?.clone())
            .ok()
            .map(BackendEvent::ModelRequestTokenUsage),
        Some("BackendCompaction") => serde_json::from_value(value.get("data")?.clone())
            .ok()
            .map(BackendEvent::Compaction),
        _ => map_kiro_value_to_chat_event(value).map(BackendEvent::Chat),
    }
}

pub(crate) fn builtin_kiro_agent_spec() -> protocol::AcpAgentSpec {
    protocol::AcpAgentSpec {
        command: String::new(),
        args: vec!["acp".to_owned()],
        cwd: None,
        env: Default::default(),
        adapter: protocol::AcpAdapterId::Kiro,
    }
}

/// The launch-profile entry Tyde synthesizes for the built-in Kiro agent.
///
/// Synthesized rather than seeded into user settings so it cannot be deleted
/// or left stale, matching how named Hermes profiles are handled.
pub(crate) fn builtin_kiro_launch_profile() -> protocol::LaunchProfile {
    protocol::LaunchProfile {
        id: protocol::LaunchProfileId(protocol::KIRO_LAUNCH_PROFILE_ID.to_owned()),
        kind: protocol::LaunchProfileKind::BackendDefault,
        label: "Kiro (ACP)".to_owned(),
        description: Some("Kiro, over the Agent Client Protocol.".to_owned()),
        backend_kind: protocol::BackendKind::Kiro,
        session_settings: protocol::SessionSettingsValues::default(),
    }
}
