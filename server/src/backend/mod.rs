pub mod acp;
/// Transitional alias while the ACP session lifecycle is being generalized:
/// the generic backend still carries Kiro's type names. Removed once the
/// lifecycle no longer names a specific agent.
pub use acp::backend as kiro;
pub mod agent_control_progress;
pub mod antigravity;
pub mod antigravity_stream;
pub mod bob;
pub mod claude;
pub mod claude_skills;
pub mod codex;
pub mod compaction;
pub mod customization;
pub mod grok;
pub(crate) mod handle;
pub mod hermes;
pub mod hermes_config;
pub mod mock;
pub mod muse;
pub mod opencode;
pub mod setup;
pub mod skill_projection;
pub mod subprocess;
pub mod turn_emitter;

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
};

use protocol::{
    AgentErrorCode, AgentInput, BackendAccessMode, BackendConfigFieldType, BackendConfigSchema,
    BackendConfigValues, BackendKind, ChatEvent, CustomAgentId, ImageData, ModelRequestTokenUsage,
    SendMessagePayload, SessionId, SessionSettingField, SessionSettingFieldType,
    SessionSettingValue, SessionSettingsSchema, SessionSettingsValues, SpawnCostHint,
    ToolExecutionOutcome, ToolExecutionResult, ToolRequestType,
};
use serde_json::Value;
use settings_model::BackendTierConfig;
use tokio::sync::mpsc;
use tyde_agent_adapter::{BackendCapabilities, BackendCapability};
use tyde_process_env::launch::ExecutionScope;

use self::subprocess::ImageAttachment;
pub use crate::sub_agent::{SubAgentEmitter, SubAgentHandle};
pub use customization::{ResolvedSkill, ResolvedSpawnConfig, SkillDelivery, SkillSelection};

pub(crate) use compaction::{
    BackendAcceptedCompaction, BackendBindingPrepareError, BackendBindingReadyEvidence,
    BackendCompactionAvailability, BackendCompactionCapability,
    BackendCompactionCapabilityEvidence, BackendCompactionCoordinator,
    BackendCompactionDeferredReason, BackendCompactionEvent, BackendCompactionFailure,
    BackendCompactionFailureKind, BackendCompactionMechanism, BackendCompactionNotDispatchedReason,
    BackendCompactionObservationSource, BackendCompactionProgress, BackendCompactionResult,
    BackendCompactionSuccess, BackendCompactionTerminalEvidence,
    BackendCompactionUnavailableReason, BackendCompactionUnknownReason, BackendCompactionUserFocus,
    BackendCompactionUserFocusProvenance, BackendContextSeed, BackendObservedCompaction,
    PostCompactionTokenCount,
};
pub use compaction::{
    BackendCompactionDispatchState, BackendCompactionMutationState, BackendCompactionRequest,
    BackendCompactionStart,
};

/// Injected whenever a session is handed the agent-control MCP.
pub const AGENT_CONTROL_SPAWN_STEERING: &str = concat!(
    "Use Tyde MCP for cross-backend delegation, never shell CLIs unless explicitly requested. ",
    "For your own backend, native subagents or Tyde are both fine; native agent-count limits ",
    "don't apply to Tyde. Check `tyde_list_launch_options`, then spawn tasks. ",
    "`tyde_send_agent_message` steers into the child's running turn by default (it interrupts ",
    "when its backend can't steer); `interrupt: true` always cancels that turn and sends next. Call `tyde_await_agents` with all pending child IDs: like select, ",
    "it returns when any is ready. Read ready children with `tyde_read_agent`, act on their ",
    "output, then await remaining work. Don't poll or expect injected results.\n",
    "Close your agents when you no longer need them.\n",
    "Work in your assigned Tyde project. When creating a workbench for yourself, use ",
    "`tyde_create_workbench` with `action: \"enter\"`; coordinators use `action: \"create_only\"` ",
    "and spawn workers in its project. Use `tyde_move_to_project` to enter an existing workbench ",
    "or return to its parent before landing and cleanup. Entry is scheduled at the end of ",
    "your current turn: finish immediately, without editing or requesting review; Tyde ",
    "will move your conversation and continue automatically. Never substitute a shell ",
    "directory change for entering a project. Your UI location and reviews follow your project."
);

/// Tyde's own steering for a session holding `startup_mcp_servers`.
///
/// Keyed on the tools themselves rather than on the setting behind them: the
/// host only installs agent control when it is enabled and the agent is under
/// the depth limit, so an agent that cannot spawn is never told to.
pub(crate) fn builtin_steering_for_tools(startup_mcp_servers: &[StartupMcpServer]) -> String {
    let has_agent_control = startup_mcp_servers
        .iter()
        .any(|server| server.name == crate::agent_control_mcp::AGENT_CONTROL_MCP_SERVER_NAME);
    if has_agent_control {
        AGENT_CONTROL_SPAWN_STEERING.to_owned()
    } else {
        String::new()
    }
}

pub(crate) const READ_ONLY_ACCESS_MODE_INSTRUCTIONS: &str = concat!(
    "Backend access mode is read-only (best effort). Treat the workspace as ",
    "read-only: do not create, edit, or delete files, and do not run commands ",
    "that modify files, processes, or external state. You MAY freely inspect ",
    "anything — read files, list directories, and run read-only shell commands ",
    "such as `git status`/`log`/`diff`, `grep`/`rg`, `cat`, `ls`, and ",
    "`find` — to investigate the code. Prefer read/inspection tools; do not ",
    "use write/edit/apply-patch tools. Agent orchestration, including spawning ",
    "and messaging other agents, is allowed."
);

/// Private bridge field used to carry the authoritative MCP result through
/// providers that otherwise flatten `CallToolResult` before reporting it.
pub(crate) const TYDE_MCP_RESULT_ENVELOPE_KEY: &str =
    "__tyde_internal_mcp_call_tool_result_v1_8d6f0f6b9f4c4e1a";

pub(crate) struct NormalizedMcpToolResult {
    pub tool_result: Value,
    pub success: bool,
    pub error: Option<String>,
}

/// Projects an authoritative MCP `CallToolResult` onto Tyde's public tool
/// completion contract. Callers must establish MCP identity before invoking
/// this function; arbitrary opaque tools are not MCP results.
pub(crate) fn normalize_mcp_call_tool_result(raw: &Value) -> NormalizedMcpToolResult {
    let source = find_mcp_call_tool_result(raw).unwrap_or(raw);
    let content = match source.get("content") {
        Some(Value::Array(content)) => Value::Array(content.clone()),
        Some(Value::String(text)) => serde_json::json!([{
            "type": "text",
            "text": text,
        }]),
        Some(other) if !other.is_null() => serde_json::json!([{
            "type": "text",
            "text": other.to_string(),
        }]),
        _ if source.get("result").and_then(Value::as_str).is_some() => serde_json::json!([{
            "type": "text",
            "text": source.get("result").and_then(Value::as_str).unwrap_or_default(),
        }]),
        _ => match source {
            Value::String(text) => serde_json::json!([{
                "type": "text",
                "text": text,
            }]),
            _ => Value::Array(Vec::new()),
        },
    };
    let is_error = source
        .get("isError")
        .or_else(|| source.get("is_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut canonical = serde_json::Map::new();
    canonical.insert("content".to_owned(), content);
    canonical.insert("isError".to_owned(), Value::Bool(is_error));
    for key in ["structuredContent", "_meta"] {
        if let Some(value) = source.get(key).filter(|value| !value.is_null()) {
            canonical.insert(key.to_owned(), value.clone());
        }
    }
    let canonical = Value::Object(canonical);
    if is_error {
        let detail =
            serde_json::to_string_pretty(&canonical).unwrap_or_else(|_| canonical.to_string());
        let short = canonical
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.iter().find_map(|part| part.get("text")))
            .and_then(Value::as_str)
            .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
            .map(|line| line.trim().chars().take(140).collect::<String>())
            .unwrap_or_else(|| "MCP tool execution failed".to_owned());
        NormalizedMcpToolResult {
            tool_result: serde_json::json!({
                "kind": "Error",
                "short_message": short,
                "detailed_message": detail,
            }),
            success: false,
            error: Some("MCP tool returned isError: true".to_owned()),
        }
    } else {
        NormalizedMcpToolResult {
            tool_result: serde_json::json!({
                "kind": "Other",
                "result": canonical,
            }),
            success: true,
            error: None,
        }
    }
}

fn find_mcp_call_tool_result(value: &Value) -> Option<&Value> {
    if let Some(envelope) = value
        .get("structuredContent")
        .and_then(|structured| structured.get(TYDE_MCP_RESULT_ENVELOPE_KEY))
        .filter(|candidate| is_mcp_call_tool_result(candidate))
    {
        return Some(envelope);
    }
    if is_mcp_call_tool_result(value) {
        return Some(value);
    }
    if let Some(result) = value.get("result") {
        if let Some(envelope) = result
            .get("structuredContent")
            .and_then(|structured| structured.get(TYDE_MCP_RESULT_ENVELOPE_KEY))
            .filter(|candidate| is_mcp_call_tool_result(candidate))
        {
            return Some(envelope);
        }
        if is_mcp_call_tool_result(result) {
            return Some(result);
        }
    }
    value
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("Json"))
        .filter(|candidate| is_mcp_call_tool_result(candidate))
}

fn is_mcp_call_tool_result(value: &Value) -> bool {
    value
        .get("content")
        .is_some_and(|content| content.is_array() || content.is_string())
        && value
            .get("isError")
            .or_else(|| value.get("is_error"))
            .is_none_or(Value::is_boolean)
}

pub(crate) fn protocol_images_to_attachments(
    images: Option<Vec<ImageData>>,
) -> Option<Vec<ImageAttachment>> {
    let attachments = images
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, image)| ImageAttachment {
            data: image.data,
            media_type: image.media_type,
            name: format!("image-{}", index + 1),
            size: 0,
        })
        .collect::<Vec<_>>();

    if attachments.is_empty() {
        None
    } else {
        Some(attachments)
    }
}

pub(crate) fn tyde_owned_no_root_cwd(backend: &str) -> Result<String, String> {
    let dir = crate::paths::home_dir()?
        .join(".tyde")
        .join(backend)
        .join("no-root");
    std::fs::create_dir_all(&dir).map_err(|err| {
        format!(
            "Failed to create Tyde-owned no-root cwd '{}': {err}",
            dir.display()
        )
    })?;
    Ok(dir.to_string_lossy().to_string())
}

#[derive(Debug, Clone)]
pub enum SessionCommand {
    SendMessage {
        origin: Option<protocol::MessageOrigin>,
        message: String,
        images: Option<Vec<ImageAttachment>>,
    },
    CancelConversation,
    /// Stop one background command, named by the card it runs on.
    CancelBackgroundTask {
        tool_call_id: String,
    },
    GetSettings,
    ListSessions,
    ResumeSession {
        session_id: String,
    },
    DeleteSession {
        session_id: String,
    },
    ListProfiles,
    SwitchProfile {
        profile_name: String,
    },
    GetModuleSchemas,
    ListModels,
    UpdateSettings {
        settings: Value,
        persist: bool,
    },
}

#[derive(Debug, Clone)]
pub enum StartupMcpTransport {
    Http {
        url: String,
        headers: HashMap<String, String>,
        bearer_token_env_var: Option<String>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
}

#[derive(Debug, Clone)]
pub struct StartupMcpServer {
    pub name: String,
    pub supports_parallel_tool_calls: bool,
    pub transport: StartupMcpTransport,
}

pub(crate) async fn validate_startup_mcp_configuration(
    servers: &[StartupMcpServer],
) -> Result<(), String> {
    for server in servers {
        match &server.transport {
            StartupMcpTransport::Stdio { command, .. } => {
                if command.trim().is_empty() {
                    return Err(format!(
                        "MCP server '{}' has an empty stdio command",
                        server.name
                    ));
                }
            }
            StartupMcpTransport::Http {
                headers,
                bearer_token_env_var,
                ..
            } => {
                validate_http_mcp_configuration(server, headers, bearer_token_env_var.as_deref())?;
            }
        }
    }
    Ok(())
}

fn validate_http_mcp_configuration(
    server: &StartupMcpServer,
    headers: &HashMap<String, String>,
    bearer_token_env_var: Option<&str>,
) -> Result<(), String> {
    for (name, value) in headers {
        reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            format!(
                "MCP server '{}' has invalid HTTP header name '{name}': {error}",
                server.name
            )
        })?;
        reqwest::header::HeaderValue::from_str(value).map_err(|error| {
            format!(
                "MCP server '{}' has an invalid HTTP header value: {error}",
                server.name
            )
        })?;
    }
    if let Some(variable) = bearer_token_env_var
        .map(str::trim)
        .filter(|variable| !variable.is_empty())
    {
        let token = tyde_process_env::launch::environment_var(variable).map_err(|error| {
            format!(
                "MCP server '{}' bearer token environment variable '{variable}' is unavailable: {error}",
                server.name
            )
        })?;
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).map_err(|error| {
            format!(
                "MCP server '{}' bearer token is not a valid HTTP header value: {error}",
                server.name
            )
        })?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendExecutionMode {
    #[default]
    Agent,
    InferenceOnly,
}

#[derive(Debug, Clone)]
pub struct AgentIdentity {
    pub id: String,
    pub description: String,
    pub instructions: String,
}

#[derive(Debug, Clone)]
pub struct BackendSession {
    pub id: SessionId,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub title: Option<String>,
    pub token_count: Option<u64>,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub resumable: bool,
}

fn session_from_metadata(value: &Value, backend_kind: BackendKind) -> Option<BackendSession> {
    Some(BackendSession {
        id: SessionId(value.get("id")?.as_str()?.to_owned()),
        backend_kind,
        workspace_roots: value
            .get("workspace_root")
            .and_then(Value::as_str)
            .filter(|root| !root.is_empty())
            .map(|root| vec![root.to_owned()])
            .unwrap_or_default(),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned),
        token_count: value.get("token_count").and_then(Value::as_u64),
        created_at_ms: value.get("created_at").and_then(Value::as_u64),
        updated_at_ms: value.get("last_modified").and_then(Value::as_u64),
        resumable: true,
    })
}

#[derive(Debug, Clone, Default)]
pub struct BackendStorage {
    roots: HashMap<BackendKind, PathBuf>,
}

impl BackendStorage {
    pub fn new(overrides: HashMap<BackendKind, PathBuf>) -> Result<Self, String> {
        for kind in SUPPORTED_BACKENDS {
            resolve_storage_root(kind, overrides.get(&kind).map(PathBuf::as_path)).map(|_| ())?;
        }
        Ok(Self { roots: overrides })
    }

    pub(crate) fn root(&self, kind: BackendKind) -> Option<&std::path::Path> {
        self.roots.get(&kind).map(PathBuf::as_path)
    }
}

/// One side of a backend restart: the namespace to launch in and the host
/// roots Tyde owns there.
#[derive(Clone)]
pub struct BackendExecutionTarget {
    pub scope: ExecutionScope,
    pub roots: Vec<String>,
}

impl BackendExecutionTarget {
    /// The roots as the backend process sees them inside this target.
    pub fn execution_roots(&self) -> Result<Vec<String>, String> {
        self.scope.run_sync(|| {
            self.roots
                .iter()
                .map(|root| tyde_process_env::launch::WorkspacePath::host(root)?.execution_string())
                .collect()
        })
    }
}

#[derive(Clone)]
pub struct BackendSessionRelocation {
    pub source: BackendExecutionTarget,
    pub destination: BackendExecutionTarget,
}

impl BackendSessionRelocation {
    pub(crate) fn reversed(&self) -> Self {
        Self {
            source: self.destination.clone(),
            destination: self.source.clone(),
        }
    }
}

pub struct RestartedBackend<B> {
    pub backend: B,
    pub events: EventStream,
    pub scope: ExecutionScope,
}

pub(crate) const PROJECT_ENTRY_CANCELLED: &str =
    "Project entry cancelled. Your project is unchanged.";

/// Why the owner wants a restart to stop waiting. Ordered so a later request
/// can only raise it: Stop abandons the destination but still resumes the
/// source, Close leaves the session stopped in its source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackendRestartCancel {
    #[default]
    None,
    Restore,
    Abandon,
}

/// `Refused` and `Restored` leave the conversation usable in its source;
/// `Abandoned` leaves it stopped there because its owner is closing; `Lost`
/// means no process could be resumed anywhere.
pub enum BackendRestartOutcome<B, R> {
    Refused {
        backend: R,
        error: String,
    },
    Moved(RestartedBackend<B>),
    Restored {
        binding: RestartedBackend<B>,
        error: String,
    },
    Abandoned,
    Lost(String),
}

pub type BackendRestartCommit =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

#[derive(Debug, Clone)]
pub struct BackendSpawnConfig {
    pub execution_mode: BackendExecutionMode,
    pub context_bootstrap: bool,
    pub cost_hint: Option<SpawnCostHint>,
    pub custom_agent_id: Option<CustomAgentId>,
    pub startup_mcp_servers: Vec<StartupMcpServer>,
    pub session_settings: Option<SessionSettingsValues>,
    /// Installed provider version reported by the host's setup probe.
    pub provider_version: Option<String>,
    /// Resolved Antigravity conversation store used by both ordinary and
    /// prepared replacement bindings.
    pub backend_storage: BackendStorage,
    /// Host-level deep configuration for this backend (see
    /// [`protocol::BackendConfigSchema`]). Empty when unconfigured.
    pub backend_config: BackendConfigValues,
    /// Which ACP agent this session runs, resolved from its launch profile.
    /// Only meaningful for [`BackendKind::Kiro`]; `None` there means the
    /// built-in Kiro agent, which keeps sessions recorded before ACP profiles
    /// existed working.
    pub acp_agent: Option<protocol::AcpAgentSpec>,
    /// Where this session's sub-agent spawns and capacity reports go. It is
    /// part of the spawn config so it is live before the launch turn starts.
    pub subagent_emitter: Option<Arc<dyn crate::sub_agent::SubAgentEmitter>>,
    /// Test support: the scripted launch the host reserved for this start of
    /// the mock backend. Real backends ignore it.
    pub(crate) mock_launch: Option<mock::MockLaunch>,
    pub resolved_spawn_config: ResolvedSpawnConfig,
}

impl Default for BackendSpawnConfig {
    fn default() -> Self {
        Self {
            execution_mode: BackendExecutionMode::default(),
            context_bootstrap: false,
            cost_hint: None,
            custom_agent_id: None,
            startup_mcp_servers: Vec::new(),
            session_settings: None,
            provider_version: None,
            backend_storage: BackendStorage::default(),
            backend_config: BackendConfigValues::default(),
            acp_agent: None,
            subagent_emitter: None,
            mock_launch: None,
            resolved_spawn_config: ResolvedSpawnConfig::for_backend_session(),
        }
    }
}

impl BackendSpawnConfig {
    pub fn tools_disabled(&self) -> bool {
        self.context_bootstrap || self.execution_mode == BackendExecutionMode::InferenceOnly
    }
}

#[derive(Debug, Clone)]
pub enum WorkspaceRelocationError {
    Busy,
    Rejected(String),
    OutcomeUnknown(String),
}

impl std::fmt::Display for WorkspaceRelocationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("The backend must finish its turn and background work before changing workspace roots"),
            Self::Rejected(message) | Self::OutcomeUnknown(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for WorkspaceRelocationError {}

impl WorkspaceRelocationError {
    /// The outcome class, for diagnostics that must not repeat the message.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Rejected(_) => "rejected",
            Self::OutcomeUnknown(_) => "outcome_unknown",
        }
    }
}

/// Output stream from a backend session. The agent actor receives both chat
/// events and backend-only accounting events while independently sending
/// AgentInput through the Backend handle.
#[derive(Debug, Clone)]
pub enum BackendEvent {
    Chat(ChatEvent),
    ModelRequestTokenUsage(ModelRequestTokenUsage),
    Compaction(BackendCompactionEvent),
    /// Exactly one per resume, after all historical replay. History never emits
    /// TypingStatusChanged(true). Prefer emitting this before live events; if a
    /// provider starts earlier, its typing(true) begins an ordered live suffix
    /// with no further history. The actor defers that suffix until this marker
    /// and reduces it before settling resume. Failure terminates startup
    /// instead of admitting a partial replay.
    ResumeReplayComplete(Result<(), String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BackendTranscriptEventMetadata {
    /// Both fields are set only when the adapter can attest an event to an
    /// exact provider item. Provider-internal artifacts must be filtered
    /// before they enter EventStream rather than labeled as public history.
    pub provider_session_id: Option<SessionId>,
    pub provider_event_id: Option<String>,
}

impl BackendTranscriptEventMetadata {
    fn visible_without_provider_identity() -> Self {
        Self {
            provider_session_id: None,
            provider_event_id: None,
        }
    }

    pub(crate) fn visible_provider_event(
        provider_session_id: SessionId,
        provider_event_id: String,
    ) -> Self {
        Self {
            provider_session_id: Some(provider_session_id),
            provider_event_id: Some(provider_event_id),
        }
    }
}

type BackendTranscriptMetadataProjector =
    Arc<dyn Fn(&ChatEvent) -> BackendTranscriptEventMetadata + Send + Sync>;

#[derive(Debug)]
pub(crate) enum AdapterEvent {
    Public(Box<BackendEvent>),
    ResolvedToolRequest {
        request: Box<protocol::ToolRequest>,
        execution_name: String,
        execution_arguments: Value,
    },
}

#[derive(Clone)]
pub(crate) struct AdapterEventSender(mpsc::UnboundedSender<AdapterEvent>);

impl AdapterEventSender {
    pub(crate) fn send(
        &self,
        event: BackendEvent,
    ) -> Result<(), mpsc::error::SendError<AdapterEvent>> {
        self.0.send(AdapterEvent::Public(Box::new(event)))
    }

    pub(crate) fn resolved_tool_request(
        &self,
        request: protocol::ToolRequest,
        execution_name: String,
        execution_arguments: Value,
    ) -> Result<(), mpsc::error::SendError<AdapterEvent>> {
        self.0.send(AdapterEvent::ResolvedToolRequest {
            request: Box::new(request),
            execution_name,
            execution_arguments,
        })
    }
}

enum EventStreamReceiver {
    Chat(mpsc::UnboundedReceiver<ChatEvent>),
    Backend(mpsc::UnboundedReceiver<BackendEvent>),
    Adapter(mpsc::UnboundedReceiver<AdapterEvent>),
}

/// The longest a run of text deltas is held before it goes out as one event.
///
/// Providers disagree wildly about delta size. Measured on one 1,492-character
/// answer: Codex sends 1.44 characters per delta, Hermes 2.5, Claude 44. So the
/// same answer is roughly 1,000 events from Codex and 34 from Claude, and each
/// event becomes an envelope, a transport frame, a Tauri IPC message and a wasm
/// dispatch. The flood is what puts a client behind the server it is rendering,
/// and a client that is behind acts on a turn that has already moved on — it
/// cancels a turn that already ended, and the cancel then lands on whatever
/// comes next.
///
/// 100ms is 10 emissions a second, which bounds the event rate by wall time
/// rather than by whatever the provider chose. It is chosen for the ceiling on
/// client work, not for how the text looks: mid-stream text is read as it
/// lands, so the difference between 10 and 20 updates a second is not worth
/// halving the headroom that keeps the client level with the server.
const STREAM_DELTA_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(100);

/// `StreamTextDeltaData` carries only its text, so taking a delta apart and
/// putting it back together loses nothing.
fn rebuild_delta(reasoning: bool, text: String) -> BackendEvent {
    let data = protocol::StreamTextDeltaData { text };
    BackendEvent::Chat(if reasoning {
        ChatEvent::StreamReasoningDelta(data)
    } else {
        ChatEvent::StreamDelta(data)
    })
}

/// Text deltas held back, waiting to go out as one event.
struct PendingDelta {
    /// Which kind of delta is buffered. Text and reasoning never coalesce into
    /// each other: they are separate events whose relative order is meaningful,
    /// so a delta of the other kind flushes this one first.
    reasoning: bool,
    text: String,
    deadline: tokio::time::Instant,
}

/// A turn cannot have this many tools open at once; the cap only stops an
/// unmatched request from growing the map without bound.
const OPEN_TOOL_NAME_CAP: usize = 1024;

struct OpenToolCall {
    name: String,
    arguments: Value,
}

pub struct EventStream {
    rx: EventStreamReceiver,
    buffered: VecDeque<BackendEvent>,
    transcript_metadata_projector: Option<BackendTranscriptMetadataProjector>,
    pending_delta: Option<PendingDelta>,
    /// Whether the open response has already had a delta emitted.
    ///
    /// The first one always goes out immediately. What a reader notices is the
    /// answer *starting*; holding that back to fill a window would trade a
    /// visible regression for the fix. Only the flood after it is batched.
    response_started_streaming: bool,
    /// Provider tool name and arguments per open call. A completion carries
    /// only the call id, and both of the things needed to type it and to close
    /// its progress arrived with the request.
    open_tool_names: HashMap<String, OpenToolCall>,
}

impl EventStream {
    pub fn new(rx: mpsc::UnboundedReceiver<ChatEvent>) -> Self {
        Self {
            rx: EventStreamReceiver::Chat(rx),
            buffered: VecDeque::new(),
            pending_delta: None,
            response_started_streaming: false,
            open_tool_names: HashMap::new(),
            transcript_metadata_projector: None,
        }
    }

    pub(crate) fn new_backend(rx: mpsc::UnboundedReceiver<BackendEvent>) -> Self {
        Self {
            rx: EventStreamReceiver::Backend(rx),
            buffered: VecDeque::new(),
            pending_delta: None,
            response_started_streaming: false,
            open_tool_names: HashMap::new(),
            transcript_metadata_projector: None,
        }
    }

    pub(crate) fn adapter_channel() -> (AdapterEventSender, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            AdapterEventSender(tx),
            Self {
                rx: EventStreamReceiver::Adapter(rx),
                buffered: VecDeque::new(),
                pending_delta: None,
                response_started_streaming: false,
                open_tool_names: HashMap::new(),
                transcript_metadata_projector: None,
            },
        )
    }

    pub(crate) fn new_backend_with_transcript_metadata(
        rx: mpsc::UnboundedReceiver<BackendEvent>,
        projector: impl Fn(&ChatEvent) -> BackendTranscriptEventMetadata + Send + Sync + 'static,
    ) -> Self {
        Self {
            rx: EventStreamReceiver::Backend(rx),
            buffered: VecDeque::new(),
            pending_delta: None,
            response_started_streaming: false,
            open_tool_names: HashMap::new(),
            transcript_metadata_projector: Some(Arc::new(projector)),
        }
    }

    pub(crate) fn take_for_restart(&mut self) -> Self {
        let mut replacement = Self::new_backend(mpsc::unbounded_channel().1);
        replacement.transcript_metadata_projector = self.transcript_metadata_projector.clone();
        std::mem::replace(self, replacement)
    }

    fn prepend(&mut self, events: Vec<BackendEvent>) {
        for event in events.into_iter().rev() {
            self.buffered.push_front(event);
        }
    }

    /// Receive the next ChatEvent from the backend.
    /// Returns None when the backend has terminated.
    pub async fn recv(&mut self) -> Option<ChatEvent> {
        loop {
            match self.recv_backend().await? {
                BackendEvent::Chat(event) => return Some(event),
                BackendEvent::ModelRequestTokenUsage(_)
                | BackendEvent::Compaction(_)
                | BackendEvent::ResumeReplayComplete(_) => {}
            }
        }
    }

    /// Receive the next normalized event for adapter conformance testing.
    pub async fn recv_observation(&mut self) -> Option<tyde_agent_adapter::BackendObservation> {
        loop {
            let observation = match self.recv_backend().await? {
                BackendEvent::Chat(event) => tyde_agent_adapter::BackendObservation::Chat(event),
                BackendEvent::ModelRequestTokenUsage(usage) => {
                    tyde_agent_adapter::BackendObservation::ModelRequestTokenUsage(usage)
                }
                BackendEvent::Compaction(event) => {
                    tyde_agent_adapter::BackendObservation::Compaction(match event {
                        BackendCompactionEvent::Progress(progress) => {
                            tyde_agent_adapter::BackendCompactionObservation::Progress {
                                operation_id: progress.operation_id,
                                stage: progress.stage,
                                elapsed_ms: progress.elapsed_ms,
                            }
                        }
                        BackendCompactionEvent::Observed(observed) => {
                            tyde_agent_adapter::BackendCompactionObservation::Observed {
                                observation_id: observed.observation_id,
                                trigger: observed.trigger,
                                method: observed.method,
                                provider_session_id: observed.provider_session_id,
                                metrics: observed.metrics,
                            }
                        }
                    })
                }
                BackendEvent::ResumeReplayComplete(_) => continue,
            };
            return Some(observation);
        }
    }

    /// Non-blocking receive used to drain already-buffered backend events
    /// (e.g. queued resume-replay events) without awaiting new ones.
    pub fn try_recv(&mut self) -> Result<ChatEvent, mpsc::error::TryRecvError> {
        loop {
            match self.try_recv_backend()? {
                BackendEvent::Chat(event) => return Ok(event),
                BackendEvent::ModelRequestTokenUsage(_)
                | BackendEvent::Compaction(_)
                | BackendEvent::ResumeReplayComplete(_) => {}
            }
        }
    }

    /// Cancel-safe: every await here is cancel-safe on its own, and a received
    /// event is folded into `self` by a synchronous step before the next one.
    /// The caller selects on this future, so anything held only in a local
    /// would be lost when another branch wins.
    pub async fn recv_backend(&mut self) -> Option<BackendEvent> {
        loop {
            if let Some(event) = self.buffered.pop_front() {
                return Some(event);
            }
            let deadline = self.pending_delta.as_ref().map(|pending| pending.deadline);
            let incoming = match deadline {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        incoming = Self::recv_raw(&mut self.rx) => incoming,
                        _ = tokio::time::sleep_until(deadline) => return self.take_pending_delta(),
                    }
                }
                None => Self::recv_raw(&mut self.rx).await,
            };
            let Some(event) = incoming else {
                // The backend is gone. Whatever was held back is still text the
                // model produced, so it goes out before the stream ends rather
                // than disappearing with it.
                return self.take_pending_delta();
            };
            let (event, follow_up) = self.project_tyde_agent_control(event);
            if let Some(ready) = self.absorb(event) {
                // After `absorb`, never before: on a pending delta it parks the
                // primary event in `buffered`, and the follow-up has to queue
                // behind it rather than overtake it.
                if let Some(follow_up) = follow_up {
                    self.buffered.push_back(follow_up);
                }
                return Some(ready);
            }
            if let Some(follow_up) = follow_up {
                self.buffered.push_back(follow_up);
            }
        }
    }

    async fn recv_raw(rx: &mut EventStreamReceiver) -> Option<AdapterEvent> {
        match rx {
            EventStreamReceiver::Chat(rx) => rx
                .recv()
                .await
                .map(BackendEvent::Chat)
                .map(|event| AdapterEvent::Public(Box::new(event))),
            EventStreamReceiver::Backend(rx) => rx
                .recv()
                .await
                .map(|event| AdapterEvent::Public(Box::new(event))),
            EventStreamReceiver::Adapter(rx) => rx.recv().await,
        }
    }

    /// Types Tyde's own agent-control tools once, here, instead of in each
    /// backend. Every backend's events reach the actor through this stream, so
    /// a backend that never learned to project them still gets typed cards --
    /// and, more than cosmetics, still registers its awaits with the actor,
    /// which keys `active_agent_await_ids` off the typed request.
    ///
    /// Only an `Other` request is rewritten: a backend that already produced
    /// the typed form keeps it, and third-party tools are never touched.
    fn project_tyde_agent_control(
        &mut self,
        event: AdapterEvent,
    ) -> (BackendEvent, Option<BackendEvent>) {
        let (event, execution) = match event {
            AdapterEvent::Public(event) => (*event, None),
            AdapterEvent::ResolvedToolRequest {
                request,
                execution_name,
                execution_arguments,
            } => (
                BackendEvent::Chat(ChatEvent::ToolRequest(*request)),
                Some(OpenToolCall {
                    name: execution_name,
                    arguments: execution_arguments,
                }),
            ),
        };
        match event {
            BackendEvent::Chat(ChatEvent::ToolRequest(mut request)) => {
                // A native broker's declaration stays intact. Only the adapter
                // knows the execution that actually resolved from that call.
                let (execution_name, args) = match execution {
                    Some(execution) => (execution.name, Some(execution.arguments)),
                    None => (
                        request.tool_name.clone(),
                        match &request.tool_type {
                            ToolRequestType::Other { args } => Some(args.clone()),
                            _ => None,
                        },
                    ),
                };
                if matches!(request.tool_type, ToolRequestType::Other { .. })
                    && let Some(args) = &args
                    && let Some(typed) =
                        agent_control_progress::tyde_tool_request_type(&execution_name, args)
                {
                    request.tool_type = typed;
                }
                let progress = args.as_ref().and_then(|args| {
                    agent_control_progress::await_progress_data_for_tool(
                        &request.tool_call_id,
                        &execution_name,
                        args,
                    )
                });
                if !execution_name.is_empty() {
                    if self.open_tool_names.len() >= OPEN_TOOL_NAME_CAP {
                        self.open_tool_names.clear();
                    }
                    self.open_tool_names.insert(
                        request.tool_call_id.clone(),
                        OpenToolCall {
                            name: execution_name,
                            arguments: args.unwrap_or(Value::Null),
                        },
                    );
                }
                (
                    BackendEvent::Chat(ChatEvent::ToolRequest(request)),
                    progress.map(|data| BackendEvent::Chat(ChatEvent::ToolProgress(data))),
                )
            }
            BackendEvent::Chat(ChatEvent::ToolExecutionCompleted(mut completion)) => {
                let Some(open) = self.open_tool_names.remove(&completion.tool_call_id) else {
                    return (
                        BackendEvent::Chat(ChatEvent::ToolExecutionCompleted(completion)),
                        None,
                    );
                };
                // Read off the outcome rather than sniffed from an error
                // string: a cancelled await must not close its card as done.
                let status = match &completion.outcome {
                    ToolExecutionOutcome::Succeeded { .. } => {
                        protocol::AgentControlProgressStatus::Completed
                    }
                    ToolExecutionOutcome::Cancelled { .. } => {
                        protocol::AgentControlProgressStatus::Stopped
                    }
                    ToolExecutionOutcome::Failed { .. } => {
                        protocol::AgentControlProgressStatus::Failed
                    }
                };
                let mut progress = agent_control_progress::terminal_await_progress_data_for_tool(
                    &completion.tool_call_id,
                    &open.name,
                    &open.arguments,
                    status,
                );
                if agent_control_progress::is_tyde_agent_control_spawn_tool_name(&open.name)
                    && let ToolExecutionOutcome::Succeeded {
                        result: ToolExecutionResult::NativeContent { text, .. },
                    } = &completion.outcome
                {
                    progress = progress.or_else(|| {
                        agent_control_progress::spawn_progress_data_for_tool_result(
                            &completion.tool_call_id,
                            &open.name,
                            &Value::String(text.clone()),
                        )
                    });
                }
                if let ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::Other { result },
                } = &completion.outcome
                {
                    progress = progress.or_else(|| {
                        agent_control_progress::spawn_progress_data_for_tool_result(
                            &completion.tool_call_id,
                            &open.name,
                            result,
                        )
                    });
                    if let Ok(Some(typed)) =
                        agent_control_progress::tyde_tool_result(&open.name, result)
                    {
                        completion.outcome = ToolExecutionOutcome::Succeeded { result: typed };
                    }
                }
                (
                    BackendEvent::Chat(ChatEvent::ToolExecutionCompleted(completion)),
                    progress.map(|data| BackendEvent::Chat(ChatEvent::ToolProgress(data))),
                )
            }
            other => (other, None),
        }
    }

    /// Fold one event into the coalescer, returning what the caller should emit
    /// now. `None` means the event was held back to be merged with the deltas
    /// that follow it.
    fn absorb(&mut self, event: BackendEvent) -> Option<BackendEvent> {
        // Taken apart rather than inspected, so the text can be moved into the
        // buffer without cloning it and without a helper that has to invent a
        // value for the events that carry no text.
        let (reasoning, text) = match event {
            BackendEvent::Chat(ChatEvent::StreamDelta(data)) => (false, data.text),
            BackendEvent::Chat(ChatEvent::StreamReasoningDelta(data)) => (true, data.text),
            other => {
                // Ordering is the whole contract: a tool card, the end of a
                // response or a cancellation must never overtake the text that
                // preceded it. Anything that is not a delta flushes first and
                // waits its turn in `buffered`, which the loop above drains
                // before it receives again.
                if let Some(pending) = self.take_pending_delta() {
                    self.buffered.push_back(other);
                    return Some(pending);
                }
                if matches!(other, BackendEvent::Chat(ChatEvent::StreamStart(_))) {
                    self.response_started_streaming = false;
                }
                return Some(other);
            }
        };

        if !self.response_started_streaming {
            self.response_started_streaming = true;
            return Some(rebuild_delta(reasoning, text));
        }

        match &mut self.pending_delta {
            Some(pending) if pending.reasoning == reasoning => {
                pending.text.push_str(&text);
                None
            }
            // A delta of the other kind cannot merge into this one, so the
            // buffered run goes out and the new kind starts its own.
            Some(_) => {
                let flushed = self.take_pending_delta();
                self.buffered.push_back(rebuild_delta(reasoning, text));
                flushed
            }
            None => {
                self.pending_delta = Some(PendingDelta {
                    reasoning,
                    text,
                    deadline: tokio::time::Instant::now() + STREAM_DELTA_COALESCE_WINDOW,
                });
                None
            }
        }
    }

    fn take_pending_delta(&mut self) -> Option<BackendEvent> {
        let pending = self.pending_delta.take()?;
        Some(rebuild_delta(pending.reasoning, pending.text))
    }

    pub fn try_recv_backend(&mut self) -> Result<BackendEvent, mpsc::error::TryRecvError> {
        // Held-back text first, for the same ordering reason as the async path:
        // a caller draining this stream must not see a later event before the
        // deltas that came before it.
        if let Some(pending) = self.take_pending_delta() {
            return Ok(pending);
        }
        if let Some(event) = self.buffered.pop_front() {
            return Ok(event);
        }
        let event = match &mut self.rx {
            EventStreamReceiver::Chat(rx) => rx
                .try_recv()
                .map(BackendEvent::Chat)
                .map(|event| AdapterEvent::Public(Box::new(event))),
            EventStreamReceiver::Backend(rx) => rx
                .try_recv()
                .map(|event| AdapterEvent::Public(Box::new(event))),
            EventStreamReceiver::Adapter(rx) => rx.try_recv(),
        }?;
        let (event, follow_up) = self.project_tyde_agent_control(event);
        if let Some(follow_up) = follow_up {
            self.buffered.push_back(follow_up);
        }
        Ok(event)
    }

    pub(crate) fn transcript_metadata(&self, event: &ChatEvent) -> BackendTranscriptEventMetadata {
        let metadata = self.transcript_metadata_projector.as_ref().map_or_else(
            BackendTranscriptEventMetadata::visible_without_provider_identity,
            |f| f(event),
        );
        debug_assert_eq!(
            metadata.provider_session_id.is_some(),
            metadata.provider_event_id.is_some(),
            "backend transcript provider identity must be complete"
        );
        metadata
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendStartupError {
    pub code: AgentErrorCode,
    pub message: String,
}

impl BackendStartupError {
    pub fn backend_failed(message: impl Into<String>) -> Self {
        Self {
            code: AgentErrorCode::BackendFailed,
            message: message.into(),
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            code: AgentErrorCode::Unsupported,
            message: message.into(),
        }
    }
}

impl From<String> for BackendStartupError {
    fn from(message: String) -> Self {
        Self::backend_failed(message)
    }
}

impl From<&str> for BackendStartupError {
    fn from(message: &str) -> Self {
        Self::backend_failed(message)
    }
}

/// Outcome of handing an input to a backend via `Backend::send_with_outcome`.
#[derive(Debug)]
pub enum SendOutcome {
    /// The backend accepted the input.
    Accepted,
    /// The backend already has an active turn (e.g. it resumed on its own
    /// initiative after a sub-agent wakeup) and cannot start a user turn
    /// right now. The input is handed back so the caller can queue it and
    /// retry once the backend goes idle; a backend must never report Busy
    /// after consuming the input.
    Busy(AgentInput),
    /// The backend has terminated and can't accept input.
    Closed,
}

/// Outcome of offering a user message to the turn a backend is already running
/// via `Backend::steer`.
///
/// Steering never interrupts: the running turn keeps its tools and output, and
/// the provider reads the message at its next model step. Every outcome except
/// `Accepted` and `Closed` hands the payload back untouched, so the caller can
/// deliver it another way; a backend must never return the payload after the
/// provider has consumed it.
#[derive(Debug)]
pub enum SteerOutcome {
    /// The provider took the message into the running turn, and the backend
    /// has emitted the user message for it.
    Accepted,
    /// No turn is running or awaiting its native start. An accepted send
    /// still awaiting that start must settle before this outcome is returned.
    /// Nothing was delivered or emitted.
    NoActiveTurn(protocol::SendMessagePayload),
    /// This backend, or this provider session, cannot take input mid-turn, or
    /// cannot carry this payload mid-turn. Nothing was delivered or emitted.
    Unsupported(protocol::SendMessagePayload),
    /// The backend has terminated and can't accept input.
    Closed,
}

/// Outcome of replacing the running turn via `Backend::interrupt_and_send`.
#[derive(Debug)]
pub enum InterruptAndSendOutcome {
    /// The message's own turn has opened. The event stream already holds the
    /// interrupted turn's `OperationCancelled`, then the user message, then
    /// `TypingStatusChanged(true)`, in that order.
    Started,
    /// The turn was interrupted but the message was not consumed; send it once
    /// the backend is idle.
    Interrupted(protocol::SendMessagePayload),
    /// The backend cannot interrupt. The turn and the message are untouched.
    Refused(protocol::SendMessagePayload),
    /// The backend has terminated; whether it read the message is unknown.
    Closed,
}

/// What came of asking a backend to stop one background command.
///
/// The three answers are not interchangeable, and collapsing them to a boolean
/// is what left dead commands stuck in the in-flight tray: a card the backend
/// has never heard of and a kill that failed both reported "false", so the only
/// safe response was to leave the row up, including for the case where the row
/// is provably wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelBackgroundTaskOutcome {
    /// The backend addressed a live command and asked it to stop. The card is
    /// closed by the backend's own terminal reporting, as it is for a command
    /// that ends on its own.
    Cancelled,
    /// The backend owns no live command for this card. Nothing is running, so
    /// nothing can report it finished; the card is closed here or it stays open
    /// for the rest of the session.
    NotTracked,
    /// A live command was addressed and the attempt to stop it failed. The
    /// command may well still be running, so the card stays open and says so.
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct BackendProbeContext {
    pub manual_capacity_refresh: bool,
    #[cfg(any(test, feature = "test-support"))]
    pub mock_discovery: Option<mock::MockDiscovery>,
    pub program: Option<String>,
    pub workspace_roots: Vec<String>,
    pub launch: Option<protocol::AcpAgentSpec>,
    pub disabled_providers: HashMap<String, Vec<String>>,
    /// Canonical host ownership for catalogs whose execution cwd is shared.
    pub session_store: Option<Arc<crate::store::session::SessionStoreHandle>>,
}

impl BackendProbeContext {
    pub(crate) fn has_mock_discovery(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.mock_discovery.is_some()
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            false
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackendDiscovery {
    pub schema: SessionSettingsSchema,
    pub launch_profiles: Vec<protocol::LaunchProfileEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendDiscoveryErrorKind {
    Failed,
    AuthenticationRequired,
    NoModels,
}

#[derive(Debug, Clone)]
pub struct BackendDiscoveryError {
    pub kind: BackendDiscoveryErrorKind,
    pub message: String,
}

impl BackendDiscoveryError {
    pub(crate) fn authentication_required(message: String) -> Self {
        Self {
            kind: BackendDiscoveryErrorKind::AuthenticationRequired,
            message,
        }
    }

    pub(crate) fn no_models(message: String) -> Self {
        Self {
            kind: BackendDiscoveryErrorKind::NoModels,
            message,
        }
    }
}

impl From<String> for BackendDiscoveryError {
    fn from(message: String) -> Self {
        Self {
            kind: BackendDiscoveryErrorKind::Failed,
            message,
        }
    }
}

impl From<BackendDiscoveryError> for String {
    fn from(error: BackendDiscoveryError) -> Self {
        error.message
    }
}

impl std::fmt::Display for BackendDiscoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for BackendDiscoveryError {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TokenUsageTrackingMode {
    #[default]
    /// Message `turn` snapshots cover only the false-to-true typing generation
    /// that emitted the response, even across waits inside one native turn.
    Messages,
    ModelRequests,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryPolicy {
    pub can_refresh_native_settings: bool,
    pub schema_uses_provider_filters: bool,
    pub profile_scope: Option<protocol::LaunchProfileId>,
    pub refresh_on_connect: bool,
    pub retain_last_good: bool,
}

pub struct NativeSettingsWriteOutcome {
    pub result: Result<(), String>,
    pub refresh_required: bool,
}

pub const SUPPORTED_BACKENDS: [BackendKind; 9] = [
    BackendKind::Kiro,
    BackendKind::Claude,
    BackendKind::Codex,
    BackendKind::Antigravity,
    BackendKind::Hermes,
    BackendKind::Grok,
    BackendKind::Bob,
    BackendKind::Opencode,
    BackendKind::Muse,
];

/// A coding agent backend session handle.
///
/// Created via `Backend::spawn()` which returns `(Self, EventStream)`.
/// The handle is used to send input; the EventStream is used to read output.
/// Backends are not object-safe — the agent actor knows the concrete type.
pub trait Backend: Send + Sync + 'static {
    /// Behaviors every supported runtime of this adapter promises to provide.
    fn capabilities() -> BackendCapabilities
    where
        Self: Sized;

    fn session_settings_schema() -> SessionSettingsSchema
    where
        Self: Sized;

    fn native_settings_snapshot(
        _context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = Option<protocol::BackendNativeSettingsSnapshot>> + Send
    where
        Self: Sized,
    {
        std::future::ready(None)
    }

    fn write_native_settings(
        _settings: Value,
        _context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = NativeSettingsWriteOutcome> + Send
    where
        Self: Sized,
    {
        std::future::ready(NativeSettingsWriteOutcome {
            result: Err(format!(
                "{:?} does not support backend-native settings saves",
                Self::session_settings_schema().backend_kind
            )),
            refresh_required: false,
        })
    }

    fn default_child_workspace_roots(_parent_roots: &[String]) -> Vec<String>
    where
        Self: Sized,
    {
        Vec::new()
    }

    fn default_launch_profile() -> protocol::LaunchProfile
    where
        Self: Sized,
    {
        let kind = Self::session_settings_schema().backend_kind;
        let label = backend_launch_profile_label(kind);
        protocol::LaunchProfile {
            id: protocol::LaunchProfileId(format!("{}:default", backend_slug(kind))),
            kind: protocol::LaunchProfileKind::BackendDefault,
            label: label.to_owned(),
            description: Some(format!("Launch {label} with its backend defaults.")),
            backend_kind: kind,
            session_settings: SessionSettingsValues::default(),
        }
    }

    fn reserved_launch_profile_error(_id: &protocol::LaunchProfileId) -> Option<String>
    where
        Self: Sized,
    {
        None
    }

    fn validate_launch_config(
        id: &protocol::LaunchProfileId,
        config: Option<&protocol::AcpAgentSpec>,
    ) -> Result<(), String>
    where
        Self: Sized,
    {
        if config.is_some() {
            let kind = Self::session_settings_schema().backend_kind;
            return Err(format!(
                "launch profile {id} configures an ACP agent but targets {kind:?}"
            ));
        }
        Ok(())
    }

    fn default_launch_config() -> Option<protocol::AcpAgentSpec>
    where
        Self: Sized,
    {
        None
    }

    fn discovery_policy() -> DiscoveryPolicy
    where
        Self: Sized,
    {
        DiscoveryPolicy::default()
    }

    fn has_dynamic_session_schema() -> bool
    where
        Self: Sized,
    {
        false
    }

    fn discover(
        context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = Result<BackendDiscovery, BackendDiscoveryError>> + Send
    where
        Self: Sized,
    {
        async move {
            crate::workbench::prepare_backend_execution(context.launch.as_ref()).await?;
            Self::discover_in_workspace(context).await
        }
    }

    fn discover_in_workspace(
        context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = Result<BackendDiscovery, BackendDiscoveryError>> + Send
    where
        Self: Sized,
    {
        let _ = context;
        std::future::ready(Ok(BackendDiscovery {
            schema: Self::session_settings_schema(),
            launch_profiles: Vec::new(),
        }))
    }

    fn token_usage_tracking_mode() -> TokenUsageTrackingMode
    where
        Self: Sized,
    {
        TokenUsageTrackingMode::Messages
    }

    fn resolve_session_settings(config: &BackendSpawnConfig) -> SessionSettingsValues
    where
        Self: Sized,
    {
        resolve_settings(config, &Self::session_settings_schema(), |_| {
            SessionSettingsValues::default()
        })
    }

    fn validate_runtime_session_settings_update(
        _current: &SessionSettingsValues,
        _update: &SessionSettingsValues,
    ) -> Result<(), String>
    where
        Self: Sized,
    {
        Ok(())
    }

    fn startup_drop_cancels_workers() -> bool
    where
        Self: Sized,
    {
        true
    }

    fn resolve_storage_root(configured: Option<&std::path::Path>) -> Result<Option<PathBuf>, String>
    where
        Self: Sized,
    {
        Ok(configured.map(std::path::Path::to_path_buf))
    }

    fn native_session_id_is_valid(_session_id: &SessionId) -> bool
    where
        Self: Sized,
    {
        true
    }

    fn stored_session_is_resumable(
        _session_id: &SessionId,
        stored_resumable: bool,
        _has_parent: bool,
        _superseded: bool,
        _storage: &BackendStorage,
    ) -> bool
    where
        Self: Sized,
    {
        stored_resumable && Self::capabilities().contains(BackendCapability::ResumeSession)
    }

    fn session_is_resumable(
        _session_id: &SessionId,
        _workspace_roots: &[String],
        _resolved: &ResolvedSpawnConfig,
    ) -> bool
    where
        Self: Sized,
    {
        Self::capabilities().contains(BackendCapability::ResumeSession)
    }

    fn helper_session_settings(
        _session_settings: Option<&SessionSettingsValues>,
    ) -> Option<SessionSettingsValues>
    where
        Self: Sized,
    {
        None
    }

    /// Accepting a category exclusion promises provider-side exclusion,
    /// not merely hiding its events.
    fn validate_tool_categories(categories: &[protocol::ToolCategory]) -> Result<(), String>
    where
        Self: Sized,
    {
        if categories.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "backend {:?} cannot exclude tool categories {categories:?}",
                Self::session_settings_schema().backend_kind
            ))
        }
    }

    fn terminal_errors_are_retryable() -> bool
    where
        Self: Sized,
    {
        true
    }

    fn resolve_tier_config(
        _schema: Option<&SessionSettingsSchema>,
        _selected_values: &SessionSettingsValues,
    ) -> Result<Option<BackendTierConfig>, String>
    where
        Self: Sized,
    {
        Ok(None)
    }

    fn default_persisted_tier_config() -> Option<BackendTierConfig>
    where
        Self: Sized,
    {
        Some(Self::builtin_tier_config())
    }

    fn skill_delivery() -> crate::backend::customization::SkillDelivery
    where
        Self: Sized,
    {
        crate::backend::customization::SkillDelivery::NamesOnly
    }

    fn builtin_tier_config() -> BackendTierConfig
    where
        Self: Sized,
    {
        BackendTierConfig::default()
    }

    fn read_capacity_out_of_band(
        _context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = protocol::BackendCapacityState> + Send
    where
        Self: Sized,
    {
        std::future::ready(protocol::BackendCapacityState::Unsupported {
            reason: protocol::CapacityUnsupportedReason::BackendHasNoCapacitySource,
        })
    }

    /// Optional host-level deep configuration schema for this backend, rendered
    /// in the settings panel (distinct from the per-session settings bar).
    /// Backends without deep configuration return `None` (the default).
    fn backend_config_schema() -> Option<BackendConfigSchema>
    where
        Self: Sized,
    {
        None
    }

    /// Create a new backend session.
    /// Returns a handle to send input and an EventStream to read output.
    /// The backend must start the session with `initial_input` and know the
    /// protocol-visible session ID before returning.
    fn spawn(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: SendMessagePayload,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), String>> + Send
    where
        Self: Sized,
    {
        async move {
            crate::paths::reject_ssh_workspace_roots(&workspace_roots)?;
            crate::workbench::prepare_backend_execution(config.acp_agent.as_ref()).await?;
            Self::spawn_in_workspace(workspace_roots, config, initial_input).await
        }
    }

    fn spawn_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: SendMessagePayload,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), String>> + Send
    where
        Self: Sized;

    /// Resume an existing backend session.
    /// The returned stream must emit exactly one ResumeReplayComplete after
    /// history. Historical replay must never emit TypingStatusChanged(true).
    /// A provider-initiated turn may begin before the marker: preserve its
    /// typing(true) and subsequent live events in order, without interleaving
    /// more history. The actor reduces that deferred live suffix after the
    /// marker, before settling resume. Prefer ordering live work after the
    /// marker in the adapter. Startup failures use the marker's Err form.
    /// A native-goal backend reports its goal state before the marker; an
    /// active goal means the provider resumes the work without a prompt.
    fn resume(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), String>> + Send
    where
        Self: Sized,
    {
        async move {
            crate::paths::reject_ssh_workspace_roots(&workspace_roots)?;
            crate::workbench::prepare_backend_execution(config.acp_agent.as_ref()).await?;
            Self::resume_in_workspace(workspace_roots, config, session_id).await
        }
    }

    fn resume_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), String>> + Send
    where
        Self: Sized;

    /// Make a stopped session resumable from the destination workspace. Runs
    /// after the old process has exited, before the destination launch, and
    /// again with the targets reversed to undo. An `Err` must leave the session
    /// resumable at the source.
    fn relocate_stopped_session(
        session_id: &SessionId,
        relocation: &BackendSessionRelocation,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send
    where
        Self: Sized;

    /// Fork an existing backend-native session into a fresh independent
    /// backend-native session, then start it with `initial_input`.
    fn fork(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        from_session_id: SessionId,
        initial_input: SendMessagePayload,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), BackendStartupError>> + Send
    where
        Self: Sized,
    {
        async move {
            crate::paths::reject_ssh_workspace_roots(&workspace_roots)
                .map_err(BackendStartupError::backend_failed)?;
            crate::workbench::prepare_backend_execution(config.acp_agent.as_ref())
                .await
                .map_err(BackendStartupError::backend_failed)?;
            Self::fork_in_workspace(workspace_roots, config, from_session_id, initial_input).await
        }
    }

    fn fork_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        from_session_id: SessionId,
        initial_input: SendMessagePayload,
    ) -> impl std::future::Future<Output = Result<(Self, EventStream), BackendStartupError>> + Send
    where
        Self: Sized;

    /// Enumerate resumable sessions known to this backend.
    fn list_sessions(
        context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = Result<Vec<BackendSession>, String>> + Send
    where
        Self: Sized,
    {
        async move {
            let projected = match tyde_process_env::launch::current_project() {
                Some(project) => !project.execution_root_mappings()?.is_empty(),
                None => false,
            };
            if projected && context.session_store.is_none() {
                return Err("Session listing requires canonical host ownership when execution paths are shared".to_owned());
            }
            crate::workbench::prepare_backend_execution(context.launch.as_ref()).await?;
            let mut sessions = Self::list_sessions_in_workspace(context).await?;
            let Some(store) = &context.session_store else {
                return Ok(sessions);
            };
            let mut owners = HashMap::new();
            for record in store.list().await? {
                for binding in record.backend_bindings {
                    let key = (binding.backend_kind, binding.provider_session_id);
                    if let Some(roots) = owners.insert(key, record.workspace_roots.clone())
                        && roots != record.workspace_roots
                    {
                        return Err(
                            "Native session has conflicting canonical workspace owners".to_owned()
                        );
                    }
                }
            }
            for session in &mut sessions {
                if let Some(roots) = owners.get(&(session.backend_kind, session.id.clone())) {
                    session.workspace_roots.clone_from(roots);
                }
            }
            Ok(sessions)
        }
    }

    fn list_sessions_in_workspace(
        context: &BackendProbeContext,
    ) -> impl std::future::Future<Output = Result<Vec<BackendSession>, String>> + Send
    where
        Self: Sized;

    /// Return the backend-native session ID for this live handle.
    fn session_id(&self) -> SessionId;

    /// Snapshot the current process's provider-reported tool set. `None` means
    /// no confirmed evidence is available; requested policy is not evidence.
    fn native_tool_catalog(
        &self,
    ) -> impl std::future::Future<Output = Option<protocol::NativeToolCatalog>> + Send {
        std::future::ready(None)
    }

    #[cfg(feature = "test-support")]
    fn native_process_id_for_test(
        &self,
    ) -> impl std::future::Future<Output = Result<u32, String>> + Send {
        std::future::ready(Err(
            "Backend exposes no native process observation".to_owned()
        ))
    }

    #[cfg(feature = "test-support")]
    fn unload_native_child_for_test(
        &self,
        _child: &SessionId,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        std::future::ready(Err(
            "Backend has no native child unload operation".to_owned()
        ))
    }

    /// Backend-owned native activity can settle without a parent chat event.
    /// This wake only permits another admission attempt; it never asserts idle.
    /// Owners capture it once when the Backend is returned, so it must already
    /// exist then, independently of later native runtime handle publication.
    fn workspace_relocation_wake(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        None
    }

    /// Replace an idle session's workspace without starting a turn or losing
    /// its conversation. The first root is the default working directory.
    /// Callers must serialize this with input, settings, and compaction, and
    /// persist the new roots only after success. This does not reassign a Tyde
    /// project or replace its steering, skills, or MCP configuration.
    ///
    /// Unsupported root sets must be rejected, never truncated. A transport
    /// failure can leave the provider's outcome unknown; callers must not
    /// assume that every error means the provider rolled back the operation.
    /// Busy and Rejected guarantee no workspace mutation. Busy is only for
    /// the session's own work or a running native child; idle children kept
    /// for follow-up must not block. A scheduled move retains its reservation
    /// on Busy and retries after backend events; OutcomeUnknown requires
    /// reconciliation before the actor can continue.
    ///
    /// The operation must own its handles so the actor can service native
    /// publication callbacks while polling it. Constructing the future must
    /// not start a move: callers may prepare an unpolled rollback operation.
    fn set_workspace_roots(
        &mut self,
        workspace_roots: Vec<String>,
    ) -> impl std::future::Future<Output = Result<(), WorkspaceRelocationError>> + Send + 'static
    {
        async move {
            Err(WorkspaceRelocationError::Rejected(format!(
                "This backend does not support changing workspace roots to {workspace_roots:?}"
            )))
        }
    }

    /// Send an input event to the backend.
    /// Returns false if the backend has terminated and can't accept input.
    fn send(&self, input: AgentInput) -> impl std::future::Future<Output = bool> + Send;

    /// Send an input event and report whether the backend accepted it, is
    /// busy with a turn it started on its own (handing the input back for
    /// the caller to queue), or has terminated.
    ///
    /// The default forwards to `send`: backends that can only start turns in
    /// response to caller input are never busy at send time, because the
    /// caller serializes sends against the idle/typing lifecycle. Backends
    /// that can open turns on their own initiative (or otherwise reject a
    /// send while working) must override this instead of dropping the input.
    ///
    /// Contract: message sends must be serialized by a single caller (the
    /// agent actor). Admission checks in overrides may be check-then-forward,
    /// which is only race-free while `Accepted` results cannot be issued
    /// concurrently for the same backend.
    fn send_with_outcome(
        &self,
        input: AgentInput,
    ) -> impl std::future::Future<Output = SendOutcome> + Send {
        async move {
            if self.send(input).await {
                SendOutcome::Accepted
            } else {
                SendOutcome::Closed
            }
        }
    }

    fn prepare_context_replacement(
        config: BackendSpawnConfig,
        seed: compaction::BackendContextSeed,
    ) -> impl std::future::Future<
        Output = Result<
            (
                Self,
                EventStream,
                SessionId,
                compaction::BackendBindingReadyEvidence,
            ),
            compaction::BackendBindingPrepareError,
        >,
    > + Send
    where
        Self: Sized,
    {
        prepare_concrete_backend_binding::<Self>(
            Self::session_settings_schema().backend_kind,
            config,
            seed,
        )
    }

    fn compaction_capability(&self) -> BackendCompactionCapability {
        BackendCompactionCapability::legacy_unavailable(
            BackendCompactionUnavailableReason::AdapterHasNoManualTransport,
        )
    }

    fn begin_compaction(
        &self,
        _request: BackendCompactionRequest,
    ) -> impl std::future::Future<Output = BackendCompactionStart> + Send {
        async {
            BackendCompactionStart::NotDispatched {
                reason: BackendCompactionNotDispatchedReason::NativeUnavailable(
                    BackendCompactionUnavailableReason::AdapterHasNoManualTransport,
                ),
            }
        }
    }

    fn read_session_settings(
        &self,
    ) -> impl std::future::Future<Output = Result<SessionSettingsValues, String>> + Send {
        std::future::ready(Err(
            "backend does not expose live session settings".to_owned()
        ))
    }

    fn update_session_settings(
        &mut self,
        payload: protocol::SetSessionSettingsPayload,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send {
        async move {
            self.send(AgentInput::UpdateSessionSettings(payload))
                .await
                .then_some(())
                .ok_or_else(|| "backend terminated before applying session settings".to_owned())
        }
    }

    /// Test support: the live [`mock::MockControl`] handle when this backend
    /// is the scriptable mock. Every real backend keeps the `None` default;
    /// the agent actor serves this through `AgentCommand::ReadMockControl`,
    /// so control ownership stays inside the actor tree.
    #[cfg(feature = "test-support")]
    fn mock_control(&self) -> Option<mock::MockControl> {
        None
    }

    /// Deliver a user message into the turn that is already running, without
    /// interrupting it. Backends that implement this declare
    /// `BackendCapability::MidTurnSteering`.
    ///
    /// Contract: like sends, steers are serialized by a single caller (the
    /// agent actor). On `Accepted` the backend has emitted the user message
    /// exactly once and the running turn carries on; the message is answered
    /// inside that turn. If it cannot join that turn, return the untouched
    /// payload explicitly; never acknowledge a natural-end queue. A steer
    /// never closes, restarts, or cancels a turn.
    fn steer(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> impl std::future::Future<Output = SteerOutcome> + Send {
        std::future::ready(SteerOutcome::Unsupported(payload))
    }

    /// Request interruption of the currently active turn, if any.
    /// The returned future may resolve after the backend accepts or dispatches
    /// the interrupt request, before the interrupted turn has fully quiesced.
    /// Background commands follow the adapter's declared cancellation scope:
    /// `BackgroundTasks` alone does not promise survival across interruption.
    /// Native terminal events, not this acknowledgement, settle their cards.
    /// Backends that provide stronger semantics should document them.
    /// Returns false if the backend has terminated or does not support
    /// interruption.
    fn interrupt(&self) -> impl std::future::Future<Output = bool> + Send;

    /// Whether `interrupt_and_send` can open the replacement's turn itself.
    /// Callers must then record the message as possibly delivered beforehand.
    fn opens_replacement_turns(&self) -> bool {
        false
    }

    /// Interrupt the running turn and make `payload` the provider's next input.
    ///
    /// Override this, with `opens_replacement_turns`, when the provider can
    /// start work of its own between an interrupt and a later send: that work
    /// would answer first, as though no message had been sent. The default
    /// leaves the send to the caller.
    fn interrupt_and_send(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> impl std::future::Future<Output = InterruptAndSendOutcome> + Send {
        async move {
            if self.interrupt().await {
                InterruptAndSendOutcome::Interrupted(payload)
            } else {
                InterruptAndSendOutcome::Refused(payload)
            }
        }
    }

    /// Stop one still-running background command, named by the card it runs on.
    ///
    /// This is the user pressing cancel on a specific card, not an interrupt of
    /// the turn: other background work keeps running.
    fn cancel_background_task(
        &self,
        _tool_call_id: &str,
    ) -> impl std::future::Future<Output = CancelBackgroundTaskOutcome> + Send {
        std::future::ready(CancelBackgroundTaskOutcome::NotTracked)
    }

    /// Shut down the live backend session and release any subprocess resources.
    ///
    /// **Must not block on the provider.** Teardown may close pipes, signal
    /// process groups, and drop handles — all local, none able to fail — but it
    /// must never wait on a reply from the process it is tearing down. A provider
    /// that has already exited and one that is wedged are indistinguishable from
    /// this side, so such a wait cannot terminate on its own and the caller has
    /// no way to tell the two apart.
    ///
    /// Callers await this directly. There is deliberately no timeout around it:
    /// a timeout here would be a clock standing in for a liveness signal, and it
    /// would cancel the teardown mid-flight, which is strictly worse than the
    /// hang it was meant to bound.
    fn shutdown(self) -> impl std::future::Future<Output = ()> + Send
    where
        Self: Sized;
}

pub(crate) fn pick_workspace_root(
    workspace_roots: &[String],
    agent: &str,
) -> Result<String, String> {
    crate::paths::reject_ssh_workspace_roots(workspace_roots)?;
    workspace_roots
        .iter()
        .find(|root| !root.trim().is_empty())
        .cloned()
        .map_or_else(|| tyde_owned_no_root_cwd(agent), Ok)
}

pub(crate) fn session_workspace_roots(
    roots: &[String],
    cwd: &str,
) -> Result<Option<Vec<String>>, String> {
    if roots.is_empty() {
        return Ok(None);
    }
    if roots.len() == 1 {
        return Ok(Some(vec![cwd.to_owned()]));
    }
    validate_local_workspace_roots(roots.to_vec()).map(Some)
}

const WORKSPACE_CONTEXT_PREFIX: &str = "<tyde_workspace>\n";
const WORKSPACE_CONTEXT_SUFFIX: &str = "\nThe JSON array above is the current ordered workspace root list. The first root is the default working directory; the other roots are additional project directories available to your tools by absolute path. This list replaces any workspace roots described in earlier turns. Follow applicable instructions in each directory when working there.\n</tyde_workspace>\n\n";

pub(crate) fn workspace_prompt(message: &str, roots: Option<&[String]>) -> Result<String, String> {
    let Some(roots) = roots else {
        return Ok(message.to_owned());
    };
    let roots = serde_json::json!(execution_workspace_roots(roots)?);
    Ok(format!(
        "{WORKSPACE_CONTEXT_PREFIX}{roots}{WORKSPACE_CONTEXT_SUFFIX}{message}"
    ))
}

pub(crate) fn execution_workspace_roots(roots: &[String]) -> Result<Vec<String>, String> {
    roots
        .iter()
        .map(|root| tyde_process_env::launch::WorkspacePath::host(root)?.execution_string())
        .collect()
}

/// Whether `message` must reach the provider verbatim because it invokes one
/// of the slash commands the session advertised. Providers recognize a command
/// only at the very start of the text, so wrapping it in workspace or steering
/// context would turn the command back into prose.
pub(crate) fn invokes_slash_command(
    catalog: Option<&protocol::SlashCommandCatalog>,
    message: &str,
) -> bool {
    catalog.is_some_and(|catalog| catalog.invoked_by(message).is_some())
}

pub(crate) fn workspace_prompt_user_text(content: &str) -> &str {
    let Some((roots, message)) = content
        .strip_prefix(WORKSPACE_CONTEXT_PREFIX)
        .and_then(|rest| rest.split_once(WORKSPACE_CONTEXT_SUFFIX))
    else {
        return content;
    };
    match serde_json::from_str::<Vec<String>>(roots) {
        Ok(roots) if !roots.is_empty() => message,
        _ => content,
    }
}

pub(crate) fn validate_local_workspace_roots(
    workspace_roots: Vec<String>,
) -> Result<Vec<String>, String> {
    if workspace_roots.is_empty() {
        return Err("Changing workspace roots requires at least one directory".to_owned());
    }
    let mut roots = Vec::with_capacity(workspace_roots.len());
    for root in workspace_roots {
        let path = std::path::Path::new(&root);
        if !path.is_absolute() || !path.is_dir() {
            return Err(format!(
                "Workspace root must be an existing absolute local directory: {root}"
            ));
        }
        let canonical = std::fs::canonicalize(path)
            .map_err(|error| format!("Cannot resolve workspace root {root}: {error}"))?
            .into_os_string()
            .into_string()
            .map_err(|_| format!("Workspace root is not UTF-8: {root}"))?;
        if roots.contains(&canonical) {
            return Err(format!("Duplicate workspace root: {root}"));
        }
        roots.push(canonical);
    }
    Ok(roots)
}

/// Resolve a `BackendKind` to its concrete [`Backend`] type.
macro_rules! with_backend_type {
    ($kind:expr, |$B:ident| $body:expr, removed => $removed:expr) => {
        match $kind {
            protocol::BackendKind::Tycode => $removed,
            protocol::BackendKind::Kiro => {
                type $B = $crate::backend::kiro::KiroBackend;
                $body
            }
            protocol::BackendKind::Claude => {
                type $B = $crate::backend::claude::ClaudeBackend;
                $body
            }
            protocol::BackendKind::Codex => {
                type $B = $crate::backend::codex::CodexBackend;
                $body
            }
            protocol::BackendKind::Antigravity => {
                type $B = $crate::backend::antigravity::AntigravityBackend;
                $body
            }
            protocol::BackendKind::Hermes => {
                type $B = $crate::backend::hermes::HermesBackend;
                $body
            }
            protocol::BackendKind::Bob => {
                type $B = $crate::backend::bob::BobBackend;
                $body
            }
            protocol::BackendKind::Grok => {
                type $B = $crate::backend::grok::GrokBackend;
                $body
            }
            protocol::BackendKind::Opencode => {
                type $B = $crate::backend::opencode::OpencodeBackend;
                $body
            }
            protocol::BackendKind::Muse => {
                type $B = $crate::backend::muse::MuseBackend;
                $body
            }
        }
    };
}
pub(crate) use with_backend_type;

/// Whether this backend can report account capacity with no conversation.
///
/// Static per backend, because the poller has to decide before any session
/// exists — which is the whole point of the capability.
pub(crate) fn supports_out_of_band_capacity(kind: BackendKind) -> bool {
    capabilities_for_backend_kind(kind).contains(BackendCapability::OutOfBandCapacity)
}

/// Reads capacity independently of user conversations. Only an explicit manual
/// refresh may use inference when the provider requires a turn to report usage.
pub(crate) async fn read_capacity_out_of_band(
    kind: BackendKind,
    ctx: &BackendProbeContext,
) -> protocol::BackendCapacityState {
    with_backend_type!(kind, |B| B::read_capacity_out_of_band(ctx).await,
    removed => protocol::BackendCapacityState::Unsupported {
        reason: protocol::CapacityUnsupportedReason::BackendHasNoCapacitySource,
    })
}

pub fn capabilities_for_backend_kind(kind: BackendKind) -> BackendCapabilities {
    with_backend_type!(kind, |B| B::capabilities(), removed => BackendCapabilities::default())
}

pub(crate) fn supports_running_redirect(kind: BackendKind) -> bool {
    let capabilities = capabilities_for_backend_kind(kind);
    capabilities.contains(BackendCapability::MidTurnSteering)
        || capabilities.contains(BackendCapability::Interrupt)
}

#[cfg(feature = "test-support")]
pub fn discovers_skills_natively(kind: BackendKind) -> bool {
    matches!(
        skill_delivery(kind),
        crate::backend::customization::SkillDelivery::NativeDiscovery
    )
}

#[cfg(feature = "test-support")]
pub fn compaction_capability_is_native(capability: &BackendCompactionCapability) -> bool {
    matches!(
        capability.availability,
        BackendCompactionAvailability::Native { .. }
    )
}

#[cfg(feature = "test-support")]
pub async fn list_sessions_for_backend_kind(
    kind: BackendKind,
    context: &BackendProbeContext,
) -> Result<Vec<BackendSession>, String> {
    with_backend_type!(kind, |B| B::list_sessions(context).await, removed => Err("Tycode backend has been removed".to_owned()))
}

/// Consumes resume history so a restart does not republish a conversation the
/// actor already holds. Session state and any live turn that began during the
/// replay are put back for the normal event path.
async fn settle_restart_replay(events: &mut EventStream) -> Result<(), String> {
    let mut retained = Vec::new();
    let mut live = false;
    loop {
        match events.recv_backend().await {
            None => {
                return Err("The backend exited before its session finished resuming".to_owned());
            }
            Some(BackendEvent::ResumeReplayComplete(result)) => {
                result?;
                events.prepend(retained);
                return Ok(());
            }
            Some(event) => {
                live |= matches!(
                    &event,
                    BackendEvent::Chat(ChatEvent::TypingStatusChanged(true))
                );
                if live
                    || matches!(
                        &event,
                        BackendEvent::Chat(
                            ChatEvent::GoalCapabilities(_)
                                | ChatEvent::GoalChanged(_)
                                | ChatEvent::SlashCommandsChanged(_)
                        )
                    )
                {
                    retained.push(event);
                }
            }
        }
    }
}

/// Resolves once `least` is requested. A dropped sender can no longer ask, so
/// it never cancels.
async fn restart_cancelled(
    cancel: &tokio::sync::watch::Receiver<BackendRestartCancel>,
    least: BackendRestartCancel,
) {
    let mut cancel = cancel.clone();
    let sender_dropped = cancel
        .wait_for(|requested| *requested >= least)
        .await
        .is_err();
    if sender_dropped {
        std::future::pending::<()>().await;
    }
}

/// Completes `shutdown`, then waits for the backend's event stream to end.
/// Every backend keeps its event sender until its provider process is reaped,
/// so the end of the stream proves nothing still writes the session's files.
pub async fn shut_down_until_exited(
    shutdown: impl std::future::Future<Output = ()>,
    mut events: EventStream,
) {
    shutdown.await;
    while events.recv_backend().await.is_some() {}
}

async fn resume_at_restart_target<B: Backend>(
    session_id: &SessionId,
    spawn: &BackendSpawnConfig,
    target: &BackendExecutionTarget,
    cancel: &tokio::sync::watch::Receiver<BackendRestartCancel>,
    least: BackendRestartCancel,
) -> Result<RestartedBackend<B>, String> {
    let (backend, mut events) = tokio::select! {
        biased;
        () = restart_cancelled(cancel, least) => {
            return Err(PROJECT_ENTRY_CANCELLED.to_owned());
        }
        launched = target.scope.run(B::resume(
            target.roots.clone(),
            spawn.clone(),
            session_id.clone(),
        )) => launched?,
    };
    let settled = if backend.session_id() == *session_id {
        tokio::select! {
            biased;
            () = restart_cancelled(cancel, least) => Err(PROJECT_ENTRY_CANCELLED.to_owned()),
            settled = settle_restart_replay(&mut events) => settled,
        }
    } else {
        Err("The backend resumed a different native session".to_owned())
    };
    match settled {
        Ok(()) => Ok(RestartedBackend {
            backend,
            events,
            scope: target.scope.clone(),
        }),
        Err(error) => {
            target
                .scope
                .run(shut_down_until_exited(backend.shutdown(), events))
                .await;
            Err(error)
        }
    }
}

/// Stops `running`, then resumes the same native session inside the
/// destination. `commit` runs only once the destination is proven usable; on
/// any later failure the session goes back to, and resumes in, the source.
pub async fn restart_backend_session<B, R, Stop>(
    session_id: SessionId,
    spawn: BackendSpawnConfig,
    relocation: BackendSessionRelocation,
    running: R,
    stop: impl FnOnce(R) -> Stop,
    commit: BackendRestartCommit,
    cancel: tokio::sync::watch::Receiver<BackendRestartCancel>,
) -> BackendRestartOutcome<B, R>
where
    B: Backend,
    Stop: std::future::Future<Output = Result<(), String>>,
{
    for target in [&relocation.source, &relocation.destination] {
        if let Err(error) = target
            .scope
            .run(crate::workbench::prepare_backend_execution(
                spawn.acp_agent.as_ref(),
            ))
            .await
        {
            return BackendRestartOutcome::Refused {
                backend: running,
                error,
            };
        }
    }
    if *cancel.borrow() != BackendRestartCancel::None {
        return BackendRestartOutcome::Refused {
            backend: running,
            error: PROJECT_ENTRY_CANCELLED.to_owned(),
        };
    }
    if let Err(error) = stop(running).await {
        return BackendRestartOutcome::Lost(error);
    }
    let mut relocated = false;
    let error = match B::relocate_stopped_session(&session_id, &relocation).await {
        Err(error) => error,
        Ok(()) => {
            relocated = true;
            match resume_at_restart_target::<B>(
                &session_id,
                &spawn,
                &relocation.destination,
                &cancel,
                BackendRestartCancel::Restore,
            )
            .await
            {
                Err(error) => error,
                Ok(binding) => match commit.await {
                    Ok(()) => return BackendRestartOutcome::Moved(binding),
                    Err(error) => {
                        binding
                            .scope
                            .run(shut_down_until_exited(
                                binding.backend.shutdown(),
                                binding.events,
                            ))
                            .await;
                        error
                    }
                },
            }
        }
    };
    tracing::error!(relocated, "Backend restart failed; restoring the source");
    if relocated
        && let Err(undo) = B::relocate_stopped_session(&session_id, &relocation.reversed()).await
    {
        return BackendRestartOutcome::Lost(format!(
            "{error}. The session could not be returned to its source: {undo}. Reopen the saved conversation before continuing."
        ));
    }
    if *cancel.borrow() == BackendRestartCancel::Abandon {
        return BackendRestartOutcome::Abandoned;
    }
    match resume_at_restart_target::<B>(
        &session_id,
        &spawn,
        &relocation.source,
        &cancel,
        BackendRestartCancel::Abandon,
    )
    .await
    {
        Ok(binding) => BackendRestartOutcome::Restored { binding, error },
        Err(_) if *cancel.borrow() == BackendRestartCancel::Abandon => {
            BackendRestartOutcome::Abandoned
        }
        Err(restore) => BackendRestartOutcome::Lost(format!(
            "{error}. The session could not be resumed in its source: {restore}. Reopen the saved conversation before continuing."
        )),
    }
}

pub(crate) type RunningBackend = (handle::BackendHandle, EventStream);

fn erase_restarted_backend<B: Backend>(
    binding: RestartedBackend<B>,
) -> RestartedBackend<handle::BackendHandle> {
    RestartedBackend {
        backend: handle::ScopedBackendHandle::bind(
            Box::new(binding.backend),
            binding.scope.clone(),
        ),
        events: binding.events,
        scope: binding.scope,
    }
}

async fn restart_erased_backend_session<B: Backend>(
    session_id: SessionId,
    spawn: BackendSpawnConfig,
    relocation: BackendSessionRelocation,
    running: RunningBackend,
    drain: BackendRestartDrain,
    commit: BackendRestartCommit,
    cancel: tokio::sync::watch::Receiver<BackendRestartCancel>,
) -> BackendRestartOutcome<handle::BackendHandle, RunningBackend> {
    match restart_backend_session::<B, _, _>(
        session_id,
        spawn,
        relocation,
        running,
        |(backend, mut events): RunningBackend| async move {
            backend.shutdown().await;
            while let Some(event) = events.recv_backend().await {
                drain
                    .events
                    .send(BackendRestartSourceEvent::Event(Box::new(event)))
                    .map_err(|_| {
                        "Project entry owner stopped while draining the source".to_owned()
                    })?;
            }
            drain
                .events
                .send(BackendRestartSourceEvent::Stopped)
                .map_err(|_| "Project entry owner stopped before source settlement".to_owned())?;
            drain.drained.await.map_err(|_| {
                "Project entry owner stopped before acknowledging source settlement".to_owned()
            })?
        },
        commit,
        cancel,
    )
    .await
    {
        BackendRestartOutcome::Refused { backend, error } => {
            BackendRestartOutcome::Refused { backend, error }
        }
        BackendRestartOutcome::Moved(binding) => {
            BackendRestartOutcome::Moved(erase_restarted_backend(binding))
        }
        BackendRestartOutcome::Restored { binding, error } => BackendRestartOutcome::Restored {
            binding: erase_restarted_backend(binding),
            error,
        },
        BackendRestartOutcome::Abandoned => BackendRestartOutcome::Abandoned,
        BackendRestartOutcome::Lost(error) => BackendRestartOutcome::Lost(error),
    }
}

pub(crate) enum BackendRestartSourceEvent {
    Event(Box<BackendEvent>),
    Stopped,
}

pub(crate) struct BackendRestartDrain {
    pub events: mpsc::UnboundedSender<BackendRestartSourceEvent>,
    /// The owner's verdict once the stopped source's stream is consumed: a
    /// source that did not settle its turn fails the restart.
    pub drained: tokio::sync::oneshot::Receiver<Result<(), String>>,
}

pub(crate) struct BackendRestartRequest {
    pub kind: BackendKind,
    pub use_mock_backend: bool,
    pub session_id: SessionId,
    pub spawn: BackendSpawnConfig,
    pub relocation: BackendSessionRelocation,
    pub running: RunningBackend,
    pub drain: BackendRestartDrain,
    pub commit: BackendRestartCommit,
    pub cancel: tokio::sync::watch::Receiver<BackendRestartCancel>,
}

/// Makes a stopped saved session resumable from `relocation.destination`.
pub(crate) async fn relocate_saved_session(
    kind: BackendKind,
    use_mock_backend: bool,
    provider_session_id: &SessionId,
    relocation: &BackendSessionRelocation,
) -> Result<(), String> {
    for target in [&relocation.source, &relocation.destination] {
        target
            .scope
            .run(crate::workbench::prepare_backend_execution(None))
            .await?;
    }
    if use_mock_backend {
        return mock::MockBackend::relocate_stopped_session(provider_session_id, relocation).await;
    }
    // Removed Tycode sessions have no native state left to relocate.
    with_backend_type!(kind, |B| B::relocate_stopped_session(provider_session_id, relocation)
        .await, removed => Ok(()))
}

pub(crate) async fn restart_agent_backend(
    request: BackendRestartRequest,
) -> BackendRestartOutcome<handle::BackendHandle, RunningBackend> {
    let BackendRestartRequest {
        kind,
        use_mock_backend,
        session_id,
        spawn,
        relocation,
        running,
        drain,
        commit,
        cancel,
    } = request;
    if use_mock_backend {
        return restart_erased_backend_session::<mock::MockBackend>(
            session_id, spawn, relocation, running, drain, commit, cancel,
        )
        .await;
    }
    with_backend_type!(kind, |B| restart_erased_backend_session::<B>(
        session_id, spawn, relocation, running, drain, commit, cancel
    )
    .await, removed => BackendRestartOutcome::Refused {
        backend: running,
        error: "Tycode backend has been removed".to_owned(),
    })
}

pub(crate) struct PreparedBackendBinding {
    pub backend: handle::BackendHandle,
    pub events: EventStream,
    pub provider_session_id: SessionId,
    pub ready: BackendBindingReadyEvidence,
}

pub(crate) async fn prepare_compacted_backend_binding(
    kind: BackendKind,
    spawn: BackendSpawnConfig,
    seed: BackendContextSeed,
) -> Result<PreparedBackendBinding, BackendBindingPrepareError> {
    with_backend_type!(kind, |B| {
        let (backend, events, provider_session_id, ready) =
            B::prepare_context_replacement(spawn, seed).await?;
        Ok(PreparedBackendBinding {
            backend: Box::new(backend),
            events,
            provider_session_id,
            ready,
        })
    }, removed => Err(BackendBindingPrepareError::SpawnFailed {
        backend_kind: kind,
        message: "Tycode backend has been removed".to_owned(),
    }))
}

pub(crate) async fn prepare_mock_compacted_backend_binding(
    kind: BackendKind,
    spawn: BackendSpawnConfig,
    seed: BackendContextSeed,
) -> Result<PreparedBackendBinding, BackendBindingPrepareError> {
    let (backend, events, provider_session_id, ready) =
        prepare_concrete_backend_binding::<mock::MockBackend>(kind, spawn, seed).await?;
    Ok(PreparedBackendBinding {
        backend: Box::new(backend),
        events,
        provider_session_id,
        ready,
    })
}

async fn prepare_concrete_backend_binding<B: Backend>(
    kind: BackendKind,
    spawn: BackendSpawnConfig,
    seed: BackendContextSeed,
) -> Result<(B, EventStream, SessionId, BackendBindingReadyEvidence), BackendBindingPrepareError> {
    let message = seed.render_hidden_bootstrap()?;
    let workspace_roots = seed.workspace_roots;
    let mut bootstrap_spawn = spawn.clone();
    bootstrap_spawn.context_bootstrap = true;
    bootstrap_spawn.startup_mcp_servers.clear();
    bootstrap_spawn.resolved_spawn_config.skills.clear();
    bootstrap_spawn.resolved_spawn_config.skill_selection = SkillSelection::Explicit;
    bootstrap_spawn.resolved_spawn_config.access_mode = BackendAccessMode::ReadOnly;
    let initial_input = SendMessagePayload {
        message,
        images: None,
        origin: None,
        tool_response: None,
    };
    let (bootstrap_backend, mut bootstrap_events) =
        B::spawn(workspace_roots.clone(), bootstrap_spawn, initial_input)
            .await
            .map_err(|message| BackendBindingPrepareError::SpawnFailed {
                backend_kind: kind,
                message,
            })?;
    let identity_before = bootstrap_backend.session_id();
    if identity_before.0.trim().is_empty() {
        bootstrap_backend.shutdown().await;
        return Err(BackendBindingPrepareError::ProviderIdentityMissing { backend_kind: kind });
    }
    let mut ready = match drain_prepared_binding_bootstrap(
        kind,
        identity_before.clone(),
        &mut bootstrap_events,
    )
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            bootstrap_backend.shutdown().await;
            return Err(error);
        }
    };
    let identity_after = bootstrap_backend.session_id();
    if identity_after != identity_before {
        bootstrap_backend.shutdown().await;
        return Err(BackendBindingPrepareError::ProviderIdentityChanged {
            backend_kind: kind,
            before: identity_before,
            after: identity_after,
        });
    }
    bootstrap_backend.shutdown().await;

    let (backend, mut events) = B::resume(workspace_roots, spawn, identity_after.clone())
        .await
        .map_err(|message| BackendBindingPrepareError::ResumeFailed {
            backend_kind: kind,
            provider_session_id: identity_after.clone(),
            message,
        })?;
    if let Err(error) = drain_prepared_binding_replay(kind, &mut events).await {
        backend.shutdown().await;
        return Err(error);
    }
    let resumed_identity = backend.session_id();
    if resumed_identity != identity_after {
        backend.shutdown().await;
        return Err(BackendBindingPrepareError::ProviderIdentityChanged {
            backend_kind: kind,
            before: identity_after,
            after: resumed_identity,
        });
    }
    ready.replay_or_setup_drained = true;
    ready.provider_session_id = resumed_identity.clone();
    Ok((backend, events, resumed_identity, ready))
}

async fn drain_prepared_binding_bootstrap(
    kind: BackendKind,
    provider_session_id: SessionId,
    events: &mut EventStream,
) -> Result<BackendBindingReadyEvidence, BackendBindingPrepareError> {
    let drain = async {
        let mut bootstrap_terminal_seen = false;
        while let Some(event) = events.recv_backend().await {
            match event {
                BackendEvent::Chat(ChatEvent::StreamEnd(_)) => {
                    bootstrap_terminal_seen = true;
                }
                BackendEvent::Chat(ChatEvent::TypingStatusChanged(false))
                    if bootstrap_terminal_seen =>
                {
                    return Ok(BackendBindingReadyEvidence {
                        backend_kind: kind,
                        provider_session_id,
                        bootstrap_terminal_seen: true,
                        provider_idle_seen: true,
                        replay_or_setup_drained: true,
                        unsafe_activity_observed: false,
                    });
                }
                BackendEvent::Chat(ChatEvent::MessageAdded(message))
                    if matches!(
                        message.sender,
                        protocol::MessageSender::Error | protocol::MessageSender::Warning
                    ) =>
                {
                    return Err(BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message: message.content,
                    });
                }
                BackendEvent::Chat(ChatEvent::OperationCancelled(cancelled)) => {
                    return Err(BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message: cancelled.message,
                    });
                }
                BackendEvent::Chat(ChatEvent::ToolRequest(request)) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("tool request {}", request.tool_call_id),
                    });
                }
                BackendEvent::Chat(ChatEvent::ToolExecutionCompleted(completion)) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("tool completion {}", completion.tool_call_id),
                    });
                }
                BackendEvent::Chat(ChatEvent::Orchestration(_)) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: "orchestration event".to_owned(),
                    });
                }
                BackendEvent::Chat(ChatEvent::ToolProgress(progress)) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("tool progress {:?}", progress.update),
                    });
                }
                BackendEvent::Chat(
                    ChatEvent::GoalChanged(Some(_)) | ChatEvent::GoalCompleted(_),
                ) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: "native goal event".to_owned(),
                    });
                }
                BackendEvent::Chat(ChatEvent::TaskUpdate(_)) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: "provider task state".to_owned(),
                    });
                }
                BackendEvent::ResumeReplayComplete(_) => {
                    return Err(BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message: "unexpected resume boundary during bootstrap".to_owned(),
                    });
                }
                BackendEvent::Chat(_)
                | BackendEvent::ModelRequestTokenUsage(_)
                | BackendEvent::Compaction(_) => {}
            }
        }
        Err(BackendBindingPrepareError::BootstrapStreamClosed { backend_kind: kind })
    };
    tokio::time::timeout(std::time::Duration::from_secs(300), drain)
        .await
        .map_err(|_| BackendBindingPrepareError::BootstrapTimedOut { backend_kind: kind })?
}

async fn drain_prepared_binding_replay(
    kind: BackendKind,
    events: &mut EventStream,
) -> Result<(), BackendBindingPrepareError> {
    let drain = async {
        loop {
            match events.recv_backend().await {
                Some(BackendEvent::Chat(ChatEvent::MessageAdded(message)))
                    if matches!(
                        message.sender,
                        protocol::MessageSender::Error | protocol::MessageSender::Warning
                    ) =>
                {
                    return Err(BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message: message.content,
                    });
                }
                Some(BackendEvent::Chat(ChatEvent::OperationCancelled(cancelled))) => {
                    return Err(BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message: cancelled.message,
                    });
                }
                Some(BackendEvent::Chat(ChatEvent::ToolRequest(request))) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("replayed tool request {}", request.tool_call_id),
                    });
                }
                Some(BackendEvent::Chat(ChatEvent::ToolExecutionCompleted(completion))) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("replayed tool completion {}", completion.tool_call_id),
                    });
                }
                Some(BackendEvent::Chat(ChatEvent::ToolProgress(progress))) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: format!("replayed tool progress {:?}", progress.update),
                    });
                }
                Some(BackendEvent::Chat(
                    ChatEvent::GoalChanged(Some(_)) | ChatEvent::GoalCompleted(_),
                ))
                | Some(BackendEvent::Chat(ChatEvent::TaskUpdate(_)))
                | Some(BackendEvent::Chat(ChatEvent::Orchestration(_))) => {
                    return Err(BackendBindingPrepareError::BootstrapUnsafeActivity {
                        backend_kind: kind,
                        activity: "replayed provider task or orchestration state".to_owned(),
                    });
                }
                Some(BackendEvent::Chat(_))
                | Some(BackendEvent::ModelRequestTokenUsage(_))
                | Some(BackendEvent::Compaction(_)) => {}
                Some(BackendEvent::ResumeReplayComplete(result)) => {
                    return result.map_err(|message| BackendBindingPrepareError::BootstrapFailed {
                        backend_kind: kind,
                        message,
                    });
                }
                None => {
                    return Err(BackendBindingPrepareError::BootstrapStreamClosed {
                        backend_kind: kind,
                    });
                }
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(300), drain)
        .await
        .map_err(|_| BackendBindingPrepareError::BootstrapTimedOut { backend_kind: kind })?
}

pub(crate) fn backend_fork_unsupported_message(backend_kind: BackendKind) -> String {
    format!("{backend_kind:?} backend does not support session fork")
}

pub(crate) fn empty_session_settings_schema(backend_kind: BackendKind) -> SessionSettingsSchema {
    SessionSettingsSchema {
        model_resolutions: Default::default(),
        backend_kind,
        fields: Vec::new(),
    }
}

pub(crate) fn session_settings_schema_for_backend(
    backend_kind: BackendKind,
) -> SessionSettingsSchema {
    with_backend_type!(backend_kind, |B| B::session_settings_schema(), removed => empty_session_settings_schema(backend_kind))
}

/// The host-level deep-configuration schema for a backend, if it exposes one.
pub(crate) fn backend_config_schema_for_backend(
    backend_kind: BackendKind,
) -> Option<BackendConfigSchema> {
    with_backend_type!(backend_kind, |B| B::backend_config_schema(), removed => None)
}

/// Host/build-level backend config schemas. This is a catalog of configurable
/// backends, not a projection of the current enabled-backend list.
pub(crate) fn backend_config_schema_catalog() -> Vec<BackendConfigSchema> {
    SUPPORTED_BACKENDS
        .into_iter()
        .filter_map(backend_config_schema_for_backend)
        .collect()
}

/// Drop keys/values that the backend's config schema does not accept. A backend
/// with no config schema sanitizes to empty (it stores no deep config).
pub(crate) fn sanitize_backend_config_values(
    backend_kind: BackendKind,
    values: &BackendConfigValues,
) -> BackendConfigValues {
    sanitize_backend_config_values_with_schema(
        backend_config_schema_for_backend(backend_kind).as_ref(),
        values,
    )
}

fn sanitize_backend_config_values_with_schema(
    schema: Option<&BackendConfigSchema>,
    values: &BackendConfigValues,
) -> BackendConfigValues {
    let Some(schema) = schema else {
        return BackendConfigValues::default();
    };
    let mut sanitized = BackendConfigValues::default();
    for (key, value) in &values.0 {
        let Some(field) = schema.fields.iter().find(|field| field.key == *key) else {
            continue;
        };
        if validate_backend_config_value(key, value, &field.field_type).is_ok() {
            sanitized.0.insert(key.clone(), value.clone());
        }
    }
    sanitized
}

pub(crate) fn validate_backend_config_values(
    backend_kind: BackendKind,
    values: &BackendConfigValues,
) -> Result<BackendConfigValues, String> {
    validate_backend_config_values_with_schema(
        backend_kind,
        backend_config_schema_for_backend(backend_kind).as_ref(),
        values,
    )
}

fn validate_backend_config_values_with_schema(
    backend_kind: BackendKind,
    schema: Option<&BackendConfigSchema>,
    values: &BackendConfigValues,
) -> Result<BackendConfigValues, String> {
    if values.0.is_empty() {
        return Ok(BackendConfigValues::default());
    }
    let Some(schema) = schema else {
        return Err(format!(
            "{backend_kind:?} does not support backend configuration"
        ));
    };
    let mut sanitized = BackendConfigValues::default();
    for (key, value) in &values.0 {
        let Some(field) = schema.fields.iter().find(|field| field.key == *key) else {
            return Err(format!(
                "{backend_kind:?} backend config key '{key}' is not defined by its schema"
            ));
        };
        validate_backend_config_value(key, value, &field.field_type)
            .map_err(|err| format!("{backend_kind:?} backend config invalid: {err}"))?;
        sanitized.0.insert(key.clone(), value.clone());
    }
    Ok(sanitized)
}

fn validate_backend_config_value(
    key: &str,
    value: &SessionSettingValue,
    field_type: &BackendConfigFieldType,
) -> Result<(), String> {
    if matches!(value, SessionSettingValue::Null) {
        if let BackendConfigFieldType::Select {
            nullable: false, ..
        } = field_type
        {
            return Err(format!("backend config '{}' does not accept null", key));
        }
        return Ok(());
    }
    match (value, field_type) {
        (SessionSettingValue::String(_), BackendConfigFieldType::Text { .. }) => Ok(()),
        (SessionSettingValue::String(_), BackendConfigFieldType::Secret { .. }) => Ok(()),
        (SessionSettingValue::String(actual), BackendConfigFieldType::Select { options, .. }) => {
            if options.iter().any(|option| option.value == *actual) {
                Ok(())
            } else {
                Err(format!(
                    "invalid backend config '{}' value '{}'",
                    key, actual
                ))
            }
        }
        (SessionSettingValue::Bool(_), BackendConfigFieldType::Toggle { .. }) => Ok(()),
        (
            SessionSettingValue::Integer(actual),
            BackendConfigFieldType::Integer { min, max, .. },
        ) if (*min..=*max).contains(actual) => Ok(()),
        _ => Err(format!("invalid backend config '{}' type", key)),
    }
}

pub(crate) fn resolve_backend_session_settings(
    backend_kind: BackendKind,
    config: &BackendSpawnConfig,
) -> SessionSettingsValues {
    with_backend_type!(backend_kind, |B| B::resolve_session_settings(config), removed => SessionSettingsValues::default())
}

pub(crate) fn validate_session_settings_values(
    schema: &SessionSettingsSchema,
    values: &SessionSettingsValues,
) -> Result<(), String> {
    let fields_by_key = schema
        .fields
        .iter()
        .map(|field| (field.key.as_str(), field))
        .collect::<HashMap<_, _>>();

    for (key, value) in &values.0 {
        let Some(field) = fields_by_key.get(key.as_str()) else {
            return Err(format!(
                "unknown session setting '{}' for backend {:?}",
                key, schema.backend_kind
            ));
        };
        validate_session_setting_value(key, value, field, values)?;
    }

    Ok(())
}

pub(crate) fn validate_runtime_session_settings_update(
    backend_kind: BackendKind,
    current: &SessionSettingsValues,
    update: &SessionSettingsValues,
) -> Result<(), String> {
    with_backend_type!(backend_kind, |B| B::validate_runtime_session_settings_update(current, update), removed => Err("Tycode backend has been removed".to_owned()))
}

pub(crate) fn sanitize_session_settings_values(
    schema: &SessionSettingsSchema,
    values: &SessionSettingsValues,
) -> SessionSettingsValues {
    let mut sanitized = SessionSettingsValues::default();
    for (key, value) in &values.0 {
        let Some(field) = schema.fields.iter().find(|field| field.key == *key) else {
            continue;
        };
        if validate_session_setting_value(key, value, field, values).is_ok() {
            sanitized.0.insert(key.clone(), value.clone());
        }
    }
    sanitized
}

pub(crate) fn apply_session_settings_update(
    values: &mut SessionSettingsValues,
    update: &SessionSettingsValues,
) {
    for (key, value) in &update.0 {
        match value {
            SessionSettingValue::Null => {
                values.0.remove(key);
            }
            _ => {
                values.0.insert(key.clone(), value.clone());
            }
        }
    }
}

pub(crate) fn builtin_tier_config(kind: BackendKind) -> BackendTierConfig {
    with_backend_type!(kind, |B| B::builtin_tier_config(), removed => BackendTierConfig::default())
}

pub(crate) fn skill_delivery(kind: BackendKind) -> crate::backend::customization::SkillDelivery {
    with_backend_type!(kind, |B| B::skill_delivery(),
        removed => crate::backend::customization::SkillDelivery::NamesOnly)
}

pub(crate) fn resolve_settings<F>(
    config: &BackendSpawnConfig,
    schema: &SessionSettingsSchema,
    cost_hint_defaults: F,
) -> SessionSettingsValues
where
    F: Fn(SpawnCostHint) -> SessionSettingsValues,
{
    let mut resolved = SessionSettingsValues::default();

    if let Some(hint) = config.cost_hint {
        resolved.0.extend(cost_hint_defaults(hint).0);
    }

    if let Some(session_settings) = config.session_settings.as_ref() {
        apply_session_settings_update(&mut resolved, session_settings);
    }

    for field in &schema.fields {
        if !resolved.0.contains_key(&field.key)
            && let Some(default) = schema_field_default(&field.field_type)
        {
            resolved.0.insert(field.key.clone(), default);
        }
    }

    resolved
}

fn session_settings_from_json(value: Value) -> Result<SessionSettingsValues, String> {
    let Value::Object(values) = value else {
        return Err("backend settings must be an object".to_owned());
    };
    values
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                Value::String(value) => SessionSettingValue::String(value),
                Value::Bool(value) => SessionSettingValue::Bool(value),
                Value::Null => SessionSettingValue::Null,
                Value::Number(value) if value.is_i64() => {
                    SessionSettingValue::Integer(value.as_i64().expect("integer checked"))
                }
                _ => return Err(format!("unsupported backend setting value for {key}")),
            };
            Ok((key, value))
        })
        .collect::<Result<_, _>>()
        .map(SessionSettingsValues)
}

pub(crate) fn session_settings_to_json(values: &SessionSettingsValues) -> Value {
    let mut object = serde_json::Map::with_capacity(values.0.len());
    for (key, value) in &values.0 {
        object.insert(key.clone(), session_setting_value_to_json(value));
    }
    Value::Object(object)
}

pub(crate) fn render_combined_spawn_instructions(config: &ResolvedSpawnConfig) -> Option<String> {
    render_spawn_instructions(config, config.access_mode == BackendAccessMode::ReadOnly)
}

fn render_spawn_instructions(
    config: &ResolvedSpawnConfig,
    include_read_only: bool,
) -> Option<String> {
    let mut sections = Vec::new();
    if include_read_only {
        sections.push(READ_ONLY_ACCESS_MODE_INSTRUCTIONS.to_string());
    }
    if let Some(guidance) = config.reply_image_guidance() {
        sections.push(guidance.to_owned());
    }
    if !config.builtin_steering.trim().is_empty() {
        sections.push(config.builtin_steering.trim().to_string());
    }
    if let Some(instructions) = config
        .instructions
        .as_ref()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
    {
        sections.push(format!("Custom agent instructions:\n{instructions}"));
    }
    if !config.steering_body.trim().is_empty() {
        sections.push(format!("Steering:\n{}", config.steering_body.trim()));
    }
    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

pub(crate) fn schema_field_default(
    field_type: &SessionSettingFieldType,
) -> Option<SessionSettingValue> {
    match field_type {
        SessionSettingFieldType::Select {
            default: Some(default),
            ..
        } => Some(SessionSettingValue::String(default.clone())),
        SessionSettingFieldType::Select { default: None, .. } => None,
        SessionSettingFieldType::Toggle { default } => Some(SessionSettingValue::Bool(*default)),
        SessionSettingFieldType::Integer { default, .. } => {
            Some(SessionSettingValue::Integer(*default))
        }
    }
}

fn validate_session_setting_value(
    key: &str,
    value: &SessionSettingValue,
    field: &SessionSettingField,
    values: &SessionSettingsValues,
) -> Result<(), String> {
    let field_type = &field.field_type;
    if matches!(value, SessionSettingValue::Null) {
        if let SessionSettingFieldType::Select {
            nullable: false, ..
        } = field_type
        {
            return Err(format!("session setting '{}' does not accept null", key));
        }
        return Ok(());
    }

    match (value, field_type) {
        (SessionSettingValue::String(actual), SessionSettingFieldType::Select { .. }) => {
            if field
                .select_options(values)
                .is_some_and(|options| options.iter().any(|option| option.value == *actual))
            {
                Ok(())
            } else {
                Err(format!(
                    "invalid session setting '{}' value '{}'",
                    key, actual
                ))
            }
        }
        (SessionSettingValue::Bool(_), SessionSettingFieldType::Toggle { .. }) => Ok(()),
        (
            SessionSettingValue::Integer(actual),
            SessionSettingFieldType::Integer { min, max, .. },
        ) if (*min..=*max).contains(actual) => Ok(()),
        _ => Err(format!("invalid session setting '{}' type", key)),
    }
}

fn session_setting_value_to_json(value: &SessionSettingValue) -> Value {
    match value {
        SessionSettingValue::String(value) => Value::String(value.clone()),
        SessionSettingValue::Bool(value) => Value::Bool(*value),
        SessionSettingValue::Integer(value) => Value::Number((*value).into()),
        SessionSettingValue::Null => Value::Null,
    }
}

/// Lines added and removed between two versions of a file.
///
/// Trims the common prefix and suffix first, so replacing one line of three
/// reports `+1 -1` rather than `+3 -3`. Backends feed this into
/// `ToolExecutionResult::ModifyFile`, which is what a finished diff card shows
/// in its `+A -B` footer.
///
/// Shared because it was copied: claude.rs and acp/backend.rs held
/// byte-identical implementations, and acp/tools.rs held a third that reported
/// `(0, 0)` whenever the two versions had the same number of lines — a one-line
/// edit, the most common kind. That one had no callers and is gone.
pub(crate) fn estimate_line_delta(before: &str, after: &str) -> (u64, u64) {
    let before_lines = if before.is_empty() {
        Vec::new()
    } else {
        before.lines().collect::<Vec<_>>()
    };
    let after_lines = if after.is_empty() {
        Vec::new()
    } else {
        after.lines().collect::<Vec<_>>()
    };

    let mut start = 0usize;
    while start < before_lines.len()
        && start < after_lines.len()
        && before_lines[start] == after_lines[start]
    {
        start += 1;
    }

    let mut end_before = before_lines.len();
    let mut end_after = after_lines.len();
    while end_before > start
        && end_after > start
        && before_lines[end_before - 1] == after_lines[end_after - 1]
    {
        end_before -= 1;
        end_after -= 1;
    }

    (
        end_after.saturating_sub(start) as u64,
        end_before.saturating_sub(start) as u64,
    )
}

pub(crate) fn startup_drop_cancels_workers(kind: BackendKind) -> bool {
    with_backend_type!(kind, |B| B::startup_drop_cancels_workers(), removed => false)
}

pub(crate) fn session_is_resumable(
    kind: BackendKind,
    session_id: &SessionId,
    workspace_roots: &[String],
    resolved: &ResolvedSpawnConfig,
) -> bool {
    with_backend_type!(kind, |B| B::session_is_resumable(session_id, workspace_roots, resolved), removed => false)
}

pub(crate) fn helper_session_settings(
    kind: BackendKind,
    settings: Option<&SessionSettingsValues>,
) -> Option<SessionSettingsValues> {
    with_backend_type!(kind, |B| B::helper_session_settings(settings), removed => None)
}

pub(crate) async fn discover(
    kind: BackendKind,
    context: &BackendProbeContext,
) -> Result<BackendDiscovery, String> {
    #[cfg(any(test, feature = "test-support"))]
    if context.has_mock_discovery() {
        return mock::MockBackend::discover(context)
            .await
            .map_err(String::from);
    }
    with_backend_type!(kind, |B| B::discover(context).await.map_err(String::from), removed => Err("Tycode backend has been removed".to_owned()))
}

pub(crate) fn has_dynamic_session_schema(kind: BackendKind) -> bool {
    with_backend_type!(kind, |B| B::has_dynamic_session_schema(), removed => false)
}

pub(crate) fn token_usage_tracking_mode(kind: BackendKind) -> TokenUsageTrackingMode {
    with_backend_type!(kind, |B| B::token_usage_tracking_mode(), removed => TokenUsageTrackingMode::Messages)
}

pub(crate) async fn native_settings_snapshot(
    kind: BackendKind,
    context: &BackendProbeContext,
) -> Option<protocol::BackendNativeSettingsSnapshot> {
    with_backend_type!(kind, |B| B::native_settings_snapshot(context).await, removed => None)
}

pub(crate) async fn write_native_settings(
    kind: BackendKind,
    settings: Value,
    context: &BackendProbeContext,
) -> NativeSettingsWriteOutcome {
    with_backend_type!(kind, |B| B::write_native_settings(settings, context).await, removed => NativeSettingsWriteOutcome {
        result: Err("Tycode backend has been removed".to_owned()),
        refresh_required: false,
    })
}

pub(crate) fn terminal_errors_are_retryable(kind: BackendKind) -> bool {
    with_backend_type!(kind, |B| B::terminal_errors_are_retryable(), removed => false)
}

pub(crate) fn resolve_tier_config(
    kind: BackendKind,
    schema: Option<&SessionSettingsSchema>,
    values: &SessionSettingsValues,
) -> Result<Option<BackendTierConfig>, String> {
    with_backend_type!(kind, |B| B::resolve_tier_config(schema, values), removed => Ok(None))
}

pub(crate) fn default_persisted_tier_config(kind: BackendKind) -> Option<BackendTierConfig> {
    with_backend_type!(kind, |B| B::default_persisted_tier_config(), removed => None)
}

pub(crate) fn discovery_policy(kind: BackendKind) -> DiscoveryPolicy {
    with_backend_type!(kind, |B| B::discovery_policy(), removed => DiscoveryPolicy::default())
}

fn resolve_storage_root(
    kind: BackendKind,
    configured: Option<&std::path::Path>,
) -> Result<Option<PathBuf>, String> {
    with_backend_type!(kind, |B| B::resolve_storage_root(configured), removed => Ok(None))
}

pub(crate) fn native_session_id_is_valid(kind: BackendKind, session_id: &SessionId) -> bool {
    with_backend_type!(kind, |B| B::native_session_id_is_valid(session_id), removed => true)
}

pub(crate) fn stored_session_is_resumable(
    kind: BackendKind,
    id: &SessionId,
    stored_resumable: bool,
    has_parent: bool,
    superseded: bool,
    storage: &BackendStorage,
) -> bool {
    with_backend_type!(kind, |B| B::stored_session_is_resumable(id, stored_resumable, has_parent, superseded, storage), removed => false)
}

pub(crate) fn default_child_workspace_roots(
    kind: BackendKind,
    parent_roots: &[String],
) -> Vec<String> {
    with_backend_type!(kind, |B| B::default_child_workspace_roots(parent_roots), removed => Vec::new())
}

pub(crate) fn default_launch_profile(kind: BackendKind) -> protocol::LaunchProfile {
    with_backend_type!(kind, |B| B::default_launch_profile(), removed => protocol::LaunchProfile {
        id: protocol::LaunchProfileId("tycode:default".to_owned()),
        kind: protocol::LaunchProfileKind::BackendDefault,
        label: "Tycode".to_owned(),
        description: None,
        backend_kind: kind,
        session_settings: SessionSettingsValues::default(),
    })
}

pub(crate) fn default_launch_config(kind: BackendKind) -> Option<protocol::AcpAgentSpec> {
    with_backend_type!(kind, |B| B::default_launch_config(), removed => None)
}

pub(crate) fn backend_slug(backend_kind: protocol::BackendKind) -> &'static str {
    match backend_kind {
        protocol::BackendKind::Tycode => "tycode",
        protocol::BackendKind::Kiro => "kiro",
        protocol::BackendKind::Claude => "claude",
        protocol::BackendKind::Codex => "codex",
        protocol::BackendKind::Antigravity => "antigravity",
        protocol::BackendKind::Hermes => "hermes",
        protocol::BackendKind::Grok => "grok",
        protocol::BackendKind::Bob => "bob",
        protocol::BackendKind::Opencode => "opencode",
        protocol::BackendKind::Muse => "muse",
    }
}

pub(crate) fn backend_launch_profile_label(backend_kind: protocol::BackendKind) -> &'static str {
    match backend_kind {
        protocol::BackendKind::Tycode => "Tycode",
        protocol::BackendKind::Kiro => "Kiro",
        protocol::BackendKind::Claude => "Claude",
        protocol::BackendKind::Codex => "Codex",
        protocol::BackendKind::Antigravity => "Antigravity",
        protocol::BackendKind::Hermes => "Hermes",
        protocol::BackendKind::Grok => "Grok",
        protocol::BackendKind::Bob => "IBM Bob",
        protocol::BackendKind::Opencode => "OpenCode",
        protocol::BackendKind::Muse => "Muse",
    }
}

pub(crate) fn validate_custom_launch_profile(
    profile: &settings_model::HostLaunchProfileConfig,
) -> Result<(), String> {
    for kind in SUPPORTED_BACKENDS {
        if let Some(error) = with_backend_type!(kind, |B| B::reserved_launch_profile_error(&profile.id), removed => None)
        {
            return Err(error);
        }
    }
    with_backend_type!(profile.backend_kind, |B| B::validate_launch_config(&profile.id, profile.acp.as_ref()), removed => Err("Tycode has been removed".to_owned()))
}

pub(crate) fn learning_analyzer_capability(
    kind: BackendKind,
) -> protocol::LearningAnalyzerCapability {
    if SUPPORTED_BACKENDS.contains(&kind) {
        protocol::LearningAnalyzerCapability::TextAnalysis
    } else {
        protocol::LearningAnalyzerCapability::Unsupported {
            reason: "This backend has been removed".into(),
        }
    }
}
