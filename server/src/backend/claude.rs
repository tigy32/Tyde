use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backend::subprocess::{AsyncCommandGroup, AsyncGroupChild};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::fs as tokio_fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use protocol::{
    BackendAccessMode, CapacityBucket, CapacityBucketId, CapacityBucketStatus, CapacityCoverage,
    CapacityMeasure, CapacityReport, CapacityReset, CapacityScope, CapacitySource,
    CapacityUnavailableReason, CapacityWindow, ClaudeLimitType, ContextBreakdown,
    CurrentContextUsage, ExitPlanModeDecision, ImageData, MessageTokenUsage, ModelInfo, NativeTool,
    NativeToolCatalog, NativeToolKind, ReasoningData, SendMessageToolResponse, SessionId,
    SlashCommand, SlashCommandCatalog, TokenUsage, TokenUsageScope, TokenUsageUnavailableReason,
    ToolExecutionMode, ToolExecutionOutcome, ToolExecutionResult, ToolProgressData,
    ToolProgressUpdate, ToolRequestType, ToolUseData, ValueProvenance, WorkflowAgentState,
    WorkflowAgentStatus, WorkflowRunState, WorkflowRunStatus,
};

use crate::backend::claude_skills::{
    CLAUDE_PLUGIN_DIR_FLAG, ClaudeSkillPlugin, InitFrameVerdict, PreparedSkill,
    degraded_default_notice, help_text_supports_plugin_dir, native_skill_overlay,
    unsupported_plugin_dir_notice, verify_init_frame, verify_plugin_inventory,
};
use crate::backend::customization::SkillSelection;
use crate::backend::turn_emitter::{
    AgentName, AssistantMessagePayload, ResponseHandle, RetryAttemptPayload, StreamEndPayload,
    TurnEmitter,
};
use crate::backend::{
    AgentIdentity, BackendDiscoveryError, CancelBackgroundTaskOutcome,
    READ_ONLY_ACCESS_MODE_INSTRUCTIONS, SessionCommand, StartupMcpServer, StartupMcpTransport,
    normalize_mcp_call_tool_result,
};
use crate::sub_agent::SubAgentEmitter;
use crate::subprocess::ImageAttachment;

/// Per-sub-agent stream state, tracking its own summary and segment.
struct SubAgentStream {
    summary: ClaudeStdoutSummary,
    segment: SegmentState,
    message_id: String,
    /// A local ClaudeInner that routes events to the sub-agent's channel.
    inner: Arc<ClaudeInner>,
    /// The parent's Task tool_use id — the `tool_call_id` for live
    /// `ToolProgress` updates on the parent's Task tool card.
    parent_tool_use_id: String,
    parent_tool_name: String,
    /// Id of the spawned sub-agent (from `SubAgentHandle`), included in
    /// progress updates so the frontend can link to the sub-agent view.
    agent_id: protocol::AgentId,
    agent_name: String,
    name_update_tx: Option<mpsc::UnboundedSender<String>>,
    /// Host side of the relay; closed once the host tears the child down.
    relay_events: mpsc::UnboundedSender<ChatEvent>,
    /// Emitter of the PARENT agent, used for the progress updates above.
    parent_emitter: Arc<TurnEmitter>,
    last_progress_emit: std::time::Instant,
    /// How the CLI classified this sub-agent's execution lifecycle.
    /// Background agents keep streaming their own output *after* the parent
    /// receives the synthetic "launched" tool_result, so their stream must
    /// be finalized on the `task_notification` completion frame rather than
    /// torn down early when that placeholder tool_result arrives.
    execution: SubAgentExecution,
    /// Lifetime telemetry. `ClaudeStdoutSummary::tool_calls` is phase-local
    /// and is cleared after every tool result, so it cannot back the parent
    /// card's final count.
    seen_tool_call_ids: HashSet<String>,
    last_tool_name: Option<String>,
    reported_total_tokens: Option<u64>,
    execution_failed: bool,
    pending_terminal: Option<(String, Option<String>)>,
    pending_parent_progress: VecDeque<ToolProgressData>,
    /// Claude Code's native agent id (`task_id` of its `local_agent` task).
    /// A `SendMessage` resume reuses it under a new `tool_use_id`.
    native_task_id: Option<String>,
    /// The session can stop this run on its own, by its parent's card.
    stoppable: bool,
}

/// A finished background child whose relay stays open so a later
/// `SendMessage` resume of the same native agent continues in the same Tyde
/// agent instead of registering a duplicate.
struct ParkedSubAgent {
    /// The child's content frames keep the `parent_tool_use_id` of its
    /// original spawn on every resumed run, so its stream stays keyed here.
    route_key: String,
    inner: Arc<ClaudeInner>,
    agent_id: protocol::AgentId,
    agent_name: String,
    name_update_tx: Option<mpsc::UnboundedSender<String>>,
    relay_events: mpsc::UnboundedSender<ChatEvent>,
}

/// Finished background children, keyed by native task id.
type ParkedSubAgents = HashMap<String, ParkedSubAgent>;

/// Child registration bookkeeping owned by the persistent stdout reader.
#[derive(Default)]
struct SubAgentLedger {
    known: HashSet<String>,
    pending_spawns: HashMap<String, SubAgentSpawnSpec>,
    parked: ParkedSubAgents,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SubAgentExecution {
    #[default]
    Unknown,
    Foreground,
    Background,
}

#[derive(Default)]
struct PendingSubAgentPrompt {
    tool_use_id: String,
    partial_json: String,
}

const CLAUDE_AGENT_NAME: &str = "claude";
const CLAUDE_FREE_TEXT_SENTINEL: &str = "TYDE_FREE_TEXT";
const CLAUDE_FREE_TEXT_OTHER: &str = "Other";

const CLAUDE_DEFAULT_PERMISSION_MODE: &str = "bypassPermissions";
/// How long the stdout reader waits for a finished turn's finalizer to hand
/// off before adopting a CLI wake turn. Bounded because the reader is blocked
/// meanwhile; the frames it is waiting to route simply queue behind it.
const CLAUDE_WAKE_QUIESCE_WAIT: Duration = Duration::from_secs(5);
// Claude plan mode blocks build/test Bash; ReadOnly is advisory in Tyde.
const CLAUDE_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a startup MCP server that was still connecting is looked at again.
/// Far coarser than the startup gate's 25ms because nothing waits on the answer
/// — the session is already running by the time this polls.
const CLAUDE_MCP_RECHECK_INTERVAL: Duration = Duration::from_millis(500);
/// How long a session will hold its output waiting for the CLI to report which
/// skills it loaded. Matches the provider-process handshake timeout.
const CLAUDE_SKILL_VERIFICATION_TIMEOUT: Duration = CLAUDE_INITIALIZE_TIMEOUT;
/// How much output a session will hold while waiting to learn whether it has
/// its skills. Generous enough that a normal first response never trips it, and
/// bounded so a CLI that never reports cannot grow the buffer without limit.
const CLAUDE_HELD_BACK_FRAME_LIMIT: usize = 512;
const CLAUDE_HELD_BACK_BYTE_LIMIT: usize = 4 * 1024 * 1024;

const CLAUDE_CONTROL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const CLAUDE_COMPACTION_TIMEOUT: Duration = Duration::from_secs(300);
/// The one CLI tool that moves a live session's working directory, and with it
/// the session file Tyde resumes from. See `build_claude_cli_args`.
const SESSION_RELOCATING_TOOL: &str = "EnterWorktree";
const TYDE_CLAUDE_BIN_ENV: &str = "TYDE_CLAUDE_BIN";

static CLAUDE_TURN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct ClaudeCommandHandle {
    inner: Arc<ClaudeInner>,
}

impl ClaudeCommandHandle {
    pub async fn execute(&self, command: SessionCommand) -> Result<(), String> {
        ClaudeInner::execute_arc(Arc::clone(&self.inner), command).await
    }

    async fn cancel_background_task(&self, tool_call_id: &str) -> CancelBackgroundTaskOutcome {
        ClaudeInner::cancel_background_task_arc(Arc::clone(&self.inner), tool_call_id).await
    }

    async fn send_message_payload(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> Result<(), String> {
        match ClaudeInner::send_message(
            Arc::clone(&self.inner),
            payload.message,
            protocol_images_to_attachments(payload.images),
            payload.tool_response,
            payload.origin,
        )
        .await?
        {
            ClaudeSendAdmission::Handled => Ok(()),
            // Busy sends flow through `send_message_with_outcome`, which
            // hands the message back for requeueing. This legacy path has no
            // way to return it, so a busy result here is an invariant breach
            // and must be visible rather than silently dropped.
            ClaudeSendAdmission::Busy => {
                self.inner
                    .emit_error("Claude is busy with another turn; the message was not delivered.");
                Err("Claude backend was busy on a path that cannot requeue".to_string())
            }
        }
    }

    /// Like `send_message_payload`, but reports a busy backend by handing the
    /// payload back to the caller instead of failing.
    async fn send_message_with_outcome(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> Result<ClaudeSendAdmission, String> {
        ClaudeInner::send_message(
            Arc::clone(&self.inner),
            payload.message,
            protocol_images_to_attachments(payload.images),
            payload.tool_response,
            payload.origin,
        )
        .await
    }

    async fn steer(&self, payload: protocol::SendMessagePayload) -> crate::backend::SteerOutcome {
        self.inner.steer(payload).await
    }

    fn compaction_capability(&self) -> BackendCompactionCapability {
        self.inner.compaction_capability.borrow().clone()
    }

    async fn native_tool_catalog(&self) -> Option<NativeToolCatalog> {
        self.inner
            .state
            .with(|state| {
                if state.closing
                    || state
                        .stale_process_generation
                        .is_some_and(|stale| state.process_generation <= stale)
                {
                    return None;
                }
                state.native_tool_catalog.clone()
            })
            .await
    }

    async fn begin_compaction(&self, request: BackendCompactionRequest) -> BackendCompactionStart {
        ClaudeInner::begin_compaction(Arc::clone(&self.inner), request).await
    }
}

#[derive(Clone)]
pub struct ClaudeSession {
    inner: Arc<ClaudeInner>,
}

struct ClaudeSpawnMode<'a> {
    no_session_persistence: bool,
    fork_from_session_id: Option<String>,
    startup_mcp_servers: &'a [StartupMcpServer],
    steering_content: Option<&'a str>,
    agent_identity: Option<&'a AgentIdentity>,
    tools_disabled: bool,
    skills: ClaudeSkillExposure,
}

struct ClaudeForkConfig<'a> {
    from_session_id: &'a str,
    startup_mcp_servers: &'a [StartupMcpServer],
    steering_content: Option<&'a str>,
    agent_identity: Option<&'a AgentIdentity>,
    tools_disabled: bool,
    skills: ClaudeSkillExposure,
}

/// What the session ended up doing about skills, carried from the one place
/// that materializes into the session state that outlives every respawn.
#[derive(Debug, Default)]
struct ClaudeSkillExposure {
    plugin: Option<Arc<ClaudeSkillPlugin>>,
    /// `tyde-skills:<name>` for every materialized skill. The `init` frame must
    /// report all of these before the session's first prompt.
    expected: Vec<String>,
    /// User-visible notice for a Default session that started degraded. Never a
    /// silent omission.
    degraded_notice: Option<String>,
}

/// Decide how a Claude session exposes its selected skills, and materialize the
/// session plugin.
///
/// **Nothing about a skill stops a session from starting.** A skill that cannot
/// be exposed — a refusal, an unreadable body, a name collision, a CLI too old
/// for `--plugin-dir` — costs
/// the session that one capability. Refusing to start costs it that capability
/// *and* every other skill, the agent, and the conversation, which is a strictly
/// worse answer to the same problem. This holds for an explicit selection too:
/// a custom agent short one skill is still the agent the user asked for.
///
/// **What is never allowed is silence.** Every omission produces a user-visible
/// notice naming the skill and the reason, and the overlay is built solely from
/// the skills that actually materialized, so the model is never told about a
/// skill this session does not have.
///
/// There is deliberately no fallback to pasting bodies into a local prompt: that
/// is the behaviour this work removes, and doing it silently on a capability
/// miss would make the regression invisible.
async fn claude_prepare_skills(
    config: &BackendSpawnConfig,
    workspace_root: &str,
) -> (ClaudeSkillExposure, ClaudeSkillSteering) {
    let selected = &config.resolved_spawn_config.skills;
    let selection = config.resolved_spawn_config.skill_selection;
    if selected.is_empty() {
        return (ClaudeSkillExposure::default(), ClaudeSkillSteering::None);
    }

    // Every exit below that gives up on skills routes through this, so no path
    // can drop one without telling the user which and why.
    let without_skills = |notice: String| {
        tracing::warn!("{notice}");
        (
            ClaudeSkillExposure {
                plugin: None,
                expected: Vec::new(),
                degraded_notice: Some(notice),
            },
            ClaudeSkillSteering::None,
        )
    };

    match claude_supports_plugin_dir().await {
        Ok(true) => {}
        Ok(false) => return without_skills(unsupported_plugin_dir_notice()),
        Err(error) => {
            return without_skills(format!(
                "Tyde started this Claude session without its {} selected skill(s): {error}",
                selected.len()
            ));
        }
    }

    let outcome = match ClaudeSkillPlugin::prepare(None, selected) {
        Ok(outcome) => outcome,
        Err(err) => {
            return without_skills(format!(
                "Tyde started this Claude session without its {} selected skill(s): {err}",
                selected.len()
            ));
        }
    };
    for refusal in &outcome.refusals {
        tracing::warn!("Claude skill materialization: {}", refusal.describe());
    }

    let degraded_notice =
        (!outcome.refusals.is_empty()).then(|| degraded_default_notice(&outcome.refusals));

    let Some(plugin) = outcome.plugin else {
        // Every selected skill was refused. The session still starts, but never
        // silently: the notice above names each one.
        return (
            ClaudeSkillExposure {
                plugin: None,
                expected: Vec::new(),
                degraded_notice,
            },
            ClaudeSkillSteering::None,
        );
    };

    // Zero-provider, pre-start, machine-readable: find out whether the CLI
    // actually loaded this root before the session process exists. Catches every
    // *global* failure — a rejected flag, an unreadable manifest, a disabled
    // plugin — early enough to tell the user in one notice instead of letting
    // each skill turn up missing mid-turn.
    if let Err(err) = claude_verify_plugin_loaded(plugin.root(), workspace_root).await {
        let mut notice = format!(
            "Tyde started this Claude session without its {} selected skill(s): {err}.",
            selected.len()
        );
        if let Some(refused) = degraded_notice.as_deref() {
            notice.push_str("\n\n");
            notice.push_str(refused);
        }
        return without_skills(notice);
    }

    let expected = plugin.exposed().to_vec();
    tracing::debug!(
        "Claude session exposes {} skill(s) via {}: {}",
        expected.len(),
        plugin.root().display(),
        expected.join(", ")
    );
    (
        ClaudeSkillExposure {
            plugin: Some(Arc::new(plugin)),
            expected,
            degraded_notice,
        },
        ClaudeSkillSteering::Native(selection, outcome.prepared),
    )
}

impl ClaudeSession {
    async fn spawn_with_skills(
        workspace_roots: &[String],
        startup_mcp_servers: &[StartupMcpServer],
        steering_content: Option<&str>,
        agent_identity: Option<&AgentIdentity>,
        tools_disabled: bool,
        skills: ClaudeSkillExposure,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), String> {
        Self::spawn_with_mode(
            workspace_roots,
            ClaudeSpawnMode {
                no_session_persistence: false,
                fork_from_session_id: None,
                startup_mcp_servers,
                steering_content,
                agent_identity,
                tools_disabled,
                skills,
            },
        )
        .await
    }

    pub async fn spawn_ephemeral(
        workspace_roots: &[String],
        startup_mcp_servers: &[StartupMcpServer],
        steering_content: Option<&str>,
        agent_identity: Option<&AgentIdentity>,
        tools_disabled: bool,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), String> {
        Self::spawn_with_mode(
            workspace_roots,
            ClaudeSpawnMode {
                no_session_persistence: true,
                fork_from_session_id: None,
                startup_mcp_servers,
                steering_content,
                agent_identity,
                tools_disabled,
                skills: ClaudeSkillExposure::default(),
            },
        )
        .await
    }

    async fn fork(
        workspace_roots: &[String],
        fork_config: ClaudeForkConfig<'_>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), String> {
        let from_session_id = normalize_nonempty(fork_config.from_session_id)
            .ok_or_else(|| "Claude fork requires non-empty from_session_id".to_string())?;
        Self::spawn_with_mode(
            workspace_roots,
            ClaudeSpawnMode {
                no_session_persistence: false,
                fork_from_session_id: Some(from_session_id),
                startup_mcp_servers: fork_config.startup_mcp_servers,
                steering_content: fork_config.steering_content,
                agent_identity: fork_config.agent_identity,
                tools_disabled: fork_config.tools_disabled,
                skills: fork_config.skills,
            },
        )
        .await
    }

    async fn spawn_with_mode(
        workspace_roots: &[String],
        mode: ClaudeSpawnMode<'_>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Value>), String> {
        let workspace_root = pick_workspace_root(workspace_roots)?;
        let configured_workspace_roots =
            crate::backend::session_workspace_roots(workspace_roots, &workspace_root)?;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let ClaudeSkillExposure {
            plugin: skill_plugin,
            expected: expected_skills,
            degraded_notice,
        } = mode.skills;

        let inner = ClaudeInner::new(
            Arc::new(TurnEmitter::new_for_agent(
                event_tx,
                AgentName(CLAUDE_AGENT_NAME),
            )),
            ClaudeState {
                program: None,
                native_models: None,
                native_tool_catalog: None,
                workspace_root,
                workspace_roots: configured_workspace_roots,
                session_id: None,
                fork_from_session_id: mode.fork_from_session_id,
                resume_bootstrap_required: true,
                ephemeral: mode.no_session_persistence,
                model: None,
                effort: None,
                fast_mode: None,
                permission_mode: Some(CLAUDE_DEFAULT_PERMISSION_MODE.to_string()),
                startup_mcp_config_json: build_claude_mcp_config_json(mode.startup_mcp_servers),
                steering_content: mode.steering_content.map(|s| s.to_string()),
                agent_identity: mode.agent_identity.cloned(),
                tools_disabled: mode.tools_disabled,
                excluded_tool_categories: Vec::new(),
                skill_plugin,
                // Populated by `arm_skill_verification` below.
                expected_skills: Vec::new(),
                skill_verification_generation: 0,
                skill_watchdog: None,
                cumulative_usage: None,
                cumulative_usage_complete: true,
                message_generation_usage: None,
                active_turn: None,
                compaction_capability: watch::channel(BackendCompactionCapability::unknown(
                    BackendCompactionUnknownReason::ProcessNotInitialized,
                    None,
                    BackendCompactionCapabilityEvidence::None,
                ))
                .0,
                compact_command_advertised: None,
                initialize_slash_commands: None,
                init_slash_commands: None,
                slash_commands: None,
                installed_provider_version: None,
                provider_version: None,
                process_generation: 0,
                resume_bootstrap: None,
                pending_compaction: None,
                closing: false,
                stale_process_generation: None,
                subagent_emitter: None,
                capacity_access: ClaudeCapacityAccess::Unknown,
                capacity_refresh_in_flight: false,
                capacity_report_emitted: false,
                authoritative_capacity_emitted: false,
                runtime: None,
                control_waiters: HashMap::new(),
                workspace_relocation_in_flight: false,
                workspace_cwd_result: None,
                spawns_reserved: 0,
                caller_turn_jobs: 0,
            },
        );

        // Armed through the same call every other caller uses, immediately after
        // construction and long before any prompt can be written. Setting the
        // initial channel value here instead would have been a second arming
        // path that tests could not exercise.
        inner.arm_skill_verification(expected_skills).await;

        // A Default session that dropped a skill says so. The channel is
        // unbounded and the receiver is handed back below, so this arrives even
        // though nothing is listening yet.
        if let Some(notice) = degraded_notice.as_deref() {
            inner.emitter.subprocess_stderr(notice);
        }

        Ok((Self { inner }, event_rx))
    }

    pub(crate) async fn set_subagent_emitter(&self, emitter: Arc<dyn SubAgentEmitter>) {
        self.inner
            .state
            .with(move |state| state.subagent_emitter = Some(emitter))
            .await;
    }

    pub fn command_handle(&self) -> ClaudeCommandHandle {
        ClaudeCommandHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    async fn seed_installed_provider_version(&self, provider_version: Option<String>) {
        let provider_version = provider_version.and_then(|version| normalize_nonempty(&version));
        self.inner
            .state
            .with(move |state| {
                state.installed_provider_version = provider_version.clone();
                state.provider_version = provider_version;
                if state.compact_command_advertised.is_some() {
                    state
                        .compaction_capability
                        .send_replace(claude_compaction_capability(
                            state.compact_command_advertised,
                            state.provider_version.as_deref(),
                        ));
                }
            })
            .await;
    }

    pub async fn shutdown(self) {
        self.inner.shutdown().await;
    }
}

struct ActiveTurn {
    id: u64,
    owner: ClaudeTurnOwner,
    outcome_tx: Option<oneshot::Sender<TurnOutcome>>,
    /// No correction may be written ahead of its admitted foreground prompt.
    prompt_written: bool,
    /// The turn's prompt and steers. It stays open until the CLI has answered or
    /// dropped each of these.
    unread: Vec<ClaudeUnreadMessage>,
    /// Stopping the turn withdrew the last of `unread`.
    withdrawn: bool,
    interrupt_requested: bool,
    /// Already written behind this turn's interrupt; its turn opens as this
    /// one closes.
    replacement: Option<ClaudeReplacement>,
    pending_ask_user_question: Option<PendingAskUserQuestionControl>,
    pending_exit_plan_mode: Option<PendingExitPlanModeControl>,
    quiesced_waiters: Vec<oneshot::Sender<()>>,
}

/// A message of the running turn that no `result` has settled yet.
struct ClaudeUnreadMessage {
    uuid: String,
    /// The turn's own prompt, which any `result` but a notice's settles.
    prompt: bool,
    /// The frame, while the prompt it must follow is still unwritten.
    held: Option<Value>,
    /// The CLI declined to withdraw it, so it is read or will be.
    kept: bool,
}

impl ClaudeUnreadMessage {
    fn prompt(uuid: String) -> Self {
        Self {
            uuid,
            prompt: true,
            held: None,
            kept: false,
        }
    }
}

/// What a `result` means for the turn it arrived in.
enum ClaudeResultSettlement {
    Ended(Option<oneshot::Sender<TurnOutcome>>),
    /// The CLI finished a run before reading every message of the turn. It
    /// answers the rest in a run of its own, which it starts unprompted.
    MessagesUnread,
    /// The CLI did not say which messages it answered.
    Unaccounted(Option<oneshot::Sender<TurnOutcome>>),
}

struct ClaudeUserPrompt {
    message: String,
    images: Vec<ImageAttachment>,
    origin: Option<protocol::MessageOrigin>,
}

/// Where a prompt went when it was written ahead of its turn opening.
struct ClaudeWrittenPrompt {
    uuid: String,
    process_generation: u64,
}

struct ClaudeReplacement {
    prompt: ClaudeUserPrompt,
    written: ClaudeWrittenPrompt,
    started: oneshot::Sender<()>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClaudeTurnOwner {
    User,
    Compaction(protocol::CompactionOperationId),
}

struct PendingClaudeCompaction {
    request: BackendCompactionRequest,
    terminal_tx: Option<oneshot::Sender<BackendCompactionResult>>,
    timeout_cancel_tx: Option<oneshot::Sender<()>>,
    turn_id: u64,
    process_generation: u64,
    dispatched_at: std::time::Instant,
    write_submitted: bool,
    boundary: Option<ClaudeCompactionBoundary>,
    compact_result: Option<String>,
    compact_error: Option<String>,
    terminal_result_seen: bool,
    result_is_error: bool,
    diagnostic: Option<String>,
}

#[derive(Clone)]
struct ClaudeCompactionBoundary {
    uuid: String,
    metrics: CompactionMetrics,
}

/// How the Claude backend disposed of a send: either it fully handled the
/// input (turn started, tool response answered, or a visible error emitted),
/// or it was busy with an already-active turn and did not consume the
/// message — the caller must requeue it.
enum ClaudeSendAdmission {
    Handled,
    Busy,
}

/// How an answer to a pending user prompt ended. A failed write leaves the
/// process teardown to the caller, which also delivers any taken outcome.
enum ClaudeAnswered {
    Settled(Result<bool, String>),
    WriteFailed {
        error: String,
        outcome_tx: Option<oneshot::Sender<TurnOutcome>>,
    },
}

#[derive(Clone)]
struct PendingAskUserQuestionControl {
    request_id: String,
    tool_call_id: String,
    tool_name: String,
    input: Value,
}

#[derive(Clone)]
struct PendingExitPlanModeControl {
    request_id: String,
    tool_call_id: String,
    tool_name: String,
    input: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeEffort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ClaudeEffort {
    const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            value => Err(format!(
                "unsupported Claude effort '{value}'; expected one of: {}",
                Self::ALL
                    .iter()
                    .map(|effort| effort.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

struct ClaudeState {
    program: Option<String>,
    native_models: Option<Vec<ClaudeModelMetadata>>,
    native_tool_catalog: Option<NativeToolCatalog>,
    workspace_root: String,
    workspace_roots: Option<Vec<String>>,
    session_id: Option<String>,
    fork_from_session_id: Option<String>,
    resume_bootstrap_required: bool,
    ephemeral: bool,
    model: Option<String>,
    effort: Option<ClaudeEffort>,
    fast_mode: Option<bool>,
    permission_mode: Option<String>,
    startup_mcp_config_json: Option<String>,
    steering_content: Option<String>,
    agent_identity: Option<AgentIdentity>,
    tools_disabled: bool,
    excluded_tool_categories: Vec<protocol::ToolCategory>,
    /// This session's inline skill plugin, owned for the whole session so a
    /// respawn or a post-turn restart reuses the same root. Dropping the state
    /// unlinks it.
    skill_plugin: Option<Arc<ClaudeSkillPlugin>>,
    /// `tyde-skills:<name>` for every skill Tyde materialized, checked against
    /// the CLI's `init` frame.
    expected_skills: Vec<String>,
    /// Bumped every time a process is about to start. A verification watchdog
    /// captures this at arm time and refuses to act if it no longer matches, so
    /// a timer left over from a killed process cannot kill its replacement.
    skill_verification_generation: u64,
    /// The live watchdog, cancelled the moment verification settles or the
    /// session shuts down.
    skill_watchdog: Option<JoinHandle<()>>,
    cumulative_usage: Option<Value>,
    cumulative_usage_complete: bool,
    message_generation_usage: Option<(u64, TokenUsageScope)>,
    active_turn: Option<ActiveTurn>,
    compaction_capability: watch::Sender<BackendCompactionCapability>,
    compact_command_advertised: Option<bool>,
    /// Every command the `initialize` response described, with descriptions
    /// and argument hints. The `init` frame later says which are terminal-bound.
    initialize_slash_commands: Option<Vec<SlashCommand>>,
    init_slash_commands: Option<ClaudeInitSlashCommands>,
    /// The set last advertised on the stream. Consulted to deliver an invoking
    /// message verbatim, and so only a real change is published again.
    slash_commands: Option<SlashCommandCatalog>,
    installed_provider_version: Option<String>,
    provider_version: Option<String>,
    process_generation: u64,
    resume_bootstrap: Option<ClaudeResumeBootstrap>,
    pending_compaction: Option<PendingClaudeCompaction>,
    /// Set by `shutdown`. Blocks new turns (including CLI-initiated ones) and
    /// process respawn after the backend has been told to close.
    closing: bool,
    /// The newest process generation started before the last change to a
    /// setting fixed at CLI launch. A process at or below it must not take a
    /// new turn; whichever path first finds it idle retires it.
    stale_process_generation: Option<u64>,
    subagent_emitter: Option<Arc<dyn SubAgentEmitter>>,
    capacity_access: ClaudeCapacityAccess,
    capacity_refresh_in_flight: bool,
    capacity_report_emitted: bool,
    authoritative_capacity_emitted: bool,
    runtime: Option<ClaudeProcessRuntime>,
    control_waiters: HashMap<String, ClaudeControlWaiter>,
    /// True from a workspace relocation's admission until its owner task has
    /// finished the CLI exchange. `set_cwd` ends with an empty `result` frame,
    /// so a user or compaction turn admitted meanwhile would be closed by it.
    workspace_relocation_in_flight: bool,
    workspace_cwd_result: Option<oneshot::Sender<Result<(), String>>>,
    /// Process starts admitted but not yet installed or abandoned. Turn jobs
    /// are not admitted meanwhile, because the reader that must order them
    /// exists before its runtime is reachable.
    spawns_reserved: usize,
    /// Turn jobs running on their callers because no reader was live. A
    /// process start is not admitted meanwhile, so its reader cannot handle
    /// frames concurrently with them.
    caller_turn_jobs: usize,
}

impl ClaudeState {
    fn foreground_prompt(&self, message: &str) -> Result<String, String> {
        if super::invokes_slash_command(self.slash_commands.as_ref(), message) {
            Ok(message.to_owned())
        } else {
            super::workspace_prompt(message, self.workspace_roots.as_deref())
        }
    }

    /// The frame that replaces the running turn, when this process can take it.
    /// Every other case sends the message once the turn is idle.
    fn replacement_frame(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> Option<(Value, ClaudeUserPrompt, ClaudeWrittenPrompt)> {
        let active = self.active_turn.as_ref()?;
        let runtime = self.runtime.as_ref()?;
        let stale = self
            .stale_process_generation
            .is_some_and(|stale| runtime.generation <= stale);
        if self.closing
            || stale
            || payload.tool_response.is_some()
            || !matches!(active.owner, ClaudeTurnOwner::User)
            || active.outcome_tx.is_none()
            || active.interrupt_requested
            || !active.prompt_written
        {
            return None;
        }
        let text = self.foreground_prompt(&payload.message).ok()?;
        let images = protocol_images_to_attachments(payload.images).unwrap_or_default();
        let uuid = uuid::Uuid::new_v4().to_string();
        let mut frame = build_stream_json_user_message(&text, &images);
        frame["uuid"] = json!(uuid);
        // Without this the CLI runs any background-task notice it queued during
        // the interrupted turn first, and answers that instead.
        frame["priority"] = json!("now");
        Some((
            frame,
            ClaudeUserPrompt {
                message: payload.message,
                images,
                origin: payload.origin,
            },
            ClaudeWrittenPrompt {
                uuid,
                process_generation: runtime.generation,
            },
        ))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ClaudeCapacityAccess {
    #[default]
    Unknown,
    Subscription,
    SetupToken,
    ApiKey,
    ExternalProvider,
}

impl Default for ClaudeState {
    fn default() -> Self {
        Self {
            program: None,
            native_models: None,
            native_tool_catalog: None,
            workspace_root: String::new(),
            workspace_roots: None,
            session_id: None,
            fork_from_session_id: None,
            resume_bootstrap_required: true,
            ephemeral: false,
            model: None,
            effort: None,
            fast_mode: None,
            permission_mode: None,
            startup_mcp_config_json: None,
            steering_content: None,
            agent_identity: None,
            tools_disabled: false,
            excluded_tool_categories: Vec::new(),
            skill_plugin: None,
            expected_skills: Vec::new(),
            skill_verification_generation: 0,
            skill_watchdog: None,
            cumulative_usage: None,
            cumulative_usage_complete: true,
            message_generation_usage: None,
            active_turn: None,
            compaction_capability: watch::channel(BackendCompactionCapability::unknown(
                BackendCompactionUnknownReason::ProcessNotInitialized,
                None,
                BackendCompactionCapabilityEvidence::None,
            ))
            .0,
            compact_command_advertised: None,
            initialize_slash_commands: None,
            init_slash_commands: None,
            slash_commands: None,
            installed_provider_version: None,
            provider_version: None,
            process_generation: 0,
            resume_bootstrap: None,
            pending_compaction: None,
            closing: false,
            stale_process_generation: None,
            subagent_emitter: None,
            capacity_access: ClaudeCapacityAccess::Unknown,
            capacity_refresh_in_flight: false,
            capacity_report_emitted: false,
            authoritative_capacity_emitted: false,
            runtime: None,
            control_waiters: HashMap::new(),
            workspace_relocation_in_flight: false,
            workspace_cwd_result: None,
            spawns_reserved: 0,
            caller_turn_jobs: 0,
        }
    }
}

struct ClaudeResumeBootstrap {
    generation: u64,
    completions: Vec<oneshot::Sender<Result<(), String>>>,
    quarantined_frames: usize,
}

struct ClaudeInner {
    /// Typed emitter enforcing protocol ordering (stream pairing, tool
    /// pairing, cancellation sequence). Every wire event — including
    /// session-control ones like `SessionStarted` / `Error` — goes
    /// through here; there is no raw `event_tx` fallback.
    emitter: Arc<TurnEmitter>,
    active_response: StdMutex<Option<(String, ResponseHandle)>>,
    state: ClaudeStateActor,
    process_start_cancellation: tokio_util::sync::CancellationToken,
    /// Published by the state owner; read by the synchronous capability probe.
    compaction_capability: watch::Receiver<BackendCompactionCapability>,
    task_tracker: StdMutex<ClaudeTaskTracker>,
    background_tasks: StdMutex<BackgroundTaskRegistry>,
    /// Running `local_agent` tasks by native task id.
    native_subagent_tasks: StdMutex<HashMap<String, NativeSubagentTask>>,
    /// Running workflows, by the call that launched them.
    workflow_tasks: StdMutex<HashMap<String, WorkflowTask>>,
    /// Gates the first prompt on the CLI confirming this session's skills.
    /// A `watch` rather than a one-shot because a respawn re-arms it.
    skill_readiness: watch::Sender<ClaudeSkillReadiness>,
    /// Set when a turn was cancelled before its `init` frame arrived.
    ///
    /// Readiness deliberately stays `Pending` — the session did not fail, it
    /// simply never learned — but nothing may act on that pending state
    /// afterwards. The frame only ever arrives in response to the first user
    /// message, so once that turn is cancelled this process will never report
    /// one; the flag clears when the next process arms. Atomic because the
    /// hot-path predicate that reads it is synchronous.
    skill_verification_abandoned: std::sync::atomic::AtomicBool,
    /// Armed when a background task reports a terminal status on the root
    /// stream, because that is what makes the CLI wake the model and run a
    /// turn no user message initiated. Adoption of such a turn requires this
    /// token, so a stray frame arriving after a `result` can never open one.
    /// Atomic because the reader consults it synchronously per frame.
    pending_cli_wake: std::sync::atomic::AtomicBool,
    /// True while provider-owned work can continue after the foreground turn
    /// that launched it has ended. Typing is the public activity contract, so
    /// a foreground `result` must not make the agent appear idle while this is
    /// set.
    background_work_active: std::sync::atomic::AtomicBool,
    typing_active: std::sync::atomic::AtomicBool,
    message_usage_generation: std::sync::atomic::AtomicU64,
    usage_diagnostic_sequence: std::sync::atomic::AtomicU64,
    usage_diagnostic_reader_step: std::sync::atomic::AtomicU64,
}

impl ClaudeInner {
    fn new(emitter: Arc<TurnEmitter>, state: ClaudeState) -> Arc<Self> {
        let compaction_capability = state.compaction_capability.subscribe();
        Arc::new_cyclic(|inner| Self {
            emitter,
            active_response: StdMutex::new(None),
            state: ClaudeStateActor::spawn(state, inner.clone()),
            process_start_cancellation: tokio_util::sync::CancellationToken::new(),
            compaction_capability,
            task_tracker: StdMutex::new(ClaudeTaskTracker::default()),
            background_tasks: StdMutex::new(BackgroundTaskRegistry::active()),
            native_subagent_tasks: StdMutex::new(HashMap::new()),
            workflow_tasks: StdMutex::new(HashMap::new()),
            skill_readiness: watch::channel(ClaudeSkillReadiness::NotRequired).0,
            skill_verification_abandoned: std::sync::atomic::AtomicBool::new(false),
            pending_cli_wake: std::sync::atomic::AtomicBool::new(false),
            background_work_active: std::sync::atomic::AtomicBool::new(false),
            typing_active: std::sync::atomic::AtomicBool::new(false),
            message_usage_generation: std::sync::atomic::AtomicU64::new(0),
            usage_diagnostic_sequence: std::sync::atomic::AtomicU64::new(0),
            usage_diagnostic_reader_step: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

type ClaudeStateChange = Box<dyn FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) + Send>;

enum ClaudeStateTransition {
    Now(ClaudeStateChange),
    Held(ClaudeHold, ClaudeStateChange),
}

/// What a held transition waits out before it runs.
#[derive(Clone, Copy)]
enum ClaudeHold {
    /// Starts provider work, so it must not interleave with a workspace
    /// relocation whose `set_cwd` exchange is still unresolved: that exchange
    /// ends with an empty `result` frame that would close the new turn.
    Relocation,
    /// Admits a process start, whose reader must not overlap a turn job
    /// running on its caller.
    CallerTurnJobs,
    /// Admits a turn job, which must wait for a reserved process start to
    /// install the reader that will run it.
    SpawnsReserved,
}

impl ClaudeHold {
    fn holds(self, state: &ClaudeState) -> bool {
        match self {
            Self::Relocation => state.workspace_relocation_in_flight,
            Self::CallerTurnJobs => state.caller_turn_jobs > 0,
            Self::SpawnsReserved => state.spawns_reserved > 0,
        }
    }
}

/// Sole owner of the adapter state, including the live process runtime and
/// its control waiters. Every read or change is one synchronous transition
/// run on the owner task, so no caller can keep the state across an await and
/// combined checks stay atomic. Transitions see the adapter they belong to so
/// emissions that must stay ordered with a state change happen inside it.
#[derive(Clone)]
struct ClaudeStateActor {
    transitions: mpsc::UnboundedSender<ClaudeStateTransition>,
}

impl ClaudeStateActor {
    fn spawn(mut state: ClaudeState, inner: std::sync::Weak<ClaudeInner>) -> Self {
        let (transitions, mut inbox) = mpsc::unbounded_channel::<ClaudeStateTransition>();
        crate::backend::subprocess::spawn(async move {
            let mut held = VecDeque::new();
            while let Some(transition) = inbox.recv().await {
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                match transition {
                    ClaudeStateTransition::Now(change) => change(&mut state, &inner),
                    ClaudeStateTransition::Held(hold, change) => held.push_back((hold, change)),
                }
                while let Some(index) = held.iter().position(|(hold, _)| !hold.holds(&state)) {
                    let (_, change) = held
                        .remove(index)
                        .expect("released Claude transition is held");
                    change(&mut state, &inner);
                }
            }
        });
        Self { transitions }
    }

    async fn with<R: Send + 'static>(
        &self,
        transition: impl FnOnce(&mut ClaudeState) -> R + Send + 'static,
    ) -> R {
        self.run(None, move |state, _| transition(state)).await
    }

    async fn with_inner<R: Send + 'static>(
        &self,
        transition: impl FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) -> R + Send + 'static,
    ) -> R {
        self.run(None, transition).await
    }

    async fn with_after_relocation<R: Send + 'static>(
        &self,
        transition: impl FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) -> R + Send + 'static,
    ) -> R {
        self.run(Some(ClaudeHold::Relocation), transition).await
    }

    async fn with_after<R: Send + 'static>(
        &self,
        hold: ClaudeHold,
        transition: impl FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) -> R + Send + 'static,
    ) -> R {
        self.run(Some(hold), transition).await
    }

    fn apply(&self, change: impl FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) + Send + 'static) {
        let _ = self
            .transitions
            .send(ClaudeStateTransition::Now(Box::new(change)));
    }

    async fn run<R: Send + 'static>(
        &self,
        hold: Option<ClaudeHold>,
        transition: impl FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) -> R + Send + 'static,
    ) -> R {
        let (reply, result) = oneshot::channel();
        let change: ClaudeStateChange = Box::new(move |state, inner| {
            if reply.is_closed() {
                return;
            }
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| transition(state, inner)));
            let _ = reply.send(outcome);
        });
        let transition = match hold {
            Some(hold) => ClaudeStateTransition::Held(hold, change),
            None => ClaudeStateTransition::Now(change),
        };
        self.transitions
            .send(transition)
            .unwrap_or_else(|_| panic!("Claude state owner stopped while its adapter is live"));
        match result.await {
            Ok(Ok(value)) => value,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => panic!("Claude state owner dropped a transition"),
        }
    }
}

/// Ends a relocation phase however its owner task ends. Created only by the
/// admitting transition and handed out through its reply, so a caller
/// cancelled before receiving it still drops it.
struct ClaudeWorkspaceRelocation {
    state: ClaudeStateActor,
}

impl Drop for ClaudeWorkspaceRelocation {
    fn drop(&mut self) {
        self.state.apply(|state, _| {
            state.workspace_relocation_in_flight = false;
            state.workspace_cwd_result = None;
        });
    }
}

/// A process start admitted but not yet installed. Created by the admitting
/// transition and returned through its reply, so a start abandoned at any
/// point stops holding back turn jobs.
struct ClaudeSpawnReservation {
    state: Option<ClaudeStateActor>,
}

impl ClaudeSpawnReservation {
    /// Ends the reservation inside the transition that installs or discards
    /// its runtime, so no turn job is admitted between the two.
    fn release(mut self, state: &mut ClaudeState) {
        self.state = None;
        state.spawns_reserved -= 1;
    }
}

impl Drop for ClaudeSpawnReservation {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            state.apply(|state, _| state.spawns_reserved -= 1);
        }
    }
}

/// A turn job admitted to run on its caller. Created by the admitting
/// transition and returned through its reply, so a caller dropped at any
/// point stops holding back process starts.
struct ClaudeCallerTurnJob {
    state: ClaudeStateActor,
}

impl Drop for ClaudeCallerTurnJob {
    fn drop(&mut self) {
        self.state.apply(|state, _| state.caller_turn_jobs -= 1);
    }
}

/// A turn job that started on a reader torn down before it finished. Its
/// effects may be partly applied, so it is never offered again.
struct ClaudeTurnJobAbandoned;

/// A compaction turn reserved but not yet written. Created by the admitting
/// transition and returned through its reply, so a reservation that never
/// reaches its dispatcher is released rather than left blocking every turn.
struct ClaudeCompactionReservation {
    state: Option<ClaudeStateActor>,
    turn_id: u64,
}

impl ClaudeCompactionReservation {
    async fn abandon(mut self) {
        let turn_id = self.turn_id;
        if let Some(state) = self.state.take() {
            let waiters = state
                .with(move |state| take_undispatched_compaction(state, turn_id))
                .await;
            notify_turn_quiesced(waiters);
        }
    }

    fn disarm(mut self) {
        self.state = None;
    }
}

impl Drop for ClaudeCompactionReservation {
    fn drop(&mut self) {
        let turn_id = self.turn_id;
        if let Some(state) = self.state.take() {
            state.apply(move |state, _| {
                notify_turn_quiesced(take_undispatched_compaction(state, turn_id));
            });
        }
    }
}

fn take_undispatched_compaction(state: &mut ClaudeState, turn_id: u64) -> Vec<oneshot::Sender<()>> {
    if state
        .pending_compaction
        .as_ref()
        .is_some_and(|pending| pending.turn_id == turn_id)
    {
        state.pending_compaction.take();
    }
    match state.active_turn.as_ref() {
        Some(active)
            if active.id == turn_id && matches!(active.owner, ClaudeTurnOwner::Compaction(_)) =>
        {
            state
                .active_turn
                .take()
                .map(|active| active.quiesced_waiters)
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// Work that must not interleave with the stdout reader's handling of a
/// frame. The reader runs these between frames, so it is the sole owner of
/// turn-event ordering for its process.
type ClaudeTurnJob = Box<
    dyn FnOnce(Arc<ClaudeInner>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send,
>;

struct BackgroundTaskRegistry {
    owner_active: bool,
    entries: HashMap<String, BackgroundTaskEntry>,
    command_modes: HashMap<String, ToolExecutionMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Stopped,
    Unknown,
}

#[derive(Clone, Debug)]
struct BackgroundTaskState {
    task_id: String,
    description: Option<String>,
    status: BackgroundTaskStatus,
    summary: Option<String>,
    output_unavailable: Option<String>,
}

impl BackgroundTaskRegistry {
    fn active() -> Self {
        Self {
            owner_active: true,
            entries: HashMap::new(),
            command_modes: HashMap::new(),
        }
    }
}

/// Whether the CLI has confirmed the skills Tyde materialized for this session.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ClaudeSkillReadiness {
    /// The session materialized no skills; nothing to confirm.
    NotRequired,
    /// A process is starting and its `init` frame has not been seen yet.
    Pending,
    /// Every materialized skill was reported loaded.
    Ready,
    /// The session is short at least one skill, or could not be confirmed to
    /// have them. It keeps running — this message is the notice the user gets,
    /// not a startup error.
    Degraded(String),
}

enum ClaudeProcessAdmission {
    Installed,
    Displaced(ClaudeProcessRuntime),
    Closed(ClaudeProcessRuntime),
}

struct ClaudeProcessRuntime {
    generation: u64,
    stdin: ClaudeStdinWriter,
    child: Option<AsyncGroupChild>,
    turn_jobs: mpsc::UnboundedSender<ClaudeTurnJob>,
    stdout_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
}

struct WorkflowTask {
    task_id: String,
    state: WorkflowRunState,
}

enum ClaudeControlReply {
    Caller(oneshot::Sender<Result<Value, String>>),
    /// Asked the CLI to keep this child running past an interrupt.
    Detach {
        tool_use_id: String,
    },
    /// Asked the CLI to drop a message it may not have read yet.
    Withdraw {
        message_uuid: String,
    },
}

struct NativeSubagentTask {
    tool_use_id: String,
    /// The CLI runs it detached, so only its `task_notification` ends it: the
    /// launching call's result, even an errored one, does not.
    background: bool,
}

/// A caller waiting on the CLI's answer to a control request it wrote to the
/// process of `generation`; only that process's reader may resolve it.
struct ClaudeControlWaiter {
    generation: u64,
    reply: ClaudeControlReply,
}

impl ClaudeProcessRuntime {
    /// Tear the process down.
    ///
    /// Every step is local and cannot fail: signalling the group is unblockable,
    /// and aborting a reader task is immediate. Nothing here waits for the CLI to
    /// agree to anything. A CLI that has already exited and one that is wedged are
    /// indistinguishable from this side — both are silent — so waiting to tell
    /// them apart can only ever cost time, and the response to either is this
    /// same kill.
    ///
    /// The group, not just the child: `claude` can exit while a provider-owned
    /// background command it spawned is still in its process group, so signalling
    /// the group is what actually guarantees no descendant survives the session.
    async fn kill(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
        self.stdin.close().await;
        self.abort_readers();
    }

    fn abort_readers(&self) {
        self.stdout_task.abort();
        self.stderr_task.abort();
    }
}

impl Drop for ClaudeProcessRuntime {
    /// Reaps the child and aborts the reader tasks. This Drop genuinely fires
    /// on both real leak paths:
    ///
    /// - Process self-exit (the dominant leak): the stdout reader hits EOF and
    ///   calls `release_exited_process`, which `take()`s the runtime out of the
    ///   state owner; the taken runtime then drops here. (It does NOT wait for
    ///   the `Arc<ClaudeInner>` cycle to resolve, so it fires promptly even
    ///   while other tasks still hold `ClaudeInner`.) The detached reaper
    ///   `wait()`s the child, fixing the case where the old bare `try_wait`
    ///   raced the not-yet-reaped child and left a zombie.
    /// - Client disconnect / teardown: `shutdown()` → `shutdown_process()` →
    ///   `kill()` reaps the still-running child first; Drop is then a no-op
    ///   (child already `None`).
    ///
    /// So Drop is a real reaper on exit and a last-ditch net otherwise.
    fn drop(&mut self) {
        self.stdout_task.abort();
        self.stderr_task.abort();
        if let Some(child) = self.child.take() {
            crate::backend::subprocess::reap_group_child(child);
        }
    }
}

const CLAUDE_STDIN_CLOSED: &str = "Claude CLI stdin is closed";

struct ClaudeStdinWrite {
    line: String,
    written: oneshot::Sender<Result<(), String>>,
}

/// Sole owner of the CLI's stdin. Frames are written whole, in the order they
/// were submitted; a close drops stdin even while a write is blocked on a full
/// pipe, so teardown never waits behind the child.
#[derive(Clone)]
struct ClaudeStdinWriter {
    writes: mpsc::UnboundedSender<ClaudeStdinWrite>,
    closes: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

/// The pending result of one submitted frame.
struct ClaudeStdinWritten(oneshot::Receiver<Result<(), String>>);

impl ClaudeStdinWritten {
    async fn result(self) -> Result<(), String> {
        self.0
            .await
            .unwrap_or_else(|_| Err(CLAUDE_STDIN_CLOSED.to_owned()))
    }
}

impl ClaudeStdinWriter {
    fn spawn(stdin: ChildStdin) -> Self {
        let (writes, write_rx) = mpsc::unbounded_channel();
        let (closes, close_rx) = mpsc::unbounded_channel();
        crate::backend::subprocess::spawn(run_claude_stdin_writer(stdin, write_rx, close_rx));
        Self { writes, closes }
    }

    /// Queues one frame without waiting for it, so a state transition can fix
    /// the frame's order against every other write.
    fn submit(&self, value: &Value) -> ClaudeStdinWritten {
        let (written, result) = oneshot::channel();
        match serde_json::to_string(value) {
            Ok(line) => {
                let _ = self.writes.send(ClaudeStdinWrite { line, written });
            }
            Err(err) => {
                let _ = written.send(Err(format!("Failed to encode Claude input payload: {err}")));
            }
        }
        ClaudeStdinWritten(result)
    }

    async fn write_json_line(&self, value: &Value) -> Result<(), String> {
        self.submit(value).result().await
    }

    async fn close(&self) {
        let (closed, done) = oneshot::channel();
        if self.closes.send(closed).is_ok() {
            let _ = done.await;
        }
    }
}

async fn run_claude_stdin_writer(
    mut stdin: ChildStdin,
    mut writes: mpsc::UnboundedReceiver<ClaudeStdinWrite>,
    mut closes: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
) {
    let closed = loop {
        let write = tokio::select! {
            biased;
            closed = closes.recv() => break closed,
            write = writes.recv() => match write {
                Some(write) => write,
                None => break None,
            },
        };
        tokio::select! {
            biased;
            closed = closes.recv() => {
                let _ = write.written.send(Err(CLAUDE_STDIN_CLOSED.to_owned()));
                break closed;
            }
            result = write_claude_stdin_line(&mut stdin, &write.line) => {
                let _ = write.written.send(result);
            }
        }
    };
    drop(stdin);
    writes.close();
    if let Some(closed) = closed {
        let _ = closed.send(());
    }
    while let Ok(closed) = closes.try_recv() {
        let _ = closed.send(());
    }
}

async fn write_claude_stdin_line(stdin: &mut ChildStdin, line: &str) -> Result<(), String> {
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| format!("Failed to write Claude input: {err}"))?;
    stdin
        .write_all(b"\n")
        .await
        .map_err(|err| format!("Failed to finalize Claude input: {err}"))?;
    stdin
        .flush()
        .await
        .map_err(|err| format!("Failed to flush Claude input: {err}"))
}

struct ClaudeResumeStartupGuard {
    session: Option<ClaudeSession>,
}

struct ClaudeDetachedStartupCancelGuard(Option<oneshot::Sender<()>>);

impl ClaudeDetachedStartupCancelGuard {
    fn disarm(&mut self) -> oneshot::Sender<()> {
        self.0
            .take()
            .expect("Claude startup cancellation guard already disarmed")
    }
}

impl Drop for ClaudeDetachedStartupCancelGuard {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            let _ = cancel.send(());
        }
    }
}

impl ClaudeResumeStartupGuard {
    fn new(session: ClaudeSession) -> Self {
        Self {
            session: Some(session),
        }
    }

    fn disarm(&mut self) {
        self.session = None;
    }
}

impl Drop for ClaudeResumeStartupGuard {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        crate::backend::subprocess::spawn(async move {
            session.shutdown().await;
        });
    }
}

#[derive(Default)]
struct SegmentState {
    has_content: bool,
    segment_index: u64,
    awaiting_stream_start: bool,
    current_claude_message_id: Option<String>,
    pending_tool_uses: HashMap<u64, PendingClaudeToolUse>,
}

struct PendingClaudeToolUse {
    id: String,
    name: String,
    arguments: Value,
    partial_json: String,
    request_emitted: bool,
}

#[derive(Default)]
struct ClaudeStdoutSummary {
    turn_id: Option<u64>,
    streamed_text: String,
    /// The next streamed text starts a new paragraph after a status update.
    text_break_due: bool,
    /// Text of the thinking block still streaming. Only the block's assistant
    /// frame says whether it is reasoning or a status update for the user.
    held_thinking: String,
    streamed_reasoning: String,
    assistant_text: Option<String>,
    result_text: Option<String>,
    result_reasoning: Option<String>,
    model: Option<String>,
    session_id: Option<String>,
    /// Per-API-call usage from the most recent stream event or assistant message.
    usage: Option<Value>,
    /// Aggregate usage for this CLI invocation from the `result` event.
    /// Kept separate from `usage` so we don't confuse a turn with one API call.
    result_turn_usage: Option<Value>,
    /// Distinct closed requests in this invocation, independent of the public
    /// working generations that blocking native controls can split it into.
    accumulated_request_usage: Option<Value>,
    unmeasured_request_count: usize,
    closed_request_usage: Vec<ClaudeClosedRequestUsage>,
    message_usage_generation: Option<u64>,
    message_usage_prefix: Option<Value>,
    message_usage_prefix_unmeasured_request_count: usize,
    message_usage_carry: Option<TokenUsageScope>,
    usage_diagnostic_requests: HashMap<String, usize>,
    usage_diagnostic_current_request: Option<usize>,
    usage_diagnostic_closed_requests: HashSet<usize>,
    /// The most recent per-request usage seen this invocation. Distinct from
    /// `usage`, which a closing phase clears: the context window only arrives
    /// with the `result` frame, by which point `usage` is already gone, so
    /// occupancy could never be computed from the two together.
    last_request_usage: Option<Value>,
    /// Context window extracted from `result.modelUsage[model].contextWindow`.
    /// The only place Claude Code reports the real window; without it there is
    /// no denominator and no occupancy may be published.
    result_context_window: Option<u64>,
    context_window_model: Option<String>,
    emitted_context_usage: Option<CurrentContextUsage>,
    context_usage_sequence: u32,
    errors: Vec<String>,
    tool_calls: Vec<ClaudeToolCall>,
    seen_tool_ids: HashSet<String>,
    tool_name_by_id: HashMap<String, String>,
    tool_call_by_id: HashMap<String, ClaudeToolCall>,
    tool_modify_preview_by_id: HashMap<String, ClaudeModifyPreview>,
    unresolved_tool_requests: HashMap<String, String>,
    auto_closed_tool_requests: HashSet<String>,
    /// Offset each tool call was declared at while its response was still open.
    /// The closing `StreamEnd` re-declares the same calls and has to repeat the
    /// identical offset, or the emitter reads the repeat as a conflicting
    /// declaration and drops the call from the persisted message.
    streaming_tool_content_offsets: HashMap<String, u32>,
    emitted_phase_count: u64,
    control_event: Option<ClaudeControlEvent>,
}

#[derive(Clone, Copy)]
enum ClaudeControlEvent {
    ConversationCompacted,
}

#[derive(Debug, Deserialize)]
struct ClaudeSystemFrame {
    #[serde(default)]
    model: Option<String>,
    subtype: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    compact_result: Option<String>,
    #[serde(default)]
    compact_error: Option<String>,
    #[serde(default)]
    compact_metadata: Option<Value>,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    task_type: Option<String>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    output_file: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    workflow_name: Option<String>,
    /// On `task_started`: whether the task was registered in the background
    /// or with its tool call blocking on it.
    #[serde(default)]
    is_backgrounded: Option<bool>,
    /// Partial-update object on `task_updated` frames. The CLI also sends
    /// fields like `end_time`.
    #[serde(default)]
    patch: Option<ClaudeTaskPatch>,
    /// Aggregate usage on `task_progress` frames.
    #[serde(default)]
    usage: Option<ClaudeTaskUsage>,
    /// Per-workflow-agent delta events on `task_progress` frames. Each
    /// entry is parsed individually into `ClaudeWorkflowAgentDelta` so
    /// one malformed delta is surfaced and skipped without losing the
    /// rest of the frame.
    #[serde(default)]
    workflow_progress: Option<Vec<Value>>,
    #[serde(default)]
    attempt: Option<u64>,
    #[serde(default)]
    max_retries: Option<u64>,
    #[serde(default)]
    retry_delay_ms: Option<u64>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_status: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct ClaudeTaskPatch {
    #[serde(default)]
    status: Option<String>,
    /// The CLI moved a running foreground task to the background: its
    /// timeout expired, or a queued message needed the model's attention.
    #[serde(default)]
    is_backgrounded: Option<bool>,
    #[serde(default)]
    output_file: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ClaudeTaskUsage {
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    tool_uses: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

/// One entry of a `task_progress` frame's `workflow_progress` array.
/// `kind` stays a string at this boundary: the array carries entry
/// types beyond `workflow_agent` (e.g. workflow-level records) that
/// this reducer intentionally ignores, and the set is owned by the CLI,
/// not by Tyde. Everything consumed from it maps into typed protocol
/// state.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeWorkflowAgentDelta {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    index: Option<u64>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    phase_title: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    attempt: Option<u64>,
    #[serde(default)]
    tokens: Option<u64>,
    #[serde(default)]
    tool_calls: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    prompt_preview: Option<String>,
    #[serde(default)]
    result_preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaudeSystemEvent {
    Init,
    Status,
    CompactBoundary,
    TaskStarted,
    TaskProgress,
    TaskNotification,
    BackgroundTasksChanged,
    TaskUpdated,
    ThinkingTokens,
    ApiRetry,
    Unknown(String),
}

impl ClaudeSystemFrame {
    fn event(&self) -> ClaudeSystemEvent {
        match self.subtype.as_str() {
            "init" => ClaudeSystemEvent::Init,
            "status" => ClaudeSystemEvent::Status,
            "compact_boundary" => ClaudeSystemEvent::CompactBoundary,
            "task_started" => ClaudeSystemEvent::TaskStarted,
            "task_progress" => ClaudeSystemEvent::TaskProgress,
            "task_notification" => ClaudeSystemEvent::TaskNotification,
            "background_tasks_changed" => ClaudeSystemEvent::BackgroundTasksChanged,
            "task_updated" => ClaudeSystemEvent::TaskUpdated,
            "thinking_tokens" => ClaudeSystemEvent::ThinkingTokens,
            "api_retry" => ClaudeSystemEvent::ApiRetry,
            other => ClaudeSystemEvent::Unknown(other.to_string()),
        }
    }
}

/// Does this frame end the CLI's turn?
///
/// Used only while skill verification is still pending: a turn that reaches its
/// `result` without ever emitting an `init` frame is never going to emit one, so
/// the reader stops holding its output and says the skills were unconfirmed.
fn claude_frame_is_turn_terminal(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("result")
}

/// Put held-back frames back at the front of the queue, in arrival order.
///
/// `after` is the frame that ended the hold; it is requeued *behind* the frames
/// it followed so the replay preserves true arrival order. Every exit from the
/// hold goes through here — held frames are model output, and there is no
/// outcome, skill gap included, that makes discarding them right.
fn release_held_frames(
    held_back: &mut Vec<Value>,
    held_back_bytes: &mut usize,
    queue: &mut std::collections::VecDeque<Value>,
    after: Option<Value>,
) {
    if let Some(value) = after {
        queue.push_front(value);
    }
    for held in held_back.drain(..).rev() {
        queue.push_front(held);
    }
    *held_back_bytes = 0;
}

/// Skills reported by a `system`/`init` frame.
///
/// `None` means this is not an `init` frame. `Some(Ok(None))` means the frame
/// carried no `skills` field at all, and `Some(Err(_))` means it carried one
/// Tyde cannot read — both mean the session's skills are unconfirmed, which is
/// reported rather than assumed either way. Parsed straight from the JSON rather
/// than through `ClaudeSystemFrame` so a malformed `skills` field cannot make
/// the whole frame unparseable and thus invisible to the check.
fn claude_init_frame_skills(value: &Value) -> Option<Result<Option<Vec<String>>, String>> {
    if value.get("type").and_then(Value::as_str) != Some("system")
        || value.get("subtype").and_then(Value::as_str) != Some("init")
    {
        return None;
    }
    let Some(raw) = value.get("skills") else {
        return Some(Ok(None));
    };
    let Some(items) = raw.as_array() else {
        return Some(Err(
            "Claude's init frame reported a 'skills' field that is not an array, so Tyde \
             cannot confirm the session's skills were loaded"
                .to_string(),
        ));
    };
    let mut names = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Some(Err(
                "Claude's init frame reported a 'skills' entry that is not a string, so Tyde \
                 cannot confirm the session's skills were loaded"
                    .to_string(),
            ));
        };
        names.push(name.to_string());
    }
    Some(Ok(Some(names)))
}

const REVIEW_FEEDBACK_TOOLS: [&str; 4] = [
    "mcp__tyde-review-feedback__propose_review_comment",
    "mcp__tyde-review-feedback__read_review_finding",
    "mcp__tyde-review-feedback__read_review_history",
    "mcp__tyde-review-feedback__read_review_git",
];

fn claude_native_tool_kind(name: &str) -> NativeToolKind {
    if REVIEW_FEEDBACK_TOOLS.contains(&name) {
        return if name == REVIEW_FEEDBACK_TOOLS[0] {
            NativeToolKind::SessionControl
        } else {
            NativeToolKind::ReadOnly
        };
    }
    if claude_is_modify_tool_name(name) {
        return NativeToolKind::FileMutation;
    }
    if claude_is_run_command_tool_name(name) {
        return NativeToolKind::CommandExecution;
    }
    if DELEGATION_TOOL_NAMES.contains(&name) {
        return NativeToolKind::Controlled {
            category: protocol::ToolCategory::AgentDelegation,
        };
    }
    if claude_is_ask_user_question_tool_name(name) {
        return NativeToolKind::Controlled {
            category: protocol::ToolCategory::AskUser,
        };
    }
    match name {
        "Read"
        | "NotebookRead"
        | "Glob"
        | "Grep"
        | "WebFetch"
        | "WebSearch"
        | "ListMcpResourcesTool"
        | "ReadMcpResourceTool" => NativeToolKind::ReadOnly,
        "EnterWorktree" | "ExitWorktree" => NativeToolKind::FileMutation,
        "ExitPlanMode"
        | "EnterPlanMode"
        | "TodoWrite"
        | "TaskCreate"
        | "TaskGet"
        | "TaskUpdate"
        | "TaskList"
        | "TaskStop"
        | "Skill"
        | "ToolSearch"
        | "mcp__tyde-agent-control__tyde_swarm_describe"
        | "mcp__tyde-agent-control__tyde_swarm_list_threads"
        | "mcp__tyde-agent-control__tyde_swarm_read_summary"
        | "mcp__tyde-agent-control__tyde_swarm_read_deltas"
        | "mcp__tyde-agent-control__tyde_swarm_create_thread"
        | "mcp__tyde-agent-control__tyde_swarm_update_thread"
        | "mcp__tyde-agent-control__tyde_swarm_read_board"
        | "mcp__tyde-agent-control__tyde_swarm_read_thread"
        | "mcp__tyde-agent-control__tyde_swarm_read_image" => NativeToolKind::SessionControl,
        _ => NativeToolKind::Unknown,
    }
}

fn claude_init_frame_native_tool_catalog(
    value: &Value,
) -> Option<Result<NativeToolCatalog, String>> {
    if value.get("type").and_then(Value::as_str) != Some("system")
        || value.get("subtype").and_then(Value::as_str) != Some("init")
        || extract_parent_tool_use_id(value).is_some()
    {
        return None;
    }
    Some((|| {
        let session_id = value
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.trim() == *id)
            .ok_or("Claude native tool catalog omitted its provider session identity")?;
        let entries = value
            .get("tools")
            .and_then(Value::as_array)
            .ok_or("Claude init must report its native tools as an array")?;
        let mut names = HashSet::new();
        let mut tools = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry
                .as_str()
                .filter(|name| !name.is_empty() && name.trim() == *name)
                .ok_or("Claude native tool catalog contains an invalid tool name")?;
            if !names.insert(name) {
                return Err("Claude native tool catalog contains duplicate tool names".to_owned());
            }
            tools.push(NativeTool {
                name: name.to_owned(),
                kind: claude_native_tool_kind(name),
            });
        }
        Ok(NativeToolCatalog {
            backend_kind: BackendKind::Claude,
            session_id: SessionId(session_id.to_owned()),
            tools,
        })
    })())
}

/// The slash commands a `system`/`init` frame reports: every user-invocable
/// name, and the subset the CLI marks terminal-bound (`exit`, `statusline`, …)
/// that a headless session cannot honor and remote UIs are told to hide.
struct ClaudeInitSlashCommands {
    names: Option<Vec<String>>,
    terminal: Vec<String>,
}

fn claude_init_frame_slash_commands(value: &Value) -> Option<ClaudeInitSlashCommands> {
    if value.get("type").and_then(Value::as_str) != Some("system")
        || value.get("subtype").and_then(Value::as_str) != Some("init")
    {
        return None;
    }
    let names = |key: &str| {
        value.get(key).and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.trim_start_matches('/').to_owned())
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
        })
    };
    Some(ClaudeInitSlashCommands {
        names: names("slash_commands"),
        terminal: names("terminal_slash_commands").unwrap_or_default(),
    })
}

/// The commands an `initialize` control response describes. Unlike the `init`
/// frame's bare name list, these carry descriptions and argument hints.
fn claude_initialize_slash_commands(response: &Value) -> Option<Vec<SlashCommand>> {
    let commands = response.get("commands")?.as_array()?;
    Some(
        commands
            .iter()
            .filter_map(|command| {
                let name = command
                    .as_str()
                    .or_else(|| command.get("name").and_then(Value::as_str))?
                    .trim_start_matches('/');
                (!name.is_empty()).then(|| SlashCommand {
                    name: name.to_owned(),
                    description: command
                        .get("description")
                        .and_then(Value::as_str)
                        .and_then(normalize_nonempty),
                    input_hint: command
                        .get("argumentHint")
                        .and_then(Value::as_str)
                        .and_then(normalize_nonempty),
                })
            })
            .collect(),
    )
}

fn parse_claude_system_frame(value: &Value) -> Result<ClaudeSystemFrame, String> {
    serde_json::from_value::<ClaudeSystemFrame>(value.clone())
        .map_err(|err| format!("invalid Claude system frame: {err}; value={value}"))
}

fn claude_live_compaction_observation(
    value: &Value,
    system: &ClaudeSystemFrame,
    fallback_session_id: Option<&str>,
) -> Option<BackendObservedCompaction> {
    let boundary_uuid = system
        .uuid
        .clone()
        .or_else(|| value.get("uuid").and_then(Value::as_str).map(str::to_owned))?;
    let session_id = system
        .session_id
        .clone()
        .or_else(|| fallback_session_id.map(str::to_owned))
        .or_else(|| {
            value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })?;
    let metadata = system.compact_metadata.as_ref();
    let trigger = metadata
        .and_then(|metadata| metadata.get("trigger"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let trigger = if trigger == "manual" {
        CompactionTrigger::BackendObservedManual
    } else {
        CompactionTrigger::BackendAutomatic
    };
    Some(BackendObservedCompaction {
        observation_id: super::compaction::stable_observation_id(
            "claude",
            &session_id,
            &boundary_uuid,
        ),
        trigger,
        method: if trigger == CompactionTrigger::BackendAutomatic {
            CompactionMethod::BackendAutomatic
        } else {
            CompactionMethod::NativeTextCommand
        },
        provider_session_id: Some(SessionId(session_id)),
        metrics: claude_compaction_metrics(metadata),
        source: BackendCompactionObservationSource::ClaudeBoundary { boundary_uuid },
        user_focus: metadata
            .and_then(|metadata| metadata.get("user_context"))
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
            .map(|text| BackendCompactionUserFocus {
                text,
                provenance: BackendCompactionUserFocusProvenance::ProviderEcho,
            }),
    })
}

#[doc(hidden)]
pub fn validate_system_frame(value: &Value) -> Result<(), String> {
    parse_claude_system_frame(value).map(|_| ())
}

impl ClaudeStdoutSummary {
    fn best_text(&self) -> String {
        if let Some(text) = self
            .result_text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return text.to_string();
        }

        if let Some(text) = self
            .assistant_text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return text.to_string();
        }

        self.streamed_text.trim().to_string()
    }

    fn best_reasoning(&self) -> Option<String> {
        if let Some(reasoning) = self
            .result_reasoning
            .as_ref()
            .filter(|text| contains_non_whitespace(text))
        {
            return Some(reasoning.clone());
        }
        let blocks = [&self.streamed_reasoning, &self.held_thinking]
            .into_iter()
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>();
        (!blocks.is_empty()).then(|| blocks.join("\n\n"))
    }

    fn register_tool_call(&mut self, tool_call: ClaudeToolCall) -> bool {
        if tool_call.id.trim().is_empty() || self.seen_tool_ids.contains(&tool_call.id) {
            return false;
        }
        self.seen_tool_ids.insert(tool_call.id.clone());
        self.tool_name_by_id
            .insert(tool_call.id.clone(), tool_call.name.clone());
        self.tool_call_by_id
            .insert(tool_call.id.clone(), tool_call.clone());
        if let Some(preview) = claude_modify_preview(&tool_call.name, &tool_call.arguments) {
            self.tool_modify_preview_by_id
                .insert(tool_call.id.clone(), preview);
        }
        self.tool_calls.push(tool_call);
        true
    }

    fn error_message(&self) -> Option<String> {
        self.errors
            .iter()
            .map(|msg| msg.trim())
            .find(|msg| !msg.is_empty())
            .map(|msg| msg.to_string())
    }
}

#[derive(Clone)]
struct ClaudeToolCall {
    id: String,
    name: String,
    arguments: Value,
}

#[derive(Clone)]
struct ClaudeModifyPreview {
    file_path: String,
    before: String,
    after: String,
    lines_added: u64,
    lines_removed: u64,
}

struct ClaudeReplayToolExecution {
    tool_call_id: String,
    tool_name: String,
    success: bool,
    tool_result: Value,
    error: Option<String>,
}

struct ClaudePhaseEmission {
    text: String,
    reasoning: Option<String>,
    model: Option<String>,
    usage: Option<Value>,
    tool_calls: Vec<ClaudeToolCall>,
}

#[derive(Debug, Clone)]
struct ClaudeTurnUsage {
    turn: Value,
    cumulative: Option<Value>,
}

#[derive(Default)]
struct ClaudeTerminalPhaseOptions {
    turn_id: u64,
    model_hint: Option<String>,
    turn_usage: Option<ClaudeTurnUsage>,
    cancelled: bool,
}

#[derive(Debug, Clone, Default)]
struct ClaudeMessageUsage {
    request: Option<Value>,
    turn: Option<Value>,
    cumulative: Option<Value>,
}

struct ClaudeClosedRequestUsage {
    native_message_id: String,
    message_id: protocol::ChatMessageId,
    generation: u64,
    usage: ClaudeMessageUsage,
    turn_is_native_aggregate: bool,
}

fn claude_message_token_usage(usage: ClaudeMessageUsage) -> Option<MessageTokenUsage> {
    let request = usage.request.and_then(claude_token_usage);
    let turn = usage.turn.and_then(claude_token_usage);
    let cumulative = usage.cumulative.and_then(claude_token_usage);
    if request.is_none() && turn.is_none() && cumulative.is_none() {
        return None;
    }
    let turn_reported = turn.is_some();
    let known = |usage| TokenUsageScope::Known {
        usage: Box::new(usage),
    };
    let unavailable = |reason| TokenUsageScope::Unavailable { reason };
    Some(MessageTokenUsage {
        session_meter: None,
        request: request
            .map(known)
            .unwrap_or_else(|| unavailable(TokenUsageUnavailableReason::BackendDidNotReport)),
        turn: turn
            .map(known)
            .unwrap_or_else(|| unavailable(TokenUsageUnavailableReason::BackendDidNotReport)),
        cumulative: cumulative.map(known).unwrap_or_else(|| {
            unavailable(if turn_reported {
                TokenUsageUnavailableReason::ProviderScopeAmbiguous
            } else {
                TokenUsageUnavailableReason::BackendDidNotReport
            })
        }),
    })
}

fn claude_token_usage(value: Value) -> Option<TokenUsage> {
    serde_json::from_value(value)
        .map_err(|error| tracing::warn!(%error, "dropping invalid Claude token usage"))
        .ok()
}

fn claude_declared_tool_name(name: &str) -> &str {
    name.strip_prefix("mcp__")
        .and_then(|qualified| qualified.split_once("__"))
        .map_or(name, |(_server, tool)| tool)
}

fn claude_tool_use_data(value: Value, default_content_offset: u32) -> Option<ToolUseData> {
    let tool_call_id = value
        .get("tool_call_id")
        .or_else(|| value.get("id"))
        .and_then(Value::as_str)?
        .trim()
        .to_owned();
    if tool_call_id.is_empty() {
        return None;
    }
    let name = value.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    Some(ToolUseData {
        tool_call_id,
        name: claude_declared_tool_name(name).to_owned(),
        arguments: value.get("arguments").cloned().unwrap_or(Value::Null),
        content_offset: value
            .get("content_offset")
            .and_then(Value::as_u64)
            .and_then(|offset| u32::try_from(offset).ok())
            .or(Some(default_content_offset)),
    })
}

enum ClaudeHistoryReplayItem {
    Message(Value),
    ToolRequest(ClaudeToolCall),
    ToolExecutionCompleted(ClaudeReplayToolExecution),
    Compaction(BackendObservedCompaction),
}

fn claude_replay_requires_resume_bootstrap(items: &[ClaudeHistoryReplayItem]) -> bool {
    let Some(ClaudeHistoryReplayItem::Message(message)) = items
        .iter()
        .rev()
        .find(|item| matches!(item, ClaudeHistoryReplayItem::Message(_)))
    else {
        return true;
    };
    let provider_quiescent_after_interrupt = message
        .get("sender")
        .and_then(Value::as_str)
        .is_some_and(|sender| sender.eq_ignore_ascii_case("user"))
        && message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| {
                matches!(
                    content.trim(),
                    "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
                )
            });
    !provider_quiescent_after_interrupt
}

struct ClaudeSessionReplay {
    items: Vec<ClaudeHistoryReplayItem>,
    cumulative_usage: Option<Value>,
    cumulative_usage_complete: bool,
}

#[derive(Debug)]
enum ClaudeSessionHistoryError {
    Missing { target: String, detail: String },
    Other(String),
}

impl ClaudeSessionHistoryError {
    fn missing(target: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Missing {
            target: target.into(),
            detail: detail.into(),
        }
    }

    fn other(message: impl Into<String>) -> Self {
        Self::Other(message.into())
    }
}

impl std::fmt::Display for ClaudeSessionHistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing { target, detail } => {
                write!(f, "Claude session history '{target}' is missing: {detail}")
            }
            Self::Other(message) => f.write_str(message),
        }
    }
}

enum TurnOutcome {
    Completed {
        summary: ClaudeStdoutSummary,
        model_hint: Option<String>,
    },
    Cancelled {
        summary: ClaudeStdoutSummary,
    },
    Failed {
        summary: ClaudeStdoutSummary,
        error: String,
    },
}

impl TurnOutcome {
    fn summary(&self) -> &ClaudeStdoutSummary {
        match self {
            TurnOutcome::Completed { summary, .. } => summary,
            TurnOutcome::Cancelled { summary } => summary,
            TurnOutcome::Failed { summary, .. } => summary,
        }
    }
}

enum TurnStartError {
    Cancelled,
    Failed(String),
}

struct ClaudeProcessSpawnConfig {
    program: Option<String>,
    workspace_root: String,
    workspace_roots: Option<Vec<String>>,
    session_id: Option<String>,
    fork_from_session_id: Option<String>,
    ephemeral: bool,
    model: Option<String>,
    effort: Option<ClaudeEffort>,
    fast_mode: Option<bool>,
    permission_mode: Option<String>,
    startup_mcp_config_json: Option<String>,
    steering_content: Option<String>,
    agent_identity: Option<AgentIdentity>,
    tools_disabled: bool,
    excluded_tool_categories: Vec<protocol::ToolCategory>,
    /// Root of this session's inline skill plugin. Rebuilt into every process
    /// config from `ClaudeState`, so a respawned or forked process points at
    /// the same root the session already materialized. `None` when no skill
    /// is exposable.
    skill_plugin_root: Option<String>,
}

#[derive(Clone)]
struct AskUserQuestionControlRequest {
    request_id: String,
    tool_call_id: String,
    tool_name: String,
    input: Value,
}

#[derive(Clone)]
struct ExitPlanModeControlRequest {
    request_id: String,
    tool_call_id: String,
    tool_name: String,
    input: Value,
}

/// Identity a skill failure was decided against.
///
/// A failure is decided at one moment and committed at another, with awaits in
/// between; a cancel can land in that gap. Carrying the process generation and
/// the exact turn the decision was made for lets the commit revalidate rather
/// than assume, so a stale decision can never settle a turn it was not about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SkillFailureTarget {
    generation: u64,
    turn_id: Option<u64>,
}

/// What a committed skill gap hands back for the caller to finish.
///
/// Only the watchdog: the gap does not touch the turn's outcome sender, because
/// a turn is not failed by a skill the session could not expose.
struct CommittedSkillFailure {
    watchdog: Option<JoinHandle<()>>,
}

impl ClaudeInner {
    /// Stop one background command, sub-agent or workflow this process owns,
    /// named by its card.
    ///
    /// The CLI owns the process, so it does the killing: `stop_task` takes the
    /// task id from `task_started` and runs the same kill the model's own
    /// KillShell tool would. Measured against 2.1.241 — the CLI answers
    /// `success` and then reports the task `stopped`, which is already mapped
    /// to a cancelled card, so the success path does not have to close it.
    async fn cancel_background_task_arc(
        this: Arc<Self>,
        tool_call_id: &str,
    ) -> CancelBackgroundTaskOutcome {
        let task_id = {
            let registry = this
                .background_tasks
                .lock()
                .expect("background task registry mutex poisoned");
            registry
                .entries
                .values()
                .find(|entry| {
                    entry.tool_use_id == tool_call_id
                        && entry.state.status == BackgroundTaskStatus::Running
                        && entry.execution_mode == Some(ToolExecutionMode::Background)
                })
                .map(|entry| entry.state.task_id.clone())
        };
        let task_id = task_id.or_else(|| this.detached_native_task(tool_call_id));
        let Some(task_id) = task_id else {
            // The registry is the record of what this process owns; it saying
            // nothing means nothing is running under this card. Closing the
            // card is the agent actor's job, which knows whether one is still
            // open.
            return CancelBackgroundTaskOutcome::NotTracked;
        };
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "stop_task",
                "task_id": task_id,
            },
        });
        match this
            .send_control_request_value(request_id, request, Some(CLAUDE_CONTROL_RESPONSE_TIMEOUT))
            .await
        {
            Ok(_) => CancelBackgroundTaskOutcome::Cancelled,
            Err(error) => CancelBackgroundTaskOutcome::Failed(error),
        }
    }

    async fn execute_arc(this: Arc<Self>, command: SessionCommand) -> Result<(), String> {
        match command {
            SessionCommand::CancelBackgroundTask { tool_call_id } => {
                match Self::cancel_background_task_arc(this, &tool_call_id).await {
                    CancelBackgroundTaskOutcome::Cancelled
                    | CancelBackgroundTaskOutcome::NotTracked => Ok(()),
                    CancelBackgroundTaskOutcome::Failed(error) => Err(error),
                }
            }
            SessionCommand::SendMessage {
                message,
                images,
                origin,
            } => {
                match Self::send_message(this.clone(), message, images, None, origin).await? {
                    ClaudeSendAdmission::Handled => Ok(()),
                    // See `send_message_payload`: this command path cannot
                    // hand the message back for requeueing.
                    ClaudeSendAdmission::Busy => {
                        this.emit_error(
                            "Claude is busy with another turn; the message was not delivered.",
                        );
                        Err("Claude backend was busy on a path that cannot requeue".to_string())
                    }
                }
            }
            SessionCommand::CancelConversation => this.cancel_active_turn(None).await.map(|_| ()),
            SessionCommand::GetSettings => {
                this.emit_settings().await;
                Ok(())
            }
            SessionCommand::ListSessions => this.list_sessions().await,
            SessionCommand::ResumeSession { session_id } => this.resume_session(session_id).await,
            SessionCommand::DeleteSession { session_id } => this.delete_session(session_id).await,
            SessionCommand::ListProfiles => {
                this.emitter.profiles_list(Vec::new());
                Ok(())
            }
            SessionCommand::SwitchProfile { profile_name: _ } => Ok(()),
            SessionCommand::GetModuleSchemas => {
                this.emitter.module_schemas(Vec::new());
                Ok(())
            }
            SessionCommand::ListModels => {
                this.ensure_process_ready().await?;
                let models = this
                    .state
                    .with(|state| state.native_models.clone())
                    .await
                    .ok_or("Claude model catalog unavailable")?;
                this.emitter.models_list(
                    models
                        .iter()
                        .map(|model| {
                            json!({
                                "id": model.value,
                                "displayName": model.display_name,
                                "description": model.description,
                            })
                        })
                        .collect(),
                );
                Ok(())
            }
            SessionCommand::UpdateSettings {
                settings,
                persist: _,
            } => {
                let mut changed_process_setting = false;
                if let Some(obj) = settings.as_object() {
                    let effort_update = obj
                        .get("effort")
                        .or_else(|| obj.get("reasoning_effort"))
                        .map(parse_claude_effort_setting)
                        .transpose()?;
                    let speed_update = obj
                        .get("speed")
                        .map(|value| match value {
                            Value::Null => Ok(None),
                            Value::String(speed) if speed == "standard" => Ok(Some(false)),
                            Value::String(speed) if speed == "fast" => Ok(Some(true)),
                            _ => Err("Claude speed must be standard, fast, or null".to_owned()),
                        })
                        .transpose()?;
                    let obj = obj.clone();
                    changed_process_setting = this
                        .state
                        .with(move |state| {
                            let mut changed_process_setting = false;
                            if let Some(next) = speed_update {
                                changed_process_setting |= state.fast_mode != next;
                                state.fast_mode = next;
                            }
                            if let Some(model_value) = obj.get("model") {
                                let next = normalize_optional_string(model_value);
                                changed_process_setting |= state.model != next;
                                state.model = next;
                            }

                            if let Some(next) = effort_update {
                                changed_process_setting |= state.effort != next;
                                state.effort = next;
                            }

                            if let Some(permission_mode_value) = obj
                                .get("permission_mode")
                                .or_else(|| obj.get("permissionMode"))
                                .or_else(|| obj.get("approval_policy"))
                            {
                                if permission_mode_value.is_null() {
                                    changed_process_setting |= state.permission_mode.is_some();
                                    state.permission_mode = None;
                                } else if let Some(permission_mode) =
                                    normalize_claude_permission_mode(permission_mode_value)
                                {
                                    changed_process_setting |= state.permission_mode.as_deref()
                                        != Some(permission_mode.as_str());
                                    state.permission_mode = Some(permission_mode);
                                }
                            }
                            if changed_process_setting {
                                state.stale_process_generation = Some(state.process_generation);
                            }
                            Ok::<_, String>(changed_process_setting)
                        })
                        .await?;
                }
                if changed_process_setting {
                    let idle = this.state.with(|state| state.active_turn.is_none()).await;
                    if idle {
                        this.retire_stale_process().await;
                    }
                }
                this.emit_settings().await;
                Ok(())
            }
        }
    }

    async fn send_message(
        this: Arc<Self>,
        message: String,
        images: Option<Vec<ImageAttachment>>,
        tool_response: Option<SendMessageToolResponse>,
        origin: Option<protocol::MessageOrigin>,
    ) -> Result<ClaudeSendAdmission, String> {
        if let Some(tool_response) = tool_response {
            if this
                .answer_pending_tool_response(tool_response, message.clone())
                .await?
            {
                return Ok(ClaudeSendAdmission::Handled);
            }
            this.reject_unmatched_tool_response().await;
            return Ok(ClaudeSendAdmission::Handled);
        }

        Ok(this.start_turn(message, images, origin).await)
    }

    /// Start a user turn, or report that the backend is busy with a turn it
    /// already has in flight. On `Busy` nothing is emitted or consumed — the
    /// caller retains the message and requeues it above the backend.
    async fn start_turn(
        self: Arc<Self>,
        message: String,
        images: Option<Vec<ImageAttachment>>,
        origin: Option<protocol::MessageOrigin>,
    ) -> ClaudeSendAdmission {
        let images = images.unwrap_or_default();
        // Admission, the user-visible start, and the turn task's launch are one
        // transition: a caller dropped after it cannot strand the reservation,
        // and nothing can observe the turn before its start events.
        self.state
            .with_after_relocation(move |state, inner| {
                if state.closing {
                    inner.emit_error("Claude backend is shutting down; the message was not sent.");
                    return ClaudeSendAdmission::Handled;
                }
                if state.active_turn.is_some() {
                    return ClaudeSendAdmission::Busy;
                }

                inner.open_user_turn(
                    state,
                    ClaudeUserPrompt {
                        message,
                        images,
                        origin,
                    },
                    None,
                );
                ClaudeSendAdmission::Handled
            })
            .await
    }

    /// Install an admitted user turn and launch its owner task. A prompt that
    /// was `written` ahead of its turn is not written again.
    fn open_user_turn(
        self: &Arc<Self>,
        state: &mut ClaudeState,
        prompt: ClaudeUserPrompt,
        written: Option<ClaudeWrittenPrompt>,
    ) {
        let ClaudeUserPrompt {
            message,
            images,
            origin,
        } = prompt;
        let turn_id = CLAUDE_TURN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let process_exited = written.as_ref().is_some_and(|written| {
            state
                .runtime
                .as_ref()
                .is_none_or(|runtime| runtime.generation != written.process_generation)
        });
        let already_written = written.is_some();
        state.active_turn = Some(ActiveTurn {
            id: turn_id,
            owner: ClaudeTurnOwner::User,
            outcome_tx: Some(outcome_tx),
            prompt_written: already_written,
            unread: written
                .into_iter()
                .map(|written| ClaudeUnreadMessage::prompt(written.uuid))
                .collect(),
            withdrawn: false,
            interrupt_requested: false,
            replacement: None,
            pending_ask_user_question: None,
            pending_exit_plan_mode: None,
            quiesced_waiters: Vec::new(),
        });
        let model_hint = state.model.clone();
        let ephemeral = state.ephemeral;

        // The user bubble is emitted only once the turn is admitted, so a
        // busy hand-back (which redispatches later) can never duplicate it and
        // the chat never shows a message that was not delivered.
        if origin != Some(protocol::MessageOrigin::HostRestart) {
            self.emit_user_message_added(
                &message,
                (!images.is_empty()).then_some(images.as_slice()),
                origin,
            );
        }
        self.emit_typing_status(true);

        let inner = Arc::clone(self);
        crate::backend::subprocess::spawn(async move {
            let started = if process_exited {
                Err(TurnStartError::Failed(
                    "Claude exited before it could answer this message".to_string(),
                ))
            } else if already_written {
                Ok(())
            } else {
                inner
                    .write_turn_to_persistent_process(turn_id, &message, &images)
                    .await
            };
            match started {
                Ok(()) => {}
                Err(TurnStartError::Cancelled) => {
                    inner
                        .complete_active_turn_with_outcome(
                            turn_id,
                            TurnOutcome::Cancelled {
                                summary: ClaudeStdoutSummary::default(),
                            },
                        )
                        .await;
                }
                Err(TurnStartError::Failed(error)) => {
                    inner
                        .complete_active_turn_with_outcome(
                            turn_id,
                            TurnOutcome::Failed {
                                summary: ClaudeStdoutSummary::default(),
                                error,
                            },
                        )
                        .await;
                }
            }

            let outcome = outcome_rx.await.unwrap_or_else(|_| TurnOutcome::Failed {
                summary: ClaudeStdoutSummary::default(),
                error: "Claude turn ended before returning a result".to_string(),
            });

            inner
                .finalize_turn(turn_id, outcome, ephemeral, model_hint)
                .await;
        });
    }

    /// Close a cancelled turn and, in the same transition, open the turn of the
    /// replacement written behind its interrupt, so nothing can start between.
    async fn end_cancelled_turn(&self, turn_id: u64) -> (Vec<oneshot::Sender<()>>, bool) {
        self.state
            .with_inner(move |state, inner| {
                let ended = state.active_turn.take_if(|active| active.id == turn_id);
                inner.emit_operation_cancelled("Claude turn cancelled.");
                let Some(ended) = ended else {
                    return (Vec::new(), false);
                };
                let Some(replacement) = ended.replacement else {
                    return (ended.quiesced_waiters, false);
                };
                inner.open_user_turn(state, replacement.prompt, Some(replacement.written));
                if let Some(opened) = state.active_turn.as_mut() {
                    opened
                        .unread
                        .extend(ended.unread.into_iter().map(|message| ClaudeUnreadMessage {
                            prompt: false,
                            ..message
                        }));
                }
                let _ = replacement.started.send(());
                (ended.quiesced_waiters, true)
            })
            .await
    }

    /// Wait out the hand-off from a finished turn to its replacement. The CLI
    /// answers the replacement as soon as it reports the interrupted result,
    /// which can beat the finalizer. Returns whether a turn may now own the
    /// frame. The finalizer never waits on the stdout reader.
    async fn await_replacement_turn(&self) -> bool {
        let handoff = self
            .state
            .with(|state| {
                let active = state.active_turn.as_mut()?;
                if active.outcome_tx.is_some() {
                    return Some(None);
                }
                active.replacement.as_ref()?;
                let (quiesced_tx, quiesced_rx) = oneshot::channel();
                active.quiesced_waiters.push(quiesced_tx);
                Some(Some(quiesced_rx))
            })
            .await;
        match handoff {
            None => false,
            Some(None) => true,
            Some(Some(quiesced)) => {
                let _ = quiesced.await;
                true
            }
        }
    }

    /// Write a user message into the turn that is already running. The CLI reads
    /// it at its next model step. A turn that ends before that step is followed
    /// at once by a run that answers it; either way the `result` that covers the
    /// message names its uuid, and the turn stays open until one does.
    async fn steer(
        self: &Arc<Self>,
        payload: protocol::SendMessagePayload,
    ) -> crate::backend::SteerOutcome {
        use crate::backend::SteerOutcome;

        let admitted = self
            .state
            .with_inner(move |state, inner| {
                if state.closing {
                    return Err(Box::new(SteerOutcome::Closed));
                }
                let slash_command =
                    super::invokes_slash_command(state.slash_commands.as_ref(), &payload.message);
                let Some(active) = state.active_turn.as_mut() else {
                    return Err(Box::new(SteerOutcome::NoActiveTurn(payload)));
                };
                // A compaction has no model step to read the message, the CLI
                // recognizes a slash command only at the head of a run, and a
                // turn blocked on the user takes their answer, not a message.
                if matches!(active.owner, ClaudeTurnOwner::Compaction(_))
                    || payload.tool_response.is_some()
                    || slash_command
                    || active.pending_ask_user_question.is_some()
                    || active.pending_exit_plan_mode.is_some()
                {
                    return Err(Box::new(SteerOutcome::Unsupported(payload)));
                }
                if active.outcome_tx.is_none() || active.interrupt_requested {
                    return Err(Box::new(SteerOutcome::NoActiveTurn(payload)));
                }
                let images =
                    protocol_images_to_attachments(payload.images.clone()).unwrap_or_default();
                let uuid = uuid::Uuid::new_v4().to_string();
                let mut input = build_stream_json_user_message(&payload.message, &images);
                input["uuid"] = json!(uuid);
                let written = if active.prompt_written {
                    let Some(runtime) = state.runtime.as_ref() else {
                        return Err(Box::new(SteerOutcome::NoActiveTurn(payload)));
                    };
                    let written = runtime.stdin.submit(&input);
                    active.unread.push(ClaudeUnreadMessage {
                        uuid,
                        prompt: false,
                        held: None,
                        kept: false,
                    });
                    Some((active.id, written))
                } else {
                    active.unread.push(ClaudeUnreadMessage {
                        uuid,
                        prompt: false,
                        held: Some(input),
                        kept: false,
                    });
                    None
                };
                inner.emit_user_message_added(
                    &payload.message,
                    (!images.is_empty()).then_some(images.as_slice()),
                    payload.origin,
                );
                Ok(written)
            })
            .await;
        let written = match admitted {
            Ok(written) => written,
            Err(outcome) => return *outcome,
        };
        if let Some((turn_id, written)) = written
            && let Err(error) = written.result().await
        {
            tracing::error!(turn_id, error, "Failed to steer Claude turn");
            self.complete_active_turn_with_outcome(
                turn_id,
                TurnOutcome::Failed {
                    summary: ClaudeStdoutSummary::default(),
                    error: format!(
                        "Failed to send a message into the running Claude turn: {error}"
                    ),
                },
            )
            .await;
        }
        SteerOutcome::Accepted
    }

    /// Strike off the messages `result` answered and, once none are left, take
    /// the turn's outcome in the same transition, so no steer can be admitted
    /// to a turn that has already ended.
    async fn settle_result(&self, turn_id: u64, result: &Value) -> ClaudeResultSettlement {
        let answered = result
            .get("user_message_uuids")
            .and_then(Value::as_array)
            .map(|uuids| {
                uuids
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<HashSet<_>>()
            });
        // The CLI omits the list from a notice's result that covers no message.
        let notice = result
            .get("origin")
            .and_then(|origin| origin.get("kind"))
            .and_then(Value::as_str)
            == Some("task-notification");
        let answered = if notice {
            Some(answered.unwrap_or_default())
        } else {
            answered
        };
        self.state
            .with(move |state| {
                let Some(active) = state
                    .active_turn
                    .as_mut()
                    .filter(|active| active.id == turn_id)
                else {
                    return ClaudeResultSettlement::Ended(None);
                };
                active.unread.retain(|message| {
                    !(message.prompt && !notice
                        || answered
                            .as_ref()
                            .is_some_and(|answered| answered.contains(&message.uuid)))
                });
                // The replacement runs next, ahead of any message the CLI kept.
                if active.unread.is_empty()
                    || active.replacement.is_some()
                        && active.unread.iter().all(|message| message.kept)
                {
                    ClaudeResultSettlement::Ended(active.outcome_tx.take())
                } else if answered.is_none() {
                    ClaudeResultSettlement::Unaccounted(active.outcome_tx.take())
                } else {
                    ClaudeResultSettlement::MessagesUnread
                }
            })
            .await
    }

    /// Take the outcome of a stopped turn whose messages have all been withdrawn.
    async fn take_outcome_of_withdrawn_turn(&self) -> Option<oneshot::Sender<TurnOutcome>> {
        self.state
            .with(move |state| {
                let active = state.active_turn.as_mut()?;
                if !active.withdrawn {
                    return None;
                }
                active.outcome_tx.take()
            })
            .await
    }

    async fn begin_compaction(
        self: Arc<Self>,
        request: BackendCompactionRequest,
    ) -> BackendCompactionStart {
        let focus = match claude_compaction_focus(&request) {
            Err(()) => {
                return BackendCompactionStart::NotDispatched {
                    reason: BackendCompactionNotDispatchedReason::InvalidFocus,
                };
            }
            Ok(focus) => focus,
        };
        let admitted = self
            .state
            .with_after_relocation({
                let request = request.clone();
                move |state, inner| {
                    if state.closing {
                        return Err(BackendCompactionStart::NotDispatched {
                            reason: BackendCompactionNotDispatchedReason::BackendClosed,
                        });
                    }
                    if state.pending_compaction.is_some() {
                        return Err(BackendCompactionStart::Deferred {
                            reason: BackendCompactionDeferredReason::AnotherCompactionActive,
                        });
                    }
                    if state.active_turn.is_some() {
                        return Err(BackendCompactionStart::Deferred {
                            reason: BackendCompactionDeferredReason::ActiveTurn,
                        });
                    }
                    if let Some(start) = super::compaction::not_dispatched_for_capability(
                        &state.compaction_capability.borrow(),
                    ) {
                        return Err(start);
                    }
                    let turn_id = CLAUDE_TURN_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let (terminal_tx, terminal_rx) = oneshot::channel();
                    let (timeout_cancel_tx, timeout_cancel_rx) = oneshot::channel();
                    state.active_turn = Some(ActiveTurn {
                        id: turn_id,
                        owner: ClaudeTurnOwner::Compaction(request.operation_id.clone()),
                        outcome_tx: None,
                        prompt_written: false,
                        interrupt_requested: false,
                        replacement: None,
                        pending_ask_user_question: None,
                        pending_exit_plan_mode: None,
                        unread: Vec::new(),
                        withdrawn: false,
                        quiesced_waiters: Vec::new(),
                    });
                    let process_generation = state.process_generation;
                    state.pending_compaction = Some(PendingClaudeCompaction {
                        request,
                        terminal_tx: Some(terminal_tx),
                        timeout_cancel_tx: Some(timeout_cancel_tx),
                        turn_id,
                        process_generation,
                        dispatched_at: std::time::Instant::now(),
                        write_submitted: false,
                        boundary: None,
                        compact_result: None,
                        compact_error: None,
                        terminal_result_seen: false,
                        result_is_error: false,
                        diagnostic: None,
                    });
                    Ok((
                        ClaudeCompactionReservation {
                            state: Some(inner.state.clone()),
                            turn_id,
                        },
                        terminal_rx,
                        timeout_cancel_rx,
                    ))
                }
            })
            .await;
        let (reservation, terminal_rx, timeout_cancel_rx) = match admitted {
            Ok(admitted) => admitted,
            Err(start) => return start,
        };
        // Dispatch belongs to its own task from here, so a caller dropped
        // mid-dispatch cannot strand the reserved compaction turn.
        let (start_tx, start_rx) = oneshot::channel();
        crate::backend::subprocess::spawn(async move {
            let start = self
                .dispatch_compaction(reservation, request, focus, terminal_rx, timeout_cancel_rx)
                .await;
            let _ = start_tx.send(start);
        });
        start_rx
            .await
            .expect("Claude compaction dispatch ended without a start outcome")
    }

    async fn dispatch_compaction(
        self: Arc<Self>,
        reservation: ClaudeCompactionReservation,
        request: BackendCompactionRequest,
        focus: Option<String>,
        terminal_rx: oneshot::Receiver<BackendCompactionResult>,
        timeout_cancel_rx: oneshot::Receiver<()>,
    ) -> BackendCompactionStart {
        let turn_id = reservation.turn_id;
        if let Err(error) = self.ensure_current_process_ready().await {
            reservation.abandon().await;
            return BackendCompactionStart::NotDispatched {
                reason: BackendCompactionNotDispatchedReason::CapabilityUnknown(
                    BackendCompactionUnknownReason::CapabilityProbeFailed(error),
                ),
            };
        }
        let prompt = focus
            .as_deref()
            .map(|focus| format!("/compact {focus}"))
            .unwrap_or_else(|| "/compact".to_string());
        let input = build_stream_json_user_message(&prompt, &[]);
        let admission = self
            .state
            .with(move |state| {
                if let Some(start) = super::compaction::not_dispatched_for_capability(
                    &state.compaction_capability.borrow(),
                ) {
                    return Err(start);
                }
                let Some(active) = state
                    .active_turn
                    .as_ref()
                    .filter(|active| active.id == turn_id)
                else {
                    return Err(BackendCompactionStart::NotDispatched {
                        reason: BackendCompactionNotDispatchedReason::Interrupted,
                    });
                };
                if active.interrupt_requested {
                    return Err(BackendCompactionStart::NotDispatched {
                        reason: BackendCompactionNotDispatchedReason::Interrupted,
                    });
                }
                let Some(runtime) = state.runtime.as_ref() else {
                    return Err(BackendCompactionStart::NotDispatched {
                        reason: BackendCompactionNotDispatchedReason::BackendClosed,
                    });
                };
                let written = runtime.stdin.submit(&input);
                let generation = runtime.generation;
                state
                    .active_turn
                    .as_mut()
                    .expect("validated compaction turn")
                    .prompt_written = true;
                if let Some(pending) = state.pending_compaction.as_mut() {
                    pending.process_generation = generation;
                    pending.dispatched_at = std::time::Instant::now();
                    pending.write_submitted = true;
                }
                Ok(written)
            })
            .await;
        let written = match admission {
            Ok(written) => written,
            Err(start) => {
                reservation.abandon().await;
                return start;
            }
        };
        reservation.disarm();
        if let Err(error) = written.result().await {
            let result = self
                .finish_compaction(
                    turn_id,
                    BackendCompactionFailureKind::TransportClosed,
                    Some(format!(
                        "Claude compaction write may have reached the provider: {error}"
                    )),
                    true,
                )
                .await
                .unwrap_or_else(|| {
                    dispatch_uncertain_claude_result(request.operation_id.clone(), error)
                });
            return BackendCompactionStart::DispatchUncertain(Box::new(result));
        }
        let timeout_inner = Arc::clone(&self);
        crate::backend::subprocess::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(CLAUDE_COMPACTION_TIMEOUT) => {
                    let _ = timeout_inner
                        .finish_compaction(
                            turn_id,
                            BackendCompactionFailureKind::TimedOut,
                            Some("Timed out waiting for Claude compaction to quiesce".to_string()),
                            false,
                        )
                        .await;
                }
                _ = timeout_cancel_rx => {}
            }
        });
        BackendCompactionStart::Accepted(super::BackendAcceptedCompaction {
            operation_id: request.operation_id,
            terminal: terminal_rx,
        })
    }

    async fn finalize_turn(
        self: &Arc<Self>,
        turn_id: u64,
        outcome: TurnOutcome,
        ephemeral: bool,
        model_hint: Option<String>,
    ) {
        eprintln!("TYDE CLAUDE TURN FINALIZE START turn={turn_id}");
        let pending_question_failure = match &outcome {
            TurnOutcome::Cancelled { .. } => Some("Claude turn cancelled.".to_string()),
            TurnOutcome::Failed { error, .. } => Some(error.clone()),
            TurnOutcome::Completed { .. } => None,
        };
        if let Some(message) = pending_question_failure.as_deref() {
            self.fail_pending_ask_user_question(turn_id, message).await;
            self.fail_pending_exit_plan_mode(turn_id, message).await;
        }

        // Persist the CLI-assigned session id regardless of turn outcome.
        // Claude writes its JSONL as events stream; our backend state must
        // track that id so any later process restart can `--resume` it.
        if !ephemeral && let Some(session_id) = outcome.summary().session_id.clone() {
            self.set_session_id(session_id.clone()).await;
            self.emitter.session_started(&session_id);
        }

        match outcome {
            TurnOutcome::Completed {
                summary,
                model_hint: result_model_hint,
            } => {
                tracing::info!(
                    turn_id,
                    emitted_phases = summary.emitted_phase_count,
                    streamed_bytes = summary.streamed_text.len(),
                    assistant_bytes = summary.assistant_text.as_ref().map(String::len),
                    result_bytes = summary.result_text.as_ref().map(String::len),
                    tool_calls = summary.tool_calls.len(),
                    "Claude completed native turn payload"
                );
                let mut summary = summary;
                let turn_usage = self
                    .normalize_usage_for_turn(summary.result_turn_usage.clone())
                    .await;
                if !self
                    .emit_terminal_phase_or_placeholder(
                        &mut summary,
                        ClaudeTerminalPhaseOptions {
                            turn_id,
                            model_hint: result_model_hint.or(model_hint),
                            turn_usage,
                            cancelled: false,
                        },
                    )
                    .await
                    && summary.emitted_phase_count == 0
                {
                    self.emit_error("Claude returned no assistant output.");
                }
            }
            TurnOutcome::Cancelled { summary } => {
                let mut summary = summary;
                let turn_usage = self
                    .normalize_usage_for_turn(summary.result_turn_usage.clone())
                    .await;
                self.emit_terminal_phase_or_placeholder(
                    &mut summary,
                    ClaudeTerminalPhaseOptions {
                        turn_id,
                        model_hint: None,
                        turn_usage,
                        cancelled: true,
                    },
                )
                .await;
                let (quiesced_waiters, replaced) = self.end_cancelled_turn(turn_id).await;
                notify_turn_quiesced(quiesced_waiters);
                // The replacement is already running in this process; its own
                // finalizer retires a process that went stale meanwhile.
                if !replaced {
                    self.retire_stale_process().await;
                }
                return;
            }
            TurnOutcome::Failed { summary, error } => {
                let mut summary = summary;
                let turn_usage = self
                    .normalize_usage_for_turn(summary.result_turn_usage.take())
                    .await;
                let _ = self
                    .emit_terminal_phase_or_placeholder(
                        &mut summary,
                        ClaudeTerminalPhaseOptions {
                            turn_id,
                            model_hint: None,
                            turn_usage,
                            cancelled: false,
                        },
                    )
                    .await;
                let detail = summary.error_message().unwrap_or(error);
                self.emit_error(&detail);
            }
        }

        let quiesced_waiters = self.clear_active_turn_and_emit_idle(turn_id).await;
        notify_turn_quiesced(quiesced_waiters);
        self.retire_stale_process().await;
    }

    fn arm_cli_wake(&self) {
        self.pending_cli_wake
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    fn take_pending_cli_wake(&self) -> bool {
        self.pending_cli_wake
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }

    fn has_pending_cli_wake(&self) -> bool {
        self.pending_cli_wake
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_background_work_active(&self, active: bool) -> bool {
        self.background_work_active
            .swap(active, std::sync::atomic::Ordering::Relaxed)
    }

    fn emit_idle_if_quiescent(&self) {
        if !self
            .background_work_active
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.emit_typing_status(false);
        }
    }

    async fn emit_idle_if_no_active_turn(&self) {
        self.state
            .with_inner(|state, inner| {
                let active_turn = state.active_turn.as_ref().map(|turn| turn.id);
                let turn_active = state.active_turn.as_ref().is_some_and(|turn| {
                    !matches!(turn.owner, ClaudeTurnOwner::User) || turn.outcome_tx.is_some()
                });
                eprintln!(
                    "TYDE CLAUDE IDLE CHECK active_turn={active_turn:?} turn_active={turn_active} stream_open={}",
                    inner.emitter.is_stream_open()
                );
                if !turn_active {
                    inner.emit_idle_if_quiescent();
                }
            })
            .await;
    }

    /// Wait until no turn is installed, i.e. the previous turn's finalizer has
    /// run. The finalizer is a spawned task, so a turn that has already
    /// produced its `result` stays installed for a short window afterwards —
    /// and the CLI can deliver an entire wake burst inside that window.
    /// Retrying per frame is not enough, because every frame of the burst can
    /// land before the hand-off completes. Returns false on timeout.
    /// Safe to await on the stdout reader: the finalizer never waits on the
    /// reader's turn jobs.
    async fn await_active_turn_quiesced(&self, wait: Duration) -> bool {
        let quiesced_rx = self
            .state
            .with(|state| {
                let active = state.active_turn.as_mut()?;
                let (quiesced_tx, quiesced_rx) = oneshot::channel();
                active.quiesced_waiters.push(quiesced_tx);
                Some(quiesced_rx)
            })
            .await;
        let Some(quiesced_rx) = quiesced_rx else {
            return true;
        };
        matches!(
            tokio::time::timeout(wait, quiesced_rx).await,
            Ok(Ok(())) | Err(_)
        ) && self.state.with(|state| state.active_turn.is_none()).await
    }

    /// Open a turn for output the Claude CLI produced on its own initiative,
    /// with no pending user message — the CLI wakes the model when a
    /// background task finishes, and that turn is the only way the model gets
    /// to act on the result. Mirrors the scaffolding `start_turn` builds
    /// (allocate a turn id, emit typing + stream start, spawn the finalizer
    /// that awaits the outcome) so the unsolicited turn flows through the
    /// exact same completion path as a user-initiated one. It deliberately
    /// emits no user bubble. Returns `None` if a turn is somehow already
    /// active, or if the backend is closing.
    async fn begin_cli_initiated_turn(self: &Arc<Self>) -> Option<u64> {
        self.state
            .with_inner(|state, inner| {
                if state.closing || state.active_turn.is_some() {
                    return None;
                }
                let turn_id = CLAUDE_TURN_COUNTER.fetch_add(1, Ordering::Relaxed);
                let (outcome_tx, outcome_rx) = oneshot::channel();
                state.active_turn = Some(ActiveTurn {
                    id: turn_id,
                    owner: ClaudeTurnOwner::User,
                    outcome_tx: Some(outcome_tx),
                    prompt_written: true,
                    interrupt_requested: false,
                    replacement: None,
                    pending_ask_user_question: None,
                    pending_exit_plan_mode: None,
                    unread: Vec::new(),
                    withdrawn: false,
                    quiesced_waiters: Vec::new(),
                });
                let ephemeral = state.ephemeral;
                let model_hint = state.model.clone();

                let message_id = format!("claude-msg-{turn_id}");
                eprintln!("TYDE CLAUDE WAKE TURN BEGIN turn={turn_id} message={message_id}");
                inner.emit_typing_status(true);

                let this = Arc::clone(inner);
                crate::backend::subprocess::spawn(async move {
                    let outcome = outcome_rx.await.unwrap_or_else(|_| TurnOutcome::Failed {
                        summary: ClaudeStdoutSummary::default(),
                        error: "Claude turn ended before returning a result".to_string(),
                    });
                    this.finalize_turn(turn_id, outcome, ephemeral, model_hint)
                        .await;
                });

                Some(turn_id)
            })
            .await
    }

    async fn observe_compaction_frame(&self, turn_id: u64, value: &Value) {
        tracing::warn!(
            turn_id,
            frame = %value,
            "Claude compaction diagnostic frame"
        );
        if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
            let current_session_id = self.state.with(|state| state.session_id.clone()).await;
            if current_session_id
                .as_deref()
                .is_some_and(|current| current != session_id)
            {
                return;
            }
            if current_session_id.is_none() {
                self.set_session_id(session_id.to_string()).await;
            }
        }
        let message_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match message_type {
            "system" => {
                let Ok(system) = parse_claude_system_frame(value) else {
                    return;
                };
                match system.event() {
                    ClaudeSystemEvent::Status => {
                        let frame_session = system.session_id.clone().or_else(|| {
                            value
                                .get("session_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                        let compacting = system.status.as_deref() == Some("compacting");
                        let compact_result = system.compact_result;
                        let compact_error = system.compact_error;
                        let progress = self
                            .state
                            .with(move |state| {
                                let process_generation = state.process_generation;
                                let session_matches =
                                    frame_session.as_deref().is_none_or(|frame_session| {
                                        state.session_id.as_deref() == Some(frame_session)
                                    });
                                let pending = state.pending_compaction.as_mut()?;
                                if pending.turn_id != turn_id
                                    || pending.process_generation != process_generation
                                    || !pending.write_submitted
                                    || !session_matches
                                {
                                    return None;
                                }
                                let progress = compacting.then(|| BackendCompactionProgress {
                                    operation_id: pending.request.operation_id.clone(),
                                    stage: CompactionStage::Compacting,
                                    elapsed_ms: Some(
                                        pending.dispatched_at.elapsed().as_millis() as u64
                                    ),
                                });
                                if let Some(compact_result) = compact_result {
                                    pending.compact_result = Some(compact_result);
                                    pending.compact_error = compact_error;
                                }
                                progress
                            })
                            .await;
                        if let Some(progress) = progress {
                            self.emitter
                                .compaction_event(&BackendCompactionEvent::Progress(progress));
                        }
                    }
                    ClaudeSystemEvent::CompactBoundary => {
                        let trigger = system
                            .compact_metadata
                            .as_ref()
                            .and_then(|metadata| metadata.get("trigger"))
                            .and_then(Value::as_str)
                            .unwrap_or("auto");
                        if trigger != "manual" {
                            let session_id =
                                self.state.with(|state| state.session_id.clone()).await;
                            if let Some(observation) = claude_live_compaction_observation(
                                value,
                                &system,
                                session_id.as_deref(),
                            ) {
                                self.emitter
                                    .compaction_event(&BackendCompactionEvent::Observed(Box::new(
                                        observation,
                                    )));
                            }
                            return;
                        }
                        let Some(uuid) = system.uuid.clone().or_else(|| {
                            value.get("uuid").and_then(Value::as_str).map(str::to_owned)
                        }) else {
                            return;
                        };
                        let frame_session = system.session_id.clone().or_else(|| {
                            value
                                .get("session_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                        let metrics = claude_compaction_metrics(system.compact_metadata.as_ref());
                        self.state
                            .with(move |state| {
                                let process_generation = state.process_generation;
                                let session_matches =
                                    frame_session.as_deref().is_none_or(|frame_session| {
                                        state.session_id.as_deref() == Some(frame_session)
                                    });
                                let Some(pending) = state.pending_compaction.as_mut() else {
                                    return;
                                };
                                if pending.turn_id != turn_id
                                    || pending.process_generation != process_generation
                                    || !pending.write_submitted
                                    || !session_matches
                                {
                                    return;
                                }
                                pending.boundary = Some(ClaudeCompactionBoundary { uuid, metrics });
                            })
                            .await;
                    }
                    ClaudeSystemEvent::Init
                    | ClaudeSystemEvent::TaskStarted
                    | ClaudeSystemEvent::TaskProgress
                    | ClaudeSystemEvent::TaskNotification
                    | ClaudeSystemEvent::BackgroundTasksChanged
                    | ClaudeSystemEvent::TaskUpdated
                    | ClaudeSystemEvent::ThinkingTokens
                    | ClaudeSystemEvent::ApiRetry
                    | ClaudeSystemEvent::Unknown(_) => {}
                }
            }
            "assistant" => {
                let diagnostic = value
                    .get("message")
                    .and_then(extract_text_from_message)
                    .and_then(|diagnostic| normalize_nonempty(&diagnostic));
                if let Some(diagnostic) = diagnostic {
                    self.state
                        .with(move |state| {
                            if let Some(pending) = state.pending_compaction.as_mut()
                                && pending.turn_id == turn_id
                            {
                                pending.diagnostic = Some(diagnostic);
                            }
                        })
                        .await;
                }
            }
            "result" => {
                let result_is_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value.get("subtype").and_then(Value::as_str) == Some("error");
                let result_error = extract_result_error(value);
                self.state
                    .with(move |state| {
                        if let Some(pending) = state.pending_compaction.as_mut()
                            && pending.turn_id == turn_id
                        {
                            pending.terminal_result_seen = true;
                            pending.result_is_error = result_is_error;
                            if pending.diagnostic.is_none() {
                                pending.diagnostic = result_error;
                            }
                        }
                    })
                    .await;
            }
            _ => {}
        }
    }

    async fn finish_compaction(
        &self,
        turn_id: u64,
        forced_failure_kind: BackendCompactionFailureKind,
        forced_failure: Option<String>,
        dispatch_uncertain: bool,
    ) -> Option<BackendCompactionResult> {
        // The terminal hand-off happens inside the transition that takes the
        // compaction, so a caller torn down afterwards cannot lose it.
        let result = self
            .state
            .with_inner(move |state, inner| {
                let active_matches = state.active_turn.as_ref().is_some_and(|active| {
                    active.id == turn_id && matches!(active.owner, ClaudeTurnOwner::Compaction(_))
                });
                if !active_matches {
                    return None;
                }
                let mut pending = state.pending_compaction.take()?;
                if pending.turn_id != turn_id {
                    state.pending_compaction = Some(pending);
                    return None;
                }
                let interrupted = state
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active.interrupt_requested);
                let boundary = pending.boundary.as_ref();
                let typed_failed = pending.compact_result.as_deref() == Some("failed");
                let semantic_failure = forced_failure
                    .or_else(|| {
                        interrupted.then(|| "Claude compaction was interrupted".to_string())
                    })
                    .or_else(|| pending.compact_error.clone())
                    .or_else(|| {
                        pending.result_is_error.then(|| {
                            pending
                                .diagnostic
                                .clone()
                                .unwrap_or_else(|| "Claude returned an error result".to_string())
                        })
                    })
                    .or_else(|| {
                        typed_failed.then(|| {
                            pending
                                .diagnostic
                                .clone()
                                .unwrap_or_else(|| "Claude reported compaction failure".to_string())
                        })
                    })
                    .or_else(|| {
                        (!pending.terminal_result_seen).then(|| {
                            "Claude compaction did not reach a terminal result".to_string()
                        })
                    })
                    .or_else(|| {
                        boundary.is_none().then(|| {
                            "Claude returned a result without a manual compact boundary".to_string()
                        })
                    });
                tracing::warn!(
                    turn_id,
                    terminal_result_seen = pending.terminal_result_seen,
                    result_is_error = pending.result_is_error,
                    compact_result = ?pending.compact_result,
                    compact_error = ?pending.compact_error,
                    diagnostic = ?pending.diagnostic,
                    boundary = ?pending.boundary.as_ref().map(|boundary| &boundary.uuid),
                    semantic_failure = ?semantic_failure,
                    "Claude compaction terminal diagnostic"
                );
                let dispatch = if dispatch_uncertain {
                    BackendCompactionDispatchState::MayHaveReachedProvider
                } else {
                    BackendCompactionDispatchState::Accepted
                };
                let mutation = if boundary.is_some() {
                    BackendCompactionMutationState::Completed
                } else if dispatch_uncertain
                    || matches!(
                        forced_failure_kind,
                        BackendCompactionFailureKind::TimedOut
                            | BackendCompactionFailureKind::TransportClosed
                    )
                {
                    BackendCompactionMutationState::MayHaveMutated
                } else {
                    BackendCompactionMutationState::NotObserved
                };
                let metrics = boundary
                    .map(|boundary| boundary.metrics.clone())
                    .unwrap_or_default();
                let post_context_tokens = metrics
                    .after_tokens
                    .map(PostCompactionTokenCount::Trusted)
                    .unwrap_or(PostCompactionTokenCount::Unknown);
                let outcome = if let Some(message) = semantic_failure {
                    Err(BackendCompactionFailure {
                        kind: if interrupted {
                            BackendCompactionFailureKind::Interrupted
                        } else if typed_failed || pending.result_is_error {
                            BackendCompactionFailureKind::ProviderFailed
                        } else {
                            forced_failure_kind
                        },
                        message,
                    })
                } else {
                    Ok(BackendCompactionSuccess {
                        mechanism: CompactionMethod::NativeTextCommand,
                    })
                };
                let result = BackendCompactionResult {
                    operation_id: pending.request.operation_id.clone(),
                    dispatch,
                    mutation,
                    outcome,
                    provider_session_id: state.session_id.clone().map(SessionId),
                    metrics,
                    post_context_tokens,
                    evidence: BackendCompactionTerminalEvidence::Claude {
                        session_id: state.session_id.clone(),
                        boundary_uuid: boundary.map(|boundary| boundary.uuid.clone()),
                        compact_result: pending.compact_result.clone(),
                        terminal_result_seen: pending.terminal_result_seen,
                    },
                };
                let observation = boundary.and_then(|boundary| {
                    let session_id = state.session_id.clone()?;
                    Some(BackendObservedCompaction {
                        observation_id: super::compaction::stable_observation_id(
                            "claude",
                            &session_id,
                            &boundary.uuid,
                        ),
                        trigger: CompactionTrigger::BackendObservedManual,
                        method: CompactionMethod::NativeTextCommand,
                        provider_session_id: Some(SessionId(session_id)),
                        metrics: boundary.metrics.clone(),
                        source: BackendCompactionObservationSource::ClaudeBoundary {
                            boundary_uuid: boundary.uuid.clone(),
                        },
                        user_focus: pending.request.focus.clone().map(|text| {
                            BackendCompactionUserFocus {
                                text,
                                provenance: BackendCompactionUserFocusProvenance::TydeRequest,
                            }
                        }),
                    })
                });
                let terminal_tx = pending.terminal_tx.take();
                let timeout_cancel_tx = pending.timeout_cancel_tx.take();
                let waiters = state
                    .active_turn
                    .take()
                    .map(|active| active.quiesced_waiters)
                    .unwrap_or_default();
                if let Some(timeout_cancel_tx) = timeout_cancel_tx {
                    let _ = timeout_cancel_tx.send(());
                }
                if let Some(observation) = observation {
                    inner
                        .emitter
                        .compaction_event(&BackendCompactionEvent::Observed(Box::new(observation)));
                }
                if let Some(terminal_tx) = terminal_tx {
                    let _ = terminal_tx.send(result.clone());
                }
                notify_turn_quiesced(waiters);
                Some(result)
            })
            .await?;
        self.retire_stale_process().await;
        Some(result)
    }

    async fn active_turn_owner(&self, turn_id: u64) -> Option<ClaudeTurnOwner> {
        self.state
            .with(move |state| {
                state
                    .active_turn
                    .as_ref()
                    .filter(|active| active.id == turn_id)
                    .map(|active| active.owner.clone())
            })
            .await
    }

    async fn write_turn_to_persistent_process(
        self: &Arc<Self>,
        turn_id: u64,
        prompt: &str,
        images: &[ImageAttachment],
    ) -> Result<(), TurnStartError> {
        self.ensure_current_process_ready()
            .await
            .map_err(TurnStartError::Failed)?;

        let prompt = prompt.to_owned();
        let prompt = self
            .state
            .with(move |state| state.foreground_prompt(&prompt))
            .await
            .map_err(TurnStartError::Failed)?;
        let prompt_uuid = uuid::Uuid::new_v4().to_string();
        let mut input_message = build_stream_json_user_message(&prompt, images);
        input_message["uuid"] = json!(prompt_uuid);
        #[cfg(all(debug_assertions, feature = "test-support", unix))]
        claude_conformance_prompt_boundary()
            .await
            .map_err(TurnStartError::Failed)?;
        tracing::info!(turn_id, "writing Claude foreground prompt");
        // Waiter registration and the frame's place in stdin are one
        // transition, so the resume terminal cannot race past the waiter. The
        // prompt counts as written from here: the writer keeps any later steer
        // behind it.
        let (resume_bootstrap_generation, resume_bootstrap_rx, written) = self
            .state
            .with(move |state| {
                let Some(active) = state
                    .active_turn
                    .as_ref()
                    .filter(|active| active.id == turn_id)
                else {
                    return Err(TurnStartError::Cancelled);
                };
                if active.interrupt_requested {
                    tracing::debug!(target: "tyde_claude_dispatch_receipt",
                        claude_cancelled_before_prompt = true,
                        "Claude cancelled reservation refused native prompt admission");
                    return Err(TurnStartError::Cancelled);
                }
                let runtime = state.runtime.as_ref().ok_or_else(|| {
                    TurnStartError::Failed("Claude CLI process is not running".to_string())
                })?;
                let written = runtime.stdin.submit(&input_message);
                if let Some(active) = state.active_turn.as_mut() {
                    for message in &mut active.unread {
                        if let Some(input) = message.held.take() {
                            // The CLI reads these behind the prompt, whose own
                            // write reports a closed pipe.
                            drop(runtime.stdin.submit(&input));
                        }
                    }
                }
                let (generation, receiver) =
                    if let Some(bootstrap) = state.resume_bootstrap.as_mut() {
                        let (completion, receiver) = oneshot::channel();
                        bootstrap.completions.push(completion);
                        (Some(bootstrap.generation), Some(receiver))
                    } else {
                        (None, None)
                    };
                if let Some(active) = state.active_turn.as_mut()
                    && active.id == turn_id
                {
                    active.prompt_written = true;
                    active.unread.push(ClaudeUnreadMessage::prompt(prompt_uuid));
                }
                Ok((generation, receiver, written))
            })
            .await?;
        let written = written.result().await;
        let succeeded = written.is_ok();
        self.state
            .with(move |state| {
                if succeeded {
                    state.resume_bootstrap_required = true;
                } else if let Some(active) = state.active_turn.as_mut()
                    && active.id == turn_id
                {
                    active.prompt_written = false;
                }
            })
            .await;
        if let Err(error) = written {
            if let Some(generation) = resume_bootstrap_generation {
                self.fail_resume_bootstrap(generation, &error).await;
            }
            return Err(TurnStartError::Failed(error));
        }
        if let (Some(generation), Some(receiver)) =
            (resume_bootstrap_generation, resume_bootstrap_rx)
        {
            let inner = Arc::clone(self);
            crate::backend::subprocess::spawn(async move {
                match tokio::time::timeout(CLAUDE_INITIALIZE_TIMEOUT, receiver).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => {
                        tracing::warn!(generation, error, "Claude resume bootstrap failed");
                    }
                    Ok(Err(_)) => {
                        tracing::warn!(generation, "Claude resume bootstrap waiter closed");
                    }
                    Err(_) => {
                        let error = format!(
                            "Timed out waiting for Claude resume bootstrap generation {generation} to reach its next turn boundary"
                        );
                        inner.fail_resume_bootstrap(generation, &error).await;
                    }
                }
            });
        }
        self.watch_for_skill_verification().await;
        Ok(())
    }

    async fn begin_ask_user_question_control_request(
        &self,
        request: AskUserQuestionControlRequest,
    ) -> Result<(), String> {
        self.state
            .with_inner(move |state, inner| {
                let active = state
                    .active_turn
                    .as_mut()
                    .ok_or_else(|| "Claude asked a question with no active turn".to_string())?;
                if active.interrupt_requested {
                    return Err(
                        "Claude asked a question after the turn was interrupted".to_string()
                    );
                }
                if active.pending_ask_user_question.is_some() {
                    return Err(
                        "Claude asked a second question before the first was answered".to_string(),
                    );
                }
                active.pending_ask_user_question = Some(PendingAskUserQuestionControl {
                    request_id: request.request_id,
                    tool_call_id: request.tool_call_id,
                    tool_name: request.tool_name,
                    input: request.input,
                });

                inner.emit_typing_status(false);
                Ok(())
            })
            .await
    }

    async fn begin_exit_plan_mode_control_request(
        &self,
        request: ExitPlanModeControlRequest,
    ) -> Result<(), String> {
        self.state
            .with_inner(move |state, inner| {
                let active = state.active_turn.as_mut().ok_or_else(|| {
                    "Claude requested plan approval with no active turn".to_string()
                })?;
                if active.interrupt_requested {
                    return Err(
                        "Claude requested plan approval after the turn was interrupted".to_string(),
                    );
                }
                if active.pending_ask_user_question.is_some()
                    || active.pending_exit_plan_mode.is_some()
                {
                    return Err(
                        "Claude requested plan approval while another user response is pending"
                            .to_string(),
                    );
                }
                active.pending_exit_plan_mode = Some(PendingExitPlanModeControl {
                    request_id: request.request_id,
                    tool_call_id: request.tool_call_id,
                    tool_name: request.tool_name,
                    input: request.input,
                });

                inner.emit_typing_status(false);
                Ok(())
            })
            .await
    }

    /// Nothing the provider does will settle a response it holds no request
    /// for. A running turn keeps its own lifecycle; otherwise the rejection
    /// is bracketed as its own turn so the accepted response settles.
    async fn reject_unmatched_tool_response(&self) {
        self.state
            .with_inner(|state, inner| {
                let bracketed = state.active_turn.is_none();
                if bracketed {
                    inner.emit_typing_status(true);
                }
                inner.emit_error("No matching pending tool request is waiting for that response.");
                if bracketed {
                    inner.emit_typing_status(false);
                }
            })
            .await;
    }

    async fn answer_pending_tool_response(
        self: &Arc<Self>,
        tool_response: SendMessageToolResponse,
        message: String,
    ) -> Result<bool, String> {
        match tool_response {
            SendMessageToolResponse::AskUserQuestion {
                tool_call_id,
                answer,
                ..
            } => {
                self.answer_pending_ask_user_question(tool_call_id, answer)
                    .await
            }
            SendMessageToolResponse::ExitPlanMode {
                tool_call_id,
                decision,
                feedback,
            } => {
                self.answer_pending_exit_plan_mode(tool_call_id, decision, feedback, message)
                    .await
            }
        }
    }

    async fn answer_pending_ask_user_question(
        self: &Arc<Self>,
        tool_call_id: String,
        message: String,
    ) -> Result<bool, String> {
        let answered = self
            .run_turn_job({
                let tool_call_id = tool_call_id.clone();
                move |inner| {
                    let tool_call_id = tool_call_id.clone();
                    let message = message.clone();
                    async move {
                        inner
                            .answer_pending_ask_user_question_in_order(tool_call_id, message)
                            .await
                    }
                }
            })
            .await;
        let Ok(answered) = answered else {
            // The process was torn down by whoever aborted its reader, so it
            // is not torn down again here: that could kill its replacement.
            let error =
                format!("Failed to send AskUserQuestion answer to Claude: {CLAUDE_STDIN_CLOSED}");
            let failed_error = error.clone();
            let outcome_tx = self
                .state
                .with_inner(move |state, inner| {
                    let active = state.active_turn.as_mut()?;
                    if active.interrupt_requested
                        || !active
                            .pending_ask_user_question
                            .as_ref()
                            .is_some_and(|pending| pending.tool_call_id == tool_call_id)
                    {
                        return None;
                    }
                    let pending = active.pending_ask_user_question.take()?;
                    inner.emit_ask_user_question_failed(&pending, &failed_error);
                    active.outcome_tx.take()
                })
                .await;
            if let Some(outcome_tx) = outcome_tx {
                let _ = outcome_tx.send(TurnOutcome::Failed {
                    summary: ClaudeStdoutSummary::default(),
                    error: error.clone(),
                });
            }
            return Err(error);
        };
        match answered {
            ClaudeAnswered::Settled(result) => result,
            ClaudeAnswered::WriteFailed { error, outcome_tx } => {
                self.retire_process_for_replacement().await;
                if let Some(outcome_tx) = outcome_tx {
                    let _ = outcome_tx.send(TurnOutcome::Failed {
                        summary: ClaudeStdoutSummary::default(),
                        error: error.clone(),
                    });
                }
                Err(error)
            }
        }
    }

    /// The part of an answer that must not interleave with the reader's
    /// frames. Process teardown is left to the caller, because it aborts the
    /// reader this may be running on.
    async fn answer_pending_ask_user_question_in_order(
        self: Arc<Self>,
        tool_call_id: String,
        message: String,
    ) -> ClaudeAnswered {
        let current = self
            .state
            .with(|state| {
                let active = state.active_turn.as_ref()?;
                if active.interrupt_requested {
                    return None;
                }
                Some((active.id, active.pending_ask_user_question.clone()))
            })
            .await;
        let Some((turn_id, Some(pending))) = current else {
            return ClaudeAnswered::Settled(Ok(false));
        };
        if pending.tool_call_id != tool_call_id {
            self.emit_error(&format!(
                "AskUserQuestion response targeted stale tool_call_id {tool_call_id}; pending tool_call_id is {}.",
                pending.tool_call_id
            ));
            return ClaudeAnswered::Settled(Ok(true));
        }

        let updated_input = ask_user_question_input_with_answer(&pending.input, &message);
        let payload =
            ask_user_question_control_response_payload(&pending.request_id, updated_input.clone());
        if let Err(err) = self.write_process_json_line(&payload).await {
            let error = format!("Failed to send AskUserQuestion answer to Claude: {err}");
            self.fail_pending_ask_user_question(turn_id, &error).await;
            let outcome_tx = self.take_active_turn_outcome_sender(turn_id).await;
            return ClaudeAnswered::WriteFailed { error, outcome_tx };
        }

        let Some(_) = self
            .take_pending_ask_user_question(turn_id, &pending.request_id)
            .await
        else {
            return ClaudeAnswered::Settled(Ok(true));
        };

        self.emit_tool_execution_completed(
            &pending.tool_call_id,
            &pending.tool_name,
            true,
            json!({"kind": "Other", "result": {"answer": message}}),
            None,
        );
        self.emit_typing_status(true);
        ClaudeAnswered::Settled(Ok(true))
    }

    async fn answer_pending_exit_plan_mode(
        self: &Arc<Self>,
        tool_call_id: String,
        decision: ExitPlanModeDecision,
        feedback: Option<String>,
        message: String,
    ) -> Result<bool, String> {
        let answered = self
            .run_turn_job({
                let tool_call_id = tool_call_id.clone();
                move |inner| {
                    let tool_call_id = tool_call_id.clone();
                    let feedback = feedback.clone();
                    let message = message.clone();
                    async move {
                        inner
                            .answer_pending_exit_plan_mode_in_order(
                                tool_call_id,
                                decision,
                                feedback,
                                message,
                            )
                            .await
                    }
                }
            })
            .await;
        let Ok(answered) = answered else {
            // The process was torn down by whoever aborted its reader, so it
            // is not torn down again here: that could kill its replacement.
            let error =
                format!("Failed to send ExitPlanMode response to Claude: {CLAUDE_STDIN_CLOSED}");
            let failed_error = error.clone();
            let outcome_tx = self
                .state
                .with_inner(move |state, inner| {
                    let active = state.active_turn.as_mut()?;
                    if active.interrupt_requested
                        || !active
                            .pending_exit_plan_mode
                            .as_ref()
                            .is_some_and(|pending| pending.tool_call_id == tool_call_id)
                    {
                        return None;
                    }
                    let pending = active.pending_exit_plan_mode.take()?;
                    inner.emit_exit_plan_mode_failed(&pending, &failed_error);
                    active.outcome_tx.take()
                })
                .await;
            if let Some(outcome_tx) = outcome_tx {
                let _ = outcome_tx.send(TurnOutcome::Failed {
                    summary: ClaudeStdoutSummary::default(),
                    error: error.clone(),
                });
            }
            return Err(error);
        };
        match answered {
            ClaudeAnswered::Settled(result) => result,
            ClaudeAnswered::WriteFailed { error, .. } => {
                self.shutdown_process().await;
                Err(error)
            }
        }
    }

    /// The part of an answer that must not interleave with the reader's
    /// frames. Process teardown is left to the caller, because it aborts the
    /// reader this may be running on.
    async fn answer_pending_exit_plan_mode_in_order(
        self: Arc<Self>,
        tool_call_id: String,
        decision: ExitPlanModeDecision,
        feedback: Option<String>,
        message: String,
    ) -> ClaudeAnswered {
        let current = self
            .state
            .with(|state| {
                let active = state.active_turn.as_ref()?;
                if active.interrupt_requested {
                    return None;
                }
                Some((active.id, active.pending_exit_plan_mode.clone()))
            })
            .await;
        let Some((turn_id, Some(pending))) = current else {
            return ClaudeAnswered::Settled(Ok(false));
        };
        if pending.tool_call_id != tool_call_id {
            self.emit_error(&format!(
                "ExitPlanMode response targeted stale tool_call_id {tool_call_id}; pending tool_call_id is {}.",
                pending.tool_call_id
            ));
            return ClaudeAnswered::Settled(Ok(true));
        }

        let normalized_feedback = feedback
            .clone()
            .and_then(|value| normalize_nonempty(&value))
            .or_else(|| normalize_nonempty(&message))
            .unwrap_or_else(|| "Plan rejected by user.".to_string());
        let payload = exit_plan_mode_control_response_payload(
            &pending.request_id,
            decision,
            pending.input.clone(),
            &normalized_feedback,
        );
        if let Err(err) = self.write_process_json_line(&payload).await {
            self.fail_pending_exit_plan_mode(
                turn_id,
                &format!("Failed to send ExitPlanMode response to Claude: {err}"),
            )
            .await;
            self.complete_active_turn_with_outcome(
                turn_id,
                TurnOutcome::Failed {
                    summary: ClaudeStdoutSummary::default(),
                    error: format!("Failed to send ExitPlanMode response to Claude: {err}"),
                },
            )
            .await;
            return ClaudeAnswered::WriteFailed {
                error: format!("Failed to send ExitPlanMode response to Claude: {err}"),
                outcome_tx: None,
            };
        }

        let Some(_) = self
            .take_pending_exit_plan_mode(turn_id, &pending.request_id)
            .await
        else {
            return ClaudeAnswered::Settled(Ok(true));
        };

        let plan = exit_plan_mode_plan_info_from_arguments(&pending.input);
        self.emit_tool_execution_completed(
            &pending.tool_call_id,
            &pending.tool_name,
            true,
            serde_json::to_value(ToolExecutionResult::ExitPlanMode {
                decision,
                feedback,
                plan: plan.plan,
                plan_path: plan.plan_path,
            })
            .expect("serialize plan decision"),
            None,
        );
        self.emit_typing_status(true);
        ClaudeAnswered::Settled(Ok(true))
    }

    /// Runs `job` where it cannot interleave with the stdout reader's handling
    /// of a frame: on the reader of the live process, or here when no reader
    /// is live, with process starts held back until it finishes. Admission
    /// waits out a reserved start, whose reader is not reachable until its
    /// runtime is installed. A job is offered again only if it never started;
    /// one whose reader was torn down mid-run is reported abandoned.
    async fn run_turn_job<R, F, Fut>(self: &Arc<Self>, job: F) -> Result<R, ClaudeTurnJobAbandoned>
    where
        R: Send + 'static,
        F: Fn(Arc<ClaudeInner>) -> Fut + Clone + Send + 'static,
        Fut: std::future::Future<Output = R> + Send + 'static,
    {
        loop {
            let (reply, result) = oneshot::channel();
            let (started, mut started_rx) = oneshot::channel();
            let queued = job.clone();
            let offer: ClaudeTurnJob = Box::new(move |inner| {
                Box::pin(async move {
                    let _ = started.send(());
                    let _ = reply.send(queued(inner).await);
                })
            });
            let on_caller = self
                .state
                .with_after(ClaudeHold::SpawnsReserved, move |state, inner| {
                    if let Some(runtime) = state.runtime.as_ref()
                        && runtime.turn_jobs.send(offer).is_ok()
                    {
                        return None;
                    }
                    state.caller_turn_jobs += 1;
                    Some(ClaudeCallerTurnJob {
                        state: inner.state.clone(),
                    })
                })
                .await;
            if let Some(admission) = on_caller {
                let value = job(Arc::clone(self)).await;
                drop(admission);
                return Ok(value);
            }
            if let Ok(value) = result.await {
                return Ok(value);
            }
            if started_rx.try_recv().is_ok() {
                return Err(ClaudeTurnJobAbandoned);
            }
        }
    }

    /// Runs one state transition where it cannot interleave with the stdout
    /// reader's handling of a frame. The reader enqueues it synchronously when
    /// it takes the job, so the job has no await at which a teardown could
    /// leave it half-applied; one dropped untaken is offered again.
    async fn run_turn_transition<R, F>(self: &Arc<Self>, transition: F) -> R
    where
        R: Send + 'static,
        F: FnOnce(&mut ClaudeState, &Arc<ClaudeInner>) -> R + Clone + Send + 'static,
    {
        loop {
            let (reply, result) = oneshot::channel();
            let queued = transition.clone();
            let offer: ClaudeTurnJob = Box::new(move |inner| {
                inner.state.apply(move |state, inner| {
                    if reply.is_closed() {
                        return;
                    }
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        queued(state, inner)
                    }));
                    let _ = reply.send(outcome);
                });
                Box::pin(std::future::ready(()))
            });
            let here = transition.clone();
            let on_caller = self
                .state
                .with_after(ClaudeHold::SpawnsReserved, move |state, inner| {
                    if let Some(runtime) = state.runtime.as_ref()
                        && runtime.turn_jobs.send(offer).is_ok()
                    {
                        return None;
                    }
                    Some(here(state, inner))
                })
                .await;
            if let Some(value) = on_caller {
                return value;
            }
            match result.await {
                Ok(Ok(value)) => return value,
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(_) => {}
            }
        }
    }

    async fn take_pending_ask_user_question(
        &self,
        turn_id: u64,
        request_id: &str,
    ) -> Option<PendingAskUserQuestionControl> {
        let request_id = request_id.to_owned();
        self.state
            .with(move |state| {
                let active = state.active_turn.as_mut()?;
                if active.id != turn_id {
                    return None;
                }
                if active
                    .pending_ask_user_question
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    active.pending_ask_user_question.take()
                } else {
                    None
                }
            })
            .await
    }

    async fn take_pending_exit_plan_mode(
        &self,
        turn_id: u64,
        request_id: &str,
    ) -> Option<PendingExitPlanModeControl> {
        let request_id = request_id.to_owned();
        self.state
            .with(move |state| {
                let active = state.active_turn.as_mut()?;
                if active.id != turn_id {
                    return None;
                }
                if active
                    .pending_exit_plan_mode
                    .as_ref()
                    .is_some_and(|pending| pending.request_id == request_id)
                {
                    active.pending_exit_plan_mode.take()
                } else {
                    None
                }
            })
            .await
    }

    async fn fail_pending_ask_user_question(&self, turn_id: u64, message: &str) -> bool {
        let message = message.to_owned();
        self.state
            .with_inner(move |state, inner| {
                let Some(active) = state.active_turn.as_mut() else {
                    return false;
                };
                if active.id != turn_id {
                    return false;
                }
                let Some(pending) = active.pending_ask_user_question.take() else {
                    return false;
                };
                inner.emit_ask_user_question_failed(&pending, &message);
                true
            })
            .await
    }

    fn emit_ask_user_question_failed(
        &self,
        pending: &PendingAskUserQuestionControl,
        message: &str,
    ) {
        self.emit_tool_execution_completed(
            &pending.tool_call_id,
            &pending.tool_name,
            false,
            json!({
                "kind": "Error",
                "short_message": "AskUserQuestion failed",
                "detailed_message": message,
            }),
            Some(message.to_owned()),
        );
    }

    async fn fail_pending_exit_plan_mode(&self, turn_id: u64, message: &str) -> bool {
        let message = message.to_owned();
        self.state
            .with_inner(move |state, inner| {
                let Some(active) = state.active_turn.as_mut() else {
                    return false;
                };
                if active.id != turn_id {
                    return false;
                }
                let Some(pending) = active.pending_exit_plan_mode.take() else {
                    return false;
                };
                inner.emit_exit_plan_mode_failed(&pending, &message);
                true
            })
            .await
    }

    fn emit_exit_plan_mode_failed(&self, pending: &PendingExitPlanModeControl, message: &str) {
        self.emit_tool_execution_completed(
            &pending.tool_call_id,
            &pending.tool_name,
            false,
            json!({
                "kind": "Error",
                "short_message": "ExitPlanMode failed",
                "detailed_message": message,
            }),
            Some(message.to_owned()),
        );
    }

    async fn ensure_process_ready(self: &Arc<Self>) -> Result<(), String> {
        self.prepare_process().await.map_err(String::from)
    }

    async fn prepare_process(self: &Arc<Self>) -> Result<(), BackendDiscoveryError> {
        let reserved = self
            .state
            .with_after(ClaudeHold::CallerTurnJobs, |state, inner| {
                if state.runtime.is_some() {
                    return Ok(None);
                }
                // A turn reserved just before shutdown must not respawn the CLI
                // process after `shutdown_process` has killed it.
                if state.closing {
                    return Err("Claude backend is shutting down".to_string());
                }
                state.process_generation = state.process_generation.saturating_add(1);
                let process_generation = state.process_generation;
                state.compact_command_advertised = None;
                state.provider_version = state.installed_provider_version.clone();
                state
                    .compaction_capability
                    .send_replace(BackendCompactionCapability::unknown(
                        BackendCompactionUnknownReason::ProcessNotInitialized,
                        None,
                        BackendCompactionCapabilityEvidence::None,
                    ));
                state.native_models = None;
                state.native_tool_catalog = None;
                let config = ClaudeProcessSpawnConfig {
                    program: state.program.clone(),
                    workspace_root: state.workspace_root.clone(),
                    workspace_roots: state.workspace_roots.clone(),
                    session_id: if state.ephemeral {
                        None
                    } else {
                        state.session_id.clone()
                    },
                    fork_from_session_id: if state.ephemeral {
                        None
                    } else {
                        state.fork_from_session_id.clone()
                    },
                    ephemeral: state.ephemeral,
                    model: state.model.clone(),
                    effort: state.effort,
                    fast_mode: state.fast_mode,
                    permission_mode: state.permission_mode.clone(),
                    startup_mcp_config_json: state.startup_mcp_config_json.clone(),
                    steering_content: state.steering_content.clone(),
                    agent_identity: state.agent_identity.clone(),
                    tools_disabled: state.tools_disabled,
                    excluded_tool_categories: state.excluded_tool_categories.clone(),
                    // Rebuilt from session state on every process start, so a
                    // respawn after a crash or a post-turn restart points at the
                    // root this session already materialized.
                    skill_plugin_root: state
                        .skill_plugin
                        .as_ref()
                        .map(|plugin| plugin.root().to_string_lossy().into_owned()),
                };
                let requires_resume_bootstrap = config.fork_from_session_id.is_some()
                    || (config.session_id.is_some() && state.resume_bootstrap_required);
                if requires_resume_bootstrap {
                    state.resume_bootstrap = Some(ClaudeResumeBootstrap {
                        generation: process_generation,
                        completions: Vec::new(),
                        quarantined_frames: 0,
                    });
                    tracing::info!(
                        process_generation,
                        fork = config.fork_from_session_id.is_some(),
                        "quarantining Claude CLI resume bootstrap until the first turn's init"
                    );
                } else {
                    state.resume_bootstrap = None;
                }
                state.spawns_reserved += 1;
                let reservation = ClaudeSpawnReservation {
                    state: Some(inner.state.clone()),
                };
                Ok(Some((config, process_generation, reservation)))
            })
            .await?;
        let Some((config, process_generation, reservation)) = reserved else {
            return Ok(());
        };

        // Re-armed per process: each process emits its own `init` frame, and a
        // respawn must be checked against its own rather than inheriting the
        // previous one's verdict.
        self.reset_skill_readiness().await;
        let startup_mcp_config = config
            .startup_mcp_config_json
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()
            .map_err(|_| "Invalid Claude startup MCP configuration".to_owned())?;
        let startup_mcp_servers = match startup_mcp_config.as_ref() {
            Some(config) => config
                .get("mcpServers")
                .and_then(Value::as_object)
                .ok_or_else(|| "Claude startup MCP configuration omitted servers".to_owned())?
                .clone(),
            None => serde_json::Map::new(),
        };
        let startup_mcp_names = startup_mcp_servers.keys().cloned().collect::<HashSet<_>>();
        let spawned = tokio::select! {
            biased;
            _ = self.process_start_cancellation.cancelled() => {
                tracing::info!(process_generation, "Claude pending process start cancelled");
                Err("Claude backend is shutting down".to_owned())
            }
            result = self.spawn_process(config, process_generation) => result,
        };
        let runtime = match spawned {
            Ok(runtime) => runtime,
            Err(error) => {
                drop(reservation);
                self.fail_resume_bootstrap(process_generation, &error).await;
                return Err(error.into());
            }
        };
        let admission = self
            .state
            .with(move |state| {
                reservation.release(state);
                if state.closing {
                    return ClaudeProcessAdmission::Closed(runtime);
                }
                if state.runtime.is_some() {
                    return ClaudeProcessAdmission::Displaced(runtime);
                }
                state.runtime = Some(runtime);
                ClaudeProcessAdmission::Installed
            })
            .await;
        match admission {
            ClaudeProcessAdmission::Installed => {}
            ClaudeProcessAdmission::Displaced(runtime) => {
                runtime.kill().await;
                return Ok(());
            }
            ClaudeProcessAdmission::Closed(runtime) => {
                tracing::info!(
                    process_generation,
                    "Claude late process installation rejected"
                );
                runtime.kill().await;
                return Err("Claude backend is shutting down".to_owned().into());
            }
        }
        match tokio::time::timeout(CLAUDE_INITIALIZE_TIMEOUT, self.send_initialize_request()).await
        {
            Ok(Ok(response)) => {
                let models = response
                    .get("models")
                    .ok_or_else(|| "Claude initialization omitted models".to_owned())
                    .and_then(|models| {
                        serde_json::from_value::<Vec<ClaudeModelMetadata>>(models.clone())
                            .map_err(|error| format!("Invalid Claude model catalog: {error}"))
                    });
                match models {
                    Ok(models) if !models.is_empty() => {
                        tracing::info!(
                            model_count = models.len(),
                            "Discovered Claude native models"
                        );
                        self.state
                            .with(move |state| state.native_models = Some(models))
                            .await;
                    }
                    Ok(_) => {
                        self.shutdown_process().await;
                        return Err(BackendDiscoveryError::no_models(
                            "Claude reported no selectable models".to_owned(),
                        ));
                    }
                    Err(error) => {
                        self.shutdown_process().await;
                        return Err(error.into());
                    }
                }
                self.configure_capacity_from_initialize(&response).await;
                self.schedule_capacity_refresh().await;
                let mcp_ready = if !startup_mcp_names.is_empty() {
                    self.await_startup_mcp_ready(&startup_mcp_names, process_generation)
                        .await
                } else {
                    Ok(())
                };
                if let Err(error) = mcp_ready {
                    self.shutdown_process().await;
                    return Err(error.into());
                }
            }
            Ok(Err(err)) => {
                self.shutdown_process().await;
                return Err(err.into());
            }
            Err(_) => {
                self.shutdown_process().await;
                return Err("Timed out initializing Claude CLI control protocol"
                    .to_string()
                    .into());
            }
        }

        Ok(())
    }

    async fn await_startup_mcp_ready(
        self: &Arc<Self>,
        expected_names: &HashSet<String>,
        process_generation: u64,
    ) -> Result<(), String> {
        let required_names = expected_names
            .iter()
            .filter(|name| claude_startup_mcp_is_required(name))
            .cloned()
            .collect::<HashSet<_>>();
        let deadline = tokio::time::Instant::now() + CLAUDE_INITIALIZE_TIMEOUT;
        loop {
            let response = self
                .send_control_request_with_timeout("mcp_status", CLAUDE_INITIALIZE_TIMEOUT)
                .await?;
            let servers = response
                .get("mcpServers")
                .and_then(Value::as_array)
                .ok_or_else(|| "Claude MCP status omitted mcpServers".to_owned())?;
            let observed = servers
                .iter()
                .map(|server| {
                    (
                        server
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("<missing>"),
                        server
                            .get("status")
                            .and_then(Value::as_str)
                            .unwrap_or("<missing>"),
                    )
                })
                .collect::<Vec<_>>();
            tracing::info!(
                expected_names = ?expected_names,
                required_names = ?required_names,
                observed = ?observed,
                "Claude startup MCP readiness observation"
            );
            let configured = servers
                .iter()
                .filter(|server| {
                    server
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| expected_names.contains(name))
                })
                .collect::<Vec<_>>();
            let required = configured
                .iter()
                .copied()
                .filter(|server| {
                    server
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| required_names.contains(name))
                })
                .collect::<Vec<_>>();
            if required.len() == required_names.len()
                && required.iter().all(|server| {
                    server
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status.eq_ignore_ascii_case("connected"))
                })
            {
                // Startup waits only on Tyde's own servers, so the others are
                // whatever they happen to be at this instant — and for a stdio
                // server with an interpreter to boot, that is reliably "still
                // connecting" while Tyde's loopback HTTP servers are already up.
                // Reporting that as a verdict is what made this warning fire on
                // servers that went on to work for the whole session, so only a
                // terminal status is reported here and anything still connecting
                // is handed to a watcher that looks again.
                let mut connecting = HashSet::new();
                for server in configured {
                    let Some(name) = server.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if required_names.contains(name) {
                        continue;
                    }
                    match claude_startup_mcp_verdict(server) {
                        ClaudeStartupMcpVerdict::Connected => {}
                        ClaudeStartupMcpVerdict::Connecting => {
                            connecting.insert(name.to_owned());
                        }
                        ClaudeStartupMcpVerdict::Unusable(report) => {
                            self.emitter.warning_message(&report);
                        }
                    }
                }
                if !connecting.is_empty() {
                    self.watch_connecting_startup_mcp(connecting, process_generation, deadline);
                }
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "Timed out waiting for Claude MCP servers to connect: {response}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Keeps looking at the servers that were still connecting when startup
    /// stopped waiting, and reports one only once it has actually settled.
    ///
    /// Runs detached because the alternative is blocking the user's first turn
    /// on someone else's MCP server: the whole reason startup gates on Tyde's
    /// own servers is that a third-party one may take seconds, and waiting for
    /// it here would trade a false warning for a slow session. Bounded by the
    /// same deadline the gate used, so a server that never settles is reported
    /// once rather than polled forever.
    fn watch_connecting_startup_mcp(
        self: &Arc<Self>,
        mut connecting: HashSet<String>,
        process_generation: u64,
        deadline: tokio::time::Instant,
    ) {
        let this = Arc::clone(self);
        crate::backend::subprocess::spawn(async move {
            loop {
                tokio::time::sleep(CLAUDE_MCP_RECHECK_INTERVAL).await;
                // A restart replaces every server this watcher was asked about,
                // and the new process runs its own gate. Without this the old
                // watcher reports against a process that no longer exists.
                if this.state.with(|state| state.process_generation).await != process_generation {
                    return;
                }
                let expired = tokio::time::Instant::now() >= deadline;
                let Ok(response) = this
                    .send_control_request_with_timeout("mcp_status", CLAUDE_INITIALIZE_TIMEOUT)
                    .await
                else {
                    // The process is gone or not answering. Startup already
                    // succeeded, so this is not the place to report that.
                    return;
                };
                let servers = response
                    .get("mcpServers")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                for server in servers {
                    let Some(name) = server.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if !connecting.contains(name) {
                        continue;
                    }
                    match claude_startup_mcp_verdict(server) {
                        ClaudeStartupMcpVerdict::Connected => {
                            connecting.remove(name);
                        }
                        ClaudeStartupMcpVerdict::Unusable(report) => {
                            connecting.remove(name);
                            this.emitter.warning_message(&report);
                        }
                        ClaudeStartupMcpVerdict::Connecting => {}
                    }
                }
                if connecting.is_empty() {
                    return;
                }
                if expired {
                    for name in &connecting {
                        // Deliberately says only what was observed. Whether the
                        // CLI connects it a second later is not knowable here,
                        // and claiming it was dropped is the false report this
                        // change removes.
                        this.emitter.warning_message(&format!(
                            "MCP server '{name}' has not become available after {}s.",
                            CLAUDE_INITIALIZE_TIMEOUT.as_secs()
                        ));
                    }
                    return;
                }
            }
        });
    }

    async fn quarantine_resume_bootstrap_frame(
        &self,
        process_generation: u64,
        value: &Value,
    ) -> bool {
        let init = value.get("type").and_then(Value::as_str) == Some("system")
            && value.get("subtype").and_then(Value::as_str) == Some("init");
        let completions = self
            .state
            .with(move |state| {
                let Some(bootstrap) = state.resume_bootstrap.as_mut() else {
                    return Err(false);
                };
                if bootstrap.generation != process_generation {
                    return Err(false);
                }
                bootstrap.quarantined_frames = bootstrap.quarantined_frames.saturating_add(1);
                // The first prompt produces system/init. Past that boundary a
                // terminal result belongs to the live turn, even on cancellation.
                if init {
                    let bootstrap = state
                        .resume_bootstrap
                        .take()
                        .expect("matching Claude resume bootstrap disappeared");
                    Ok(Some((bootstrap.completions, bootstrap.quarantined_frames)))
                } else {
                    Ok(None)
                }
            })
            .await;
        let completions = match completions {
            Ok(completions) => completions,
            Err(quarantined) => return quarantined,
        };
        if let Some((completions, quarantined_frames)) = completions {
            tracing::info!(
                process_generation,
                quarantined_frames,
                "Claude CLI resume bootstrap reached the next turn boundary"
            );
            for completion in completions {
                let _ = completion.send(Ok(()));
            }
            false
        } else {
            tracing::debug!(
                process_generation,
                frame_type = value
                    .get("type")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
                frame_subtype = value
                    .get("subtype")
                    .and_then(|value| value.as_str())
                    .unwrap_or(""),
                "quarantined Claude CLI resume bootstrap frame"
            );
            true
        }
    }

    async fn fail_resume_bootstrap(&self, process_generation: u64, error: &str) {
        let completions = self
            .state
            .with(move |state| {
                if state
                    .resume_bootstrap
                    .as_ref()
                    .is_some_and(|bootstrap| bootstrap.generation == process_generation)
                {
                    state
                        .resume_bootstrap
                        .take()
                        .map(|bootstrap| bootstrap.completions)
                } else {
                    None
                }
            })
            .await;
        if let Some(completions) = completions {
            tracing::warn!(process_generation, error, "Claude resume bootstrap failed");
            for completion in completions {
                let _ = completion.send(Err(error.to_string()));
            }
        }
    }

    async fn record_initialize_slash_commands(&self, response: &Value) {
        let Some(commands) = claude_initialize_slash_commands(response) else {
            return;
        };
        self.state
            .with_inner(move |state, inner| {
                state.initialize_slash_commands = Some(commands);
                inner.publish_slash_commands(state);
            })
            .await;
    }

    async fn record_init_slash_commands(&self, update: ClaudeInitSlashCommands) {
        self.state
            .with_inner(move |state, inner| {
                state.init_slash_commands = Some(update);
                inner.publish_slash_commands(state);
            })
            .await;
    }

    async fn record_native_tool_catalog(
        &self,
        process_generation: u64,
        value: &Value,
    ) -> Result<(), String> {
        if extract_parent_tool_use_id(value).is_some() {
            return Ok(());
        }
        let reported = claude_init_frame_native_tool_catalog(value);
        let restricted_frame = matches!(
            value.get("type").and_then(Value::as_str),
            Some("assistant" | "stream_event" | "event" | "result" | "control_request")
        );
        self.state
            .with(move |state| {
                if state.process_generation != process_generation || state.closing {
                    return Ok(());
                }
                let verification_required = !state.excluded_tool_categories.is_empty();
                let Some(reported) = reported else {
                    if state.native_tool_catalog.is_none()
                        && state.resume_bootstrap.is_none()
                        && verification_required
                        && restricted_frame
                    {
                        return Err(
                            "Claude began a restricted turn without confirming its native tool catalog"
                                .to_owned(),
                        );
                    }
                    return Ok(());
                };
                state.native_tool_catalog = None;
                let catalog = match reported {
                    Ok(catalog) => catalog,
                    Err(error) if verification_required => return Err(error),
                    Err(error) => {
                        tracing::warn!(
                            process_generation,
                            error,
                            "Claude optional native tool catalog unavailable"
                        );
                        return Ok(());
                    }
                };
                if state
                    .session_id
                    .as_ref()
                    .is_some_and(|session_id| session_id != &catalog.session_id.0)
                {
                    let error = "Claude native tool catalog belongs to a different provider session";
                    if verification_required {
                        return Err(error.to_owned());
                    }
                    tracing::warn!(
                        process_generation,
                        error,
                        "Claude optional native tool catalog unavailable"
                    );
                    return Ok(());
                }
                for tool in &catalog.tools {
                    if let NativeToolKind::Controlled { category } = tool.kind
                        && state.excluded_tool_categories.contains(&category)
                    {
                        return Err("Claude advertised an excluded native tool category".to_owned());
                    }
                }
                tracing::info!(
                    process_generation,
                    tool_count = catalog.tools.len(),
                    unknown_tool_count = catalog
                        .tools
                        .iter()
                        .filter(|tool| tool.kind == NativeToolKind::Unknown)
                        .count(),
                    "Observed Claude provider-native tool catalog"
                );
                state.native_tool_catalog = Some(catalog);
                Ok(())
            })
            .await
    }

    /// Advertise the effective set once the `init` frame has arrived: it is
    /// the only source that says which commands are terminal-bound, and
    /// publishing before it would briefly offer commands the session cannot
    /// run. Descriptions come from the `initialize` response when it had any.
    fn publish_slash_commands(&self, state: &mut ClaudeState) {
        let Some(init) = state.init_slash_commands.as_ref() else {
            return;
        };
        let mut commands = match (&state.initialize_slash_commands, &init.names) {
            (Some(described), _) => described.clone(),
            (None, Some(names)) => names
                .iter()
                .map(|name| SlashCommand {
                    name: name.clone(),
                    description: None,
                    input_hint: None,
                })
                .collect(),
            (None, None) => return,
        };
        commands.retain(|command| !init.terminal.contains(&command.name));
        let catalog = SlashCommandCatalog { commands };
        if state.slash_commands.as_ref() == Some(&catalog) {
            return;
        }
        state.slash_commands = Some(catalog.clone());
        self.emitter.slash_commands(catalog);
    }

    async fn configure_capacity_from_initialize(&self, response: &Value) {
        self.record_initialize_slash_commands(response).await;
        let access = claude_capacity_access_from_initialize(response);
        let compact_command_advertised =
            response
                .get("commands")
                .and_then(Value::as_array)
                .map(|commands| {
                    commands.iter().any(|command| {
                        command
                            .as_str()
                            .or_else(|| command.get("name").and_then(Value::as_str))
                            .is_some_and(|name| name.trim_start_matches('/') == "compact")
                    })
                });
        let reported_version = response
            .get("claudeCodeVersion")
            .or_else(|| response.get("version"))
            .and_then(Value::as_str)
            .and_then(normalize_nonempty);
        let emitter = self
            .state
            .with(move |state| {
                state.capacity_access = access;
                state.compact_command_advertised = compact_command_advertised;
                if state.provider_version.is_none() {
                    state.provider_version = reported_version;
                }
                if state.provider_version.is_some() {
                    state.installed_provider_version = state.provider_version.clone();
                }
                state
                    .compaction_capability
                    .send_replace(claude_compaction_capability(
                        state.compact_command_advertised,
                        state.provider_version.as_deref(),
                    ));
                state.subagent_emitter.clone()
            })
            .await;
        let Some(emitter) = emitter else {
            return;
        };
        let capacity = match access {
            ClaudeCapacityAccess::ApiKey => Some(protocol::BackendCapacityState::Unsupported {
                reason: protocol::CapacityUnsupportedReason::AccountTypeNotReported,
            }),
            ClaudeCapacityAccess::ExternalProvider => {
                Some(protocol::BackendCapacityState::Unsupported {
                    reason: protocol::CapacityUnsupportedReason::ExternalProvider,
                })
            }
            ClaudeCapacityAccess::Unknown
            | ClaudeCapacityAccess::Subscription
            | ClaudeCapacityAccess::SetupToken => None,
        };
        if let Some(capacity) = capacity {
            emitter.on_backend_capacity(protocol::BackendKind::Claude, capacity);
        }
    }

    async fn observe_process_metadata(&self, value: &Value) {
        if value.get("type").and_then(Value::as_str) != Some("system")
            || value.get("subtype").and_then(Value::as_str) != Some("init")
        {
            return;
        }
        let version = value
            .get("claude_code_version")
            .or_else(|| value.get("version"))
            .and_then(Value::as_str)
            .and_then(normalize_nonempty);
        if version.is_none() {
            return;
        }
        self.state
            .with(move |state| {
                state.installed_provider_version = version.clone();
                state.provider_version = version;
                state
                    .compaction_capability
                    .send_replace(claude_compaction_capability(
                        state.compact_command_advertised,
                        state.provider_version.as_deref(),
                    ));
            })
            .await;
    }

    async fn schedule_capacity_refresh(self: &Arc<Self>) {
        let this = Arc::clone(self);
        self.state
            .with(move |state| {
                if state.capacity_access != ClaudeCapacityAccess::Subscription
                    || state.capacity_refresh_in_flight
                {
                    return;
                }
                state.capacity_refresh_in_flight = true;
                // Spawned in the admitting transition, so a caller aborted
                // before its reply cannot leave the flag set with no refresh.
                crate::backend::subprocess::spawn(this.refresh_capacity());
            })
            .await;
    }

    async fn refresh_capacity(self: Arc<Self>) {
        let result = self.send_control_request("get_usage").await;
        let capacity = match result {
            Ok(response) => map_claude_control_usage(&response),
            Err(_) => Err(CapacityUnavailableReason::SourceUnreachable),
        };
        let capacity_known = capacity.is_ok();
        let (emitter, should_emit) = self
            .state
            .with(move |state| {
                state.capacity_refresh_in_flight = false;
                let should_emit = capacity_known || !state.capacity_report_emitted;
                if capacity_known {
                    state.authoritative_capacity_emitted = true;
                    state.capacity_report_emitted = true;
                }
                (state.subagent_emitter.clone(), should_emit)
            })
            .await;
        if should_emit && let Some(emitter) = emitter {
            let capacity = match capacity {
                Ok(report) => protocol::BackendCapacityState::Known { report },
                Err(reason) => protocol::BackendCapacityState::Unavailable { reason },
            };
            emitter.on_backend_capacity(protocol::BackendKind::Claude, capacity);
        }
    }

    async fn handle_passive_capacity(self: &Arc<Self>, frame: &Value) {
        let (emitter, should_forward) = self
            .state
            .with(|state| {
                let should_forward = !state.authoritative_capacity_emitted;
                if should_forward {
                    state.capacity_report_emitted = true;
                }
                (state.subagent_emitter.clone(), should_forward)
            })
            .await;
        if should_forward && let Some(emitter) = emitter {
            forward_passive_rate_limit_event(frame, emitter.as_ref());
        }
        self.schedule_capacity_refresh().await;
    }

    async fn spawn_process(
        self: &Arc<Self>,
        config: ClaudeProcessSpawnConfig,
        process_generation: u64,
    ) -> Result<ClaudeProcessRuntime, String> {
        let cli_args = build_claude_cli_args(&config)?;
        let program = config.program.clone().unwrap_or_else(claude_binary);
        let mut cmd = crate::backend::subprocess::command(program)?;
        for arg in &cli_args {
            cmd.arg(arg);
        }
        if let Some(model) = config.model.as_deref().and_then(normalize_nonempty) {
            cmd.env("ANTHROPIC_MODEL", &model);
            cmd.env("CLAUDE_CODE_AUTO_MODE_MODEL", &model);
            cmd.env("CLAUDE_CODE_BG_CLASSIFIER_MODEL", &model);
            cmd.env("CLAUDE_CODE_SUBAGENT_MODEL", &model);
            cmd.env("CLAUDE_CONTEXT_COLLAPSE_MODEL", &model);
            cmd.env("CLAUDE_CODE_NO_MODEL_FALLBACK", "1");
            eprintln!("TYDE CLAUDE EXPLICIT MODEL PIN model={model}");
        }
        cmd.current_dir(&config.workspace_root)
            .stdin(crate::backend::subprocess::ProcessStdio::Piped)
            .stdout(crate::backend::subprocess::ProcessStdio::Piped)
            .stderr(crate::backend::subprocess::ProcessStdio::Piped);
        let mut child = cmd
            .group_spawn()
            .await
            .map_err(|err| format!("Failed to start Claude CLI: {err}"))?;

        let stdin = child
            .take_stdin()
            .ok_or_else(|| "Failed to capture Claude stdin".to_string())?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| "Failed to capture Claude stdout".to_string())?;
        let stderr = child
            .take_stderr()
            .ok_or_else(|| "Failed to capture Claude stderr".to_string())?;

        let stdin = ClaudeStdinWriter::spawn(stdin);
        let (turn_jobs, turn_job_rx) = mpsc::unbounded_channel();
        self.activate_background_task_owner();
        let stdout_task = crate::backend::subprocess::spawn(read_claude_stdout_persistent(
            stdout,
            Arc::clone(self),
            stdin.clone(),
            turn_job_rx,
            process_generation,
        ));
        let stderr_task = crate::backend::subprocess::spawn(read_claude_stderr_persistent(
            stderr,
            Arc::clone(self),
        ));

        Ok(ClaudeProcessRuntime {
            generation: process_generation,
            stdin,
            child: Some(child),
            turn_jobs,
            stdout_task,
            stderr_task,
        })
    }

    async fn write_process_json_line(&self, value: &Value) -> Result<(), String> {
        let value = value.clone();
        self.state
            .with(move |state| {
                state
                    .runtime
                    .as_ref()
                    .map(|runtime| runtime.stdin.submit(&value))
                    .ok_or_else(|| "Claude CLI process is not running".to_string())
            })
            .await?
            .result()
            .await
    }

    async fn send_control_request(&self, subtype: &str) -> Result<Value, String> {
        self.send_control_request_with_timeout(subtype, CLAUDE_CONTROL_RESPONSE_TIMEOUT)
            .await
    }

    async fn send_control_request_with_timeout(
        &self,
        subtype: &str,
        timeout_duration: Duration,
    ) -> Result<Value, String> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": subtype,
            },
        });
        self.send_control_request_value(request_id, request, Some(timeout_duration))
            .await
    }

    async fn send_initialize_request(&self) -> Result<Value, String> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "initialize",
                // Without this the CLI answers every interrupt by also killing
                // the session's background agents and workflows.
                "perTaskStopAffordance": true,
            },
        });
        self.send_control_request_value(request_id, request, Some(CLAUDE_INITIALIZE_TIMEOUT))
            .await
    }

    async fn send_control_request_value(
        &self,
        request_id: String,
        value: Value,
        timeout_duration: Option<Duration>,
    ) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        let waiter_id = request_id.clone();
        let written = self
            .state
            .with(move |state| {
                let runtime = state
                    .runtime
                    .as_ref()
                    .ok_or_else(|| "Claude CLI process is not running".to_string())?;
                let written = runtime.stdin.submit(&value);
                let generation = runtime.generation;
                state.control_waiters.insert(
                    waiter_id,
                    ClaudeControlWaiter {
                        generation,
                        reply: ClaudeControlReply::Caller(tx),
                    },
                );
                Ok::<_, String>(written)
            })
            .await?;
        if let Err(err) = written.result().await {
            let waiter_id = request_id.clone();
            self.state
                .with(move |state| state.control_waiters.remove(&waiter_id))
                .await;
            return Err(err);
        }

        let received = match timeout_duration {
            Some(duration) => tokio::time::timeout(duration, rx).await.map_err(|_| ()),
            None => Ok(rx.await),
        };
        match received {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(format!(
                "Claude control request '{request_id}' was dropped before a response"
            )),
            Err(_) => {
                let waiter_id = request_id.clone();
                self.state
                    .with(move |state| state.control_waiters.remove(&waiter_id))
                    .await;
                Err(format!(
                    "Timed out waiting for Claude control response to '{request_id}'"
                ))
            }
        }
    }

    async fn active_turn_interrupted(&self, turn_id: u64) -> bool {
        self.state
            .with(move |state| {
                state
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active.id == turn_id && active.interrupt_requested)
            })
            .await
    }

    async fn complete_active_turn_with_outcome(&self, turn_id: u64, outcome: TurnOutcome) -> bool {
        let tx = self.take_active_turn_outcome_sender(turn_id).await;
        if let Some(tx) = tx {
            let _ = tx.send(outcome);
            true
        } else {
            false
        }
    }

    async fn take_active_turn_outcome_sender(
        &self,
        turn_id: u64,
    ) -> Option<oneshot::Sender<TurnOutcome>> {
        self.state
            .with(move |state| {
                let active = state.active_turn.as_mut()?;
                if active.id != turn_id {
                    return None;
                }
                active.outcome_tx.take()
            })
            .await
    }

    /// The identity to decide a skill gap against, taken now.
    async fn current_skill_failure_target(&self) -> SkillFailureTarget {
        self.state
            .with(|state| SkillFailureTarget {
                generation: state.skill_verification_generation,
                turn_id: state.active_turn.as_ref().map(|active| active.id),
            })
            .await
    }

    /// Commit a skill gap, or decline it.
    ///
    /// Every check and every mutation happens in one state transition — the
    /// same owner a cancel goes through. That makes the two linearize:
    /// whichever reaches it first wins, and the loser's revalidation fails
    /// rather than half-applying. A gap declines when the process has moved on,
    /// when verification is no longer pending, when a cancel already marked
    /// abandonment, when the active turn is not the exact one the gap was
    /// decided for, or when that turn has been interrupted.
    ///
    /// Declining emits nothing: a cancelled turn must not be reported as a
    /// missing skill, and a gap decided against a turn that is no longer running
    /// would name the wrong one.
    async fn commit_skill_failure(
        &self,
        target: &SkillFailureTarget,
        reason: &str,
    ) -> Option<CommittedSkillFailure> {
        let target_generation = target.generation;
        let target_turn_id = target.turn_id;
        let reason = reason.to_string();
        self.state
            .with_inner(move |state, inner| {
                if state.skill_verification_generation != target_generation {
                    tracing::debug!(
                        "Declining a Claude skill failure from generation {}; the session is on {}",
                        target_generation,
                        state.skill_verification_generation
                    );
                    return None;
                }
                if inner.skill_verification_abandoned.load(Ordering::Relaxed) {
                    tracing::debug!("Declining a Claude skill failure; the turn was cancelled first");
                    return None;
                }
                if !matches!(
                    *inner.skill_readiness.borrow(),
                    ClaudeSkillReadiness::Pending
                ) {
                    tracing::debug!("Declining a Claude skill failure; verification already settled");
                    return None;
                }

                let active_turn_id = state.active_turn.as_ref().map(|active| active.id);
                if active_turn_id != target_turn_id {
                    tracing::debug!(
                        "Declining a Claude skill failure decided for turn {:?}; turn {:?} is active",
                        target_turn_id,
                        active_turn_id
                    );
                    return None;
                }
                if state
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active.interrupt_requested)
                {
                    tracing::debug!("Declining a Claude skill failure; that turn was interrupted");
                    return None;
                }

                // Committed. Transition and disown the watchdog. The turn's outcome
                // sender is deliberately left alone: the turn is still the user's turn
                // and still completes on its own terms. A skill Tyde could not expose
                // does not make the model's answer void.
                inner
                    .skill_readiness
                    .send_replace(ClaudeSkillReadiness::Degraded(reason));
                let watchdog = state.skill_watchdog.take();
                Some(CommittedSkillFailure { watchdog })
            })
            .await
    }

    /// Report a skill gap decided against `target`, and let the session run on.
    ///
    /// The `init` frame arrives at the head of the CLI's response to the first
    /// user message, so by the time this runs the first provider request is
    /// already in flight — that race is unavoidable without a pre-start skill
    /// inventory the CLI does not expose (see `verify_plugin_inventory`). An
    /// earlier revision resolved it by suppressing the model's output, failing
    /// the turn and killing the process. That traded one missing skill for the
    /// whole session, and did it most often for the most harmless cause: Claude
    /// dropping a plugin skill whose name collided with one the user already
    /// had, where the capability is in fact still there under its own name.
    ///
    /// So the gap is now a notice. It is emitted once, it names the skill, and
    /// the session keeps every other skill, its turn, and its process.
    ///
    /// `abort_watchdog` is false when the caller *is* the watchdog: aborting its
    /// own handle would cancel it at the next await, which is how an earlier
    /// revision lost the settle.
    async fn report_skill_gap(
        &self,
        target: &SkillFailureTarget,
        message: &str,
        abort_watchdog: bool,
    ) {
        let Some(committed) = self.commit_skill_failure(target, message).await else {
            return;
        };
        tracing::warn!("{message}");
        // A notice, not a `backend_error`: an error card reads as "this turn
        // failed", and this turn did not.
        self.emitter.subprocess_stderr(message);
        if let Some(handle) = committed.watchdog
            && abort_watchdog
        {
            handle.abort();
        }
    }

    /// Record the CLI's `init` frame against what Tyde materialized.
    ///
    /// The frame is produced locally before any provider request, so this costs
    /// nothing. A missing skill means the CLI dropped it — most likely a
    /// collision with a user-owned skill of the same name, which the CLI
    /// resolves in the user's favour and logs only at debug level. Tyde says so
    /// out loud, because the alternative is a session that believes it has a
    /// skill it does not have.
    async fn record_skill_init_frame(&self, reported: Result<Option<Vec<String>>, String>) {
        let expected = self.state.with(|state| state.expected_skills.clone()).await;
        if expected.is_empty() {
            return;
        }
        if *self.skill_readiness.borrow() != ClaudeSkillReadiness::Pending {
            // Already settled for this process; a later frame does not re-open it.
            return;
        }
        let verdict = match reported {
            Ok(reported) => verify_init_frame(&expected, reported.as_deref()),
            Err(message) => InitFrameVerdict::Degraded(message),
        };
        match verdict {
            InitFrameVerdict::Verified => {
                tracing::debug!(
                    "Claude reported all {} Tyde skill(s) in its init frame",
                    expected.len()
                );
                self.skill_readiness
                    .send_replace(ClaudeSkillReadiness::Ready);
                self.cancel_skill_watchdog().await;
            }
            InitFrameVerdict::Degraded(message) => {
                // The transition is left to `commit_skill_failure`. Setting it
                // here would both pre-empt the atomic check and guarantee the
                // commit declines, since it requires readiness to still be
                // `Pending` — the very condition a cancel races it for.
                let target = self.current_skill_failure_target().await;
                self.report_skill_gap(&target, &message, true).await;
            }
        }
    }

    /// Is this session still waiting to learn whether it has its skills?
    ///
    /// While true, the stdout reader holds model output back so the notice for
    /// a skill that did not arrive lands ahead of the output it is about.
    fn skills_awaiting_verification(&self) -> bool {
        if !matches!(
            *self.skill_readiness.borrow(),
            ClaudeSkillReadiness::Pending
        ) {
            return false;
        }
        // A cancelled turn leaves readiness pending but nothing to act on: no
        // hold-back, no terminal failure, no watchdog. Checked here rather than
        // at each call site so no pending path can be added later that forgets.
        !self.skill_verification_abandoned.load(Ordering::Relaxed)
    }

    /// Bound the wait for an `init` frame once a prompt has gone out.
    ///
    /// The CLI reports its skills at the head of its response, so a prompt that
    /// produces no `init` frame at all — an older CLI, a changed frame shape —
    /// would otherwise leave the session holding its output forever. This turns
    /// that into a visible failure on the same timeout the handshake uses.
    async fn watch_for_skill_verification(self: &Arc<Self>) {
        // Everything in one transition. The previous version spawned a task to
        // read the generation and register the handle, which left a window: a
        // cancel landing inside it found no handle to abort and then the
        // spawned task read the *post-cancel* generation, so both guards
        // passed and the timer fired on a cancelled turn.
        self.state
            .with_inner(|state, inner| {
                if !matches!(
                    *inner.skill_readiness.borrow(),
                    ClaudeSkillReadiness::Pending
                ) || inner.skill_verification_abandoned.load(Ordering::Relaxed)
                {
                    return;
                }
                // The identity this timer is for, captured in the same
                // transition that arms it. Revalidated by
                // `commit_skill_failure` when it fires, so a timer that
                // outlives its process or its turn declines instead of
                // settling something it was never about.
                let target = SkillFailureTarget {
                    generation: state.skill_verification_generation,
                    turn_id: state.active_turn.as_ref().map(|active| active.id),
                };
                let inner = Arc::clone(inner);
                let handle = crate::backend::subprocess::spawn(async move {
                    tokio::time::sleep(CLAUDE_SKILL_VERIFICATION_TIMEOUT).await;
                    // `abort_watchdog: false` — this task owns the handle it
                    // would be aborting, and cancelling itself would drop the
                    // settle.
                    inner
                        .report_skill_gap(
                            &target,
                            "Claude did not report which skills it loaded within the startup timeout.",
                            false,
                        )
                        .await;
                });
                if let Some(previous) = state.skill_watchdog.replace(handle) {
                    previous.abort();
                }
            })
            .await;
    }

    /// Stop the verification watchdog, if one is armed.
    async fn cancel_skill_watchdog(&self) {
        let handle = self.state.with(|state| state.skill_watchdog.take()).await;
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// Forget a pending verification because the turn was cancelled.
    ///
    /// A cancelled turn is not a skill failure, and reporting one would blame
    /// the skills for something the user did. The watchdog is stopped, the
    /// generation is bumped so any in-flight timer is inert, and readiness is
    /// left `Pending` for whichever process starts next.
    /// Abandon verification because *this* turn was cancelled.
    ///
    /// Only ever acts when there is an active turn that has actually been
    /// interrupted. Marking abandonment with no such turn would suppress the
    /// terminal paths for a session nobody cancelled — a silent way to lose a
    /// real skill failure. Returns whether it marked, so the caller can retire
    /// the process that will now never report.
    async fn abandon_skill_verification_for_cancelled_turn(&self) -> bool {
        if !self.active_turn_is_interrupted().await {
            return false;
        }
        if !self.skills_awaiting_verification() {
            // Nothing pending to abandon; a cancel does not need to suppress
            // anything, and marking would outlive this turn for no reason.
            return false;
        }
        // Mark first, so a watchdog firing between the mark and the abort sees
        // it and returns instead of failing the session.
        self.skill_verification_abandoned
            .store(true, Ordering::Relaxed);
        self.state
            .with(|state| {
                state.skill_verification_generation =
                    state.skill_verification_generation.wrapping_add(1);
            })
            .await;
        self.cancel_skill_watchdog().await;
        true
    }

    /// Was the turn currently in flight interrupted by the user?
    async fn active_turn_is_interrupted(&self) -> bool {
        self.state
            .with(|state| {
                state
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active.interrupt_requested)
            })
            .await
    }

    /// Arm skill verification for a session that materialized `expected`.
    ///
    /// This is the **only** place a session's expected set and its initial
    /// readiness are established, so a test that arms a session takes exactly
    /// the path production does. Setting the two independently — a struct field
    /// here, a channel value there — is what let production and the tests drift
    /// into different states.
    async fn arm_skill_verification(&self, expected: Vec<String>) {
        self.skill_verification_abandoned
            .store(false, Ordering::Relaxed);
        let required = self
            .state
            .with(move |state| {
                state.expected_skills = expected;
                !state.expected_skills.is_empty()
            })
            .await;
        self.skill_readiness.send_replace(if required {
            ClaudeSkillReadiness::Pending
        } else {
            ClaudeSkillReadiness::NotRequired
        });
    }

    /// Re-arm verification for a process that is about to start.
    async fn reset_skill_readiness(&self) {
        // A new process may report, so a cancel on the previous one stops
        // suppressing.
        self.skill_verification_abandoned
            .store(false, Ordering::Relaxed);
        self.cancel_skill_watchdog().await;
        let required = self
            .state
            .with(|state| {
                // A new process gets a new generation, so any watchdog still
                // sleeping for the old one can no longer act.
                state.skill_verification_generation =
                    state.skill_verification_generation.wrapping_add(1);
                !state.expected_skills.is_empty()
            })
            .await;
        if required {
            self.skill_readiness
                .send_replace(ClaudeSkillReadiness::Pending);
        }
    }

    /// Retire the CLI process if it predates a launch-setting change.
    ///
    /// Called only where no turn is running on the process: after a turn
    /// clears, on an idle settings change, and when a newly admitted turn is
    /// about to pick its process. A turn can be admitted the moment the prior
    /// one clears, so the process is taken out of its slot before it is killed
    /// and its readers are aborted first: its exit handling would otherwise
    /// treat the newly admitted turn, and any replacement runtime, as its own.
    async fn retire_stale_process(&self) {
        let runtime = self
            .state
            .with(|state| {
                let stale = state.stale_process_generation?;
                if !state
                    .runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.generation <= stale)
                {
                    return None;
                }
                state.runtime.take()
            })
            .await;
        let Some(runtime) = runtime else {
            return;
        };
        runtime.abort_readers();
        self.fail_resume_bootstrap(
            runtime.generation,
            "Claude process restarted for new session settings before its resume bootstrap reached a terminal result",
        )
        .await;
        self.drain_background_tasks();
        runtime.kill().await;
    }

    /// Ready the process a newly admitted turn will write to, replacing one
    /// launched with settings that have since changed.
    async fn ensure_current_process_ready(self: &Arc<Self>) -> Result<(), String> {
        self.retire_stale_process().await;
        self.ensure_process_ready().await
    }

    async fn shutdown_process(&self) {
        let resume_bootstrap_generation = self
            .state
            .with(|state| {
                state.native_tool_catalog = None;
                state
                    .resume_bootstrap
                    .as_ref()
                    .map(|bootstrap| bootstrap.generation)
            })
            .await;
        if let Some(process_generation) = resume_bootstrap_generation {
            self.fail_resume_bootstrap(
                process_generation,
                "Claude process shut down before its resume bootstrap reached a terminal result",
            )
            .await;
        }
        let runtime = self.state.with(|state| state.runtime.take()).await;
        self.drain_background_tasks();
        if let Some(runtime) = runtime {
            runtime.kill().await;
        }
    }

    /// Close the CLI process and forget the work it owned.
    ///
    /// Teardown does not ask the CLI to stop its background tasks first. That was
    /// a control request per task, each waiting on a reply from a process we are
    /// about to kill, and killing the process group stops those tasks anyway —
    /// which is precisely why the group is signalled rather than the child alone.
    /// The requests could therefore only delay the kill, never change its result.
    async fn close_process(&self) {
        let runtime = self
            .state
            .with(|state| {
                state.native_tool_catalog = None;
                state.runtime.take()
            })
            .await;
        if let Some(runtime) = runtime {
            runtime.kill().await;
        }
        self.drain_background_tasks();
    }

    async fn retire_process_for_replacement(&self) {
        let runtime = self
            .state
            .with(|state| {
                state.native_tool_catalog = None;
                state.runtime.take()
            })
            .await;
        self.drain_background_tasks();
        if let Some(runtime) = runtime {
            runtime.abort_readers();
            crate::backend::subprocess::spawn(runtime.kill());
        }
    }

    /// Takes an exited process out of state, with the turn its exit fails: the
    /// one installed now, even if its prompt had not been written yet.
    ///
    /// This is one transition and comes before that turn settles: settling
    /// reports idle, and the next message must start a new process rather than
    /// reach this one. The turn stays installed for its finalizer, which still
    /// has to publish the failure and then idle.
    async fn release_exited_process(
        &self,
        process_generation: u64,
    ) -> (Option<ClaudeProcessRuntime>, Option<u64>) {
        self.state
            .with_inner(move |state, inner| {
                if state.process_generation != process_generation {
                    return (None, None);
                }
                let runtime = state.runtime.take();
                state.native_tool_catalog = None;
                state.workspace_cwd_result = None;
                inner.drain_background_tasks();
                let turn_id = state
                    .active_turn
                    .as_ref()
                    .filter(|turn| {
                        turn.outcome_tx.is_some()
                            || matches!(turn.owner, ClaudeTurnOwner::Compaction(_))
                    })
                    .map(|turn| turn.id);
                (runtime, turn_id)
            })
            .await
    }

    fn drain_background_tasks(&self) {
        let mut registry = self
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned");
        registry.owner_active = false;
        drain_background_task_entries(&mut registry);
        self.drain_native_tasks();
        self.background_work_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.pending_cli_wake
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Children and workflows die with the process that ran them, so nothing can
    /// stop them by their old task ids any more.
    fn drain_native_tasks(&self) {
        self.native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .clear();
        let workflows = std::mem::take(
            &mut *self
                .workflow_tasks
                .lock()
                .expect("Claude workflow task mutex poisoned"),
        );
        for (tool_use_id, workflow) in workflows {
            if !self.emitter.has_known_tool_request(&tool_use_id) {
                continue;
            }
            let mut state = workflow.state;
            state.status = WorkflowRunStatus::Failed;
            self.emitter
                .tool_progress(&workflow_progress_data(tool_use_id, state));
        }
    }

    fn activate_background_task_owner(&self) {
        let mut registry = self
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned");
        registry.owner_active = true;
    }

    fn handle_background_task_frame(
        &self,
        value: &Value,
        subagent_streams: &HashMap<String, SubAgentStream>,
    ) -> bool {
        let mut registry = self
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned");
        if !registry.owner_active {
            if value.get("type").and_then(Value::as_str) == Some("system")
                && value.get("subtype").and_then(Value::as_str) == Some("task_started")
                && value.get("task_type").and_then(Value::as_str) == Some("local_bash")
            {
                tracing::warn!(
                    task_id = value
                        .get("task_id")
                        .and_then(|value| value.as_str())
                        .unwrap_or(""),
                    "ignoring background Bash start after Claude process owner loss"
                );
                return true;
            }
            return false;
        }
        handle_background_bash_task_frame_with_owners(
            value,
            &mut registry,
            &self.emitter,
            subagent_streams,
        )
    }

    /// The running background sub-agent or workflow launched by `tool_use_id`.
    fn detached_native_task(&self, tool_use_id: &str) -> Option<String> {
        let subagent = self
            .native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .iter()
            .find(|(_, task)| task.background && task.tool_use_id == tool_use_id)
            .map(|(task_id, _)| task_id.clone());
        subagent.or_else(|| {
            self.workflow_tasks
                .lock()
                .expect("Claude workflow task mutex poisoned")
                .get(tool_use_id)
                .map(|workflow| workflow.task_id.clone())
        })
    }

    fn native_subagent_runs_in_background(&self, tool_use_id: &str) -> bool {
        self.native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .values()
            .any(|task| task.background && task.tool_use_id == tool_use_id)
    }

    /// Calls of this agent's own turn that are blocked on a running child. A
    /// grandchild's call is open on its parent's emitter, not this one.
    fn foreground_native_subagent_calls(&self) -> Vec<String> {
        self.native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .values()
            .filter(|task| {
                !task.background && self.emitter.has_pending_tool_request(&task.tool_use_id)
            })
            .map(|task| task.tool_use_id.clone())
            .collect()
    }

    /// Interrupt the running turn. A `replacement` is written straight behind
    /// the interrupt when this process can take it; `Ok(true)` means its turn
    /// has opened, `Ok(false)` that it was not consumed.
    async fn cancel_active_turn(
        self: &Arc<Self>,
        replacement: Option<protocol::SendMessagePayload>,
    ) -> Result<bool, String> {
        // Ordered with interactive responses by the stdout reader, but the
        // quiescence wait happens after the job: the stdout result that
        // signals quiescence is handled by that same reader.
        let target = self
            .run_turn_transition(move |state: &mut ClaudeState, inner: &Arc<Self>| {
                let foreground_already_quiescent = inner
                    .background_work_active
                    .load(std::sync::atomic::Ordering::Relaxed)
                    && state
                        .active_turn
                        .as_ref()
                        .is_some_and(|active| active.outcome_tx.is_none());
                if foreground_already_quiescent {
                    tracing::info!(
                        "Claude interrupt observed a quiescent foreground turn while background work continues"
                    );
                    inner.emit_operation_cancelled(
                        "Claude foreground turn already ended; background work continues.",
                    );
                    return None;
                }
                let abandoned_verification = inner.skills_awaiting_verification();
                let replacement = replacement
                    .filter(|_| !abandoned_verification)
                    .and_then(|payload| state.replacement_frame(payload));
                let Some(active) = state.active_turn.as_mut() else {
                    let message = if inner
                        .background_work_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        "Claude foreground turn already ended; background work continues."
                    } else {
                        "No Claude foreground turn was running."
                    };
                    tracing::info!(
                        background_work_active = inner
                            .background_work_active
                            .load(std::sync::atomic::Ordering::Relaxed),
                        "Claude interrupt found no foreground turn"
                    );
                    inner.emit_operation_cancelled(message);
                    return None;
                };
                let (quiesced_tx, quiesced_rx) = oneshot::channel();
                active.quiesced_waiters.push(quiesced_tx);
                active.interrupt_requested = true;
                tracing::info!(
                    turn_id = active.id,
                    "Claude interrupt targeted foreground turn"
                );
                let turn_id = active.id;
                let prompt_written = active.prompt_written;
                tracing::debug!(target: "tyde_claude_dispatch_receipt",
                    claude_cancel_prompt_written = prompt_written,
                    "Claude cancellation selected native prompt boundary");
                if abandoned_verification {
                    inner.skill_verification_abandoned.store(true, Ordering::Relaxed);
                    state.skill_verification_generation = state.skill_verification_generation.wrapping_add(1);
                    if let Some(watchdog) = state.skill_watchdog.take() {
                        watchdog.abort();
                    }
                }
                // Select the process and reserve its FIFO write in the same
                // transition as the target turn. No awaited work may move this
                // unaddressed native interrupt onto a successor turn/process.
                let generation = state.runtime.as_ref().map(|runtime| runtime.generation);
                let mut detaching = Vec::new();
                let unread = active
                    .unread
                    .iter()
                    .map(|message| message.uuid.clone())
                    .collect::<Vec<_>>();
                let control = state.runtime.as_ref().filter(|_| prompt_written).map(|runtime| {
                    // The CLI keeps unread messages past an interrupt and answers
                    // them next, so stopping the turn withdraws them first.
                    for message_uuid in unread {
                        let request_id = uuid::Uuid::new_v4().to_string();
                        // The interrupt behind it observes any write failure.
                        drop(runtime.stdin.submit(&json!({
                            "type": "control_request", "request_id": request_id,
                            "request": {
                                "subtype": "cancel_async_message",
                                "message_uuid": message_uuid,
                            },
                        })));
                        state.control_waiters.insert(request_id, ClaudeControlWaiter {
                            generation: runtime.generation,
                            reply: ClaudeControlReply::Withdraw { message_uuid },
                        });
                    }
                    // The interrupt aborts whatever the turn is blocked on, so
                    // detach blocking children first; the CLI reads these in order.
                    detaching = inner.foreground_native_subagent_calls();
                    for tool_use_id in &detaching {
                        let request_id = uuid::Uuid::new_v4().to_string();
                        // The interrupt behind it observes any write failure.
                        drop(runtime.stdin.submit(&json!({
                            "type": "control_request", "request_id": request_id,
                            "request": {
                                "subtype": "background_tasks",
                                "tool_use_id": tool_use_id,
                            },
                        })));
                        state.control_waiters.insert(request_id, ClaudeControlWaiter {
                            generation: runtime.generation,
                            reply: ClaudeControlReply::Detach { tool_use_id: tool_use_id.clone() },
                        });
                    }
                    let request_id = uuid::Uuid::new_v4().to_string();
                    let (reply, response) = oneshot::channel();
                    let generation = runtime.generation;
                    let written = runtime.stdin.submit(&json!({
                        "type": "control_request", "request_id": request_id,
                        "request": {"subtype": "interrupt"},
                    }));
                    state.control_waiters.insert(request_id.clone(), ClaudeControlWaiter {
                        generation, reply: ClaudeControlReply::Caller(reply),
                    });
                    (request_id, written, response)
                });
                let replacement = replacement.zip(state.runtime.as_ref()).map(
                    |((frame, prompt, prompt_written), runtime)| {
                        let written = runtime.stdin.submit(&frame);
                        let (started, opened) = oneshot::channel();
                        if let Some(active) = state.active_turn.as_mut() {
                            active.replacement = Some(ClaudeReplacement {
                                prompt,
                                written: prompt_written,
                                started,
                            });
                        }
                        (written, opened)
                    },
                );
                let target = (
                    turn_id, quiesced_rx, abandoned_verification, generation, control, replacement,
                );
                // Terminalize pending interactions in the same
                // transition that marks the turn interrupted, so no
                // answer can be written to Claude between those two
                // lifecycle transitions.
                inner
                    .emitter
                    .cancel_pending_foreground_tools_except("Cancelled by user", &detaching);
                Some(target)
            })
            .await;
        let Some((turn_id, quiesced_rx, abandoned_verification, generation, control, replacement)) =
            target
        else {
            return Ok(false);
        };
        if let Some((request_id, written, response)) = control {
            if let Err(error) = written.result().await {
                self.state
                    .with(move |state| state.control_waiters.remove(&request_id))
                    .await;
                return Err(error);
            }
            response.await.map_err(|_| {
                "Claude interrupt owner closed before its native receipt".to_owned()
            })??;
        }
        let opened = match replacement {
            Some((written, opened)) => {
                written.result().await?;
                Some(opened)
            }
            None => None,
        };
        quiesced_rx
            .await
            .map_err(|_| "Claude turn owner closed before confirming cancellation".to_owned())?;
        if let Some(opened) = opened {
            return opened.await.map(|()| true).map_err(|_| {
                "Claude closed before it could start the replacement message".to_owned()
            });
        }

        // A process whose pending verification was abandoned can never report
        // its skills: the init frame only follows the first user message, and
        // that turn is now cancelled. Retire it so the next turn spawns a fresh
        // process, which re-arms with a new generation rather than inheriting a
        // session that is permanently unverifiable.
        if abandoned_verification {
            tracing::debug!(
                "Retiring the Claude process for cancelled turn {turn_id}; its verification \
                 was abandoned and it can no longer report"
            );
            let runtime = self
                .state
                .with_inner(move |state, inner| {
                    if !state
                        .runtime
                        .as_ref()
                        .is_some_and(|runtime| Some(runtime.generation) == generation)
                    {
                        return None;
                    }
                    state.native_tool_catalog = None;
                    inner.drain_background_tasks();
                    state.runtime.take()
                })
                .await;
            if let Some(runtime) = runtime {
                self.fail_resume_bootstrap(
                    runtime.generation,
                    "Cancelled Claude process retired before resume bootstrap completed",
                )
                .await;
                runtime.kill().await;
            }
        }
        Ok(false)
    }

    /// Terminally resolve the active turn without asking the CLI for anything.
    ///
    /// Shutdown is about to kill the process and close the event stream, so
    /// nothing may still be waiting on a turn it was running.
    async fn release_active_turn(&self) {
        let Some(active) = self.state.with(|state| state.active_turn.take()).await else {
            return;
        };
        if let Some(outcome_tx) = active.outcome_tx {
            let _ = outcome_tx.send(TurnOutcome::Cancelled {
                summary: ClaudeStdoutSummary::default(),
            });
        }
        notify_turn_quiesced(active.quiesced_waiters);
    }

    async fn clear_active_turn_and_emit_idle(&self, turn_id: u64) -> Vec<oneshot::Sender<()>> {
        self.state
            .with_inner(move |state, inner| {
                let cleared = state
                    .active_turn
                    .as_ref()
                    .is_some_and(|active| active.id == turn_id);
                let waiters = if cleared {
                    state
                        .active_turn
                        .take()
                        .map(|active| active.quiesced_waiters)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                eprintln!(
                    "TYDE CLAUDE TURN FINALIZE IDLE turn={turn_id} cleared={cleared} stream_open={}",
                    inner.emitter.is_stream_open()
                );
                if cleared {
                    inner.emit_typing_status(false);
                }
                waiters
            })
            .await
    }

    /// Commit the Claude CLI session_id into backend state.
    ///
    /// Session ids are immutable for the lifetime of a `ClaudeBackend`. The
    /// first CLI session_id observed wins; any subsequent attempt to commit a
    /// different id is a protocol invariant violation (the Claude CLI rotated
    /// our session, which must never happen silently) and surfaces as a
    /// user-visible error.
    async fn set_session_id(&self, session_id: String) {
        self.state
            .with_inner(move |state, inner| match &state.session_id {
                Some(existing) if existing == &session_id => {
                    state.fork_from_session_id = None;
                    state.resume_bootstrap_required = true;
                }
                Some(existing) => {
                    inner.emit_error(&format!(
                        "Claude CLI rotated session id from {existing} to {session_id}; \
                         session ids must be immutable. This turn's output is orphaned."
                    ));
                }
                None => {
                    state.session_id = Some(session_id);
                    state.fork_from_session_id = None;
                    state.resume_bootstrap_required = true;
                }
            })
            .await;
    }

    async fn emit_settings(&self) {
        let (model, effort, fast_mode, permission_mode) = self
            .state
            .with(|state| {
                (
                    state.model.clone(),
                    state.effort.map(ClaudeEffort::as_str),
                    state.fast_mode,
                    state.permission_mode.clone(),
                )
            })
            .await;

        self.emitter.settings(json!({
            "model": model,
            "effort": effort,
            "speed": fast_mode.map(|fast| if fast { "fast" } else { "standard" }),
            // Alias for existing settings UI consumers.
            "reasoning_effort": effort,
            "permission_mode": permission_mode,
        }));
    }

    async fn list_sessions(&self) -> Result<(), String> {
        let workspace_root = self.state.with(|state| state.workspace_root.clone()).await;

        let sessions = list_claude_sessions(&workspace_root).await?;
        self.emitter.sessions_list(sessions);
        Ok(())
    }

    async fn resume_session(&self, session_id: String) -> Result<(), String> {
        let normalized = normalize_nonempty(&session_id).ok_or("Invalid session id")?;
        self.shutdown_process().await;
        let session_id = normalized.clone();
        let workspace_root = self
            .state
            .with(move |state| {
                state.session_id = Some(session_id);
                state.fork_from_session_id = None;
                state.cumulative_usage = None;
                state.cumulative_usage_complete = true;
                state.message_generation_usage = None;
                state.workspace_root.clone()
            })
            .await;

        self.emitter.session_started(&normalized);
        self.emitter.conversation_cleared();
        self.typing_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.emitter.typing_status_changed(false);

        let replay = match load_claude_session_history(&workspace_root, &normalized).await {
            Ok(replay) => replay,
            // A missing session file used to start a fresh CLI session under the
            // same id, which reported a successful resume while `--session-id`
            // wrote a new conversation over that path. The CLI refuses this case
            // itself (`No conversation found with session ID`); Tyde inventing
            // one was Tyde's own behaviour, and it is what turns a session Tyde
            // cannot find into a session nobody can.
            Err(err) => return Err(err.to_string()),
        };
        let resume_bootstrap_required = claude_replay_requires_resume_bootstrap(&replay.items);
        for item in replay.items {
            match item {
                ClaudeHistoryReplayItem::Message(message) => {
                    self.emit_replay_message(message);
                }
                ClaudeHistoryReplayItem::ToolRequest(tool_call) => {
                    self.emit_replay_tool_request(&tool_call);
                }
                ClaudeHistoryReplayItem::ToolExecutionCompleted(completion) => {
                    self.emit_tool_execution_completed(
                        &completion.tool_call_id,
                        &completion.tool_name,
                        completion.success,
                        completion.tool_result,
                        completion.error,
                    );
                }
                ClaudeHistoryReplayItem::Compaction(observation) => {
                    self.emitter
                        .compaction_event(&BackendCompactionEvent::Observed(Box::new(observation)));
                }
            }
        }

        let cumulative_usage = replay.cumulative_usage;
        let cumulative_usage_complete = replay.cumulative_usage_complete;
        self.state
            .with_inner(move |state, inner| {
                state.cumulative_usage = cumulative_usage;
                state.cumulative_usage_complete = cumulative_usage_complete;
                state.resume_bootstrap_required = resume_bootstrap_required;
                inner.emitter.resume_replay_complete();
            })
            .await;
        tracing::info!("Claude history replay boundary emitted before process initialization");
        Ok(())
    }

    async fn delete_session(&self, session_id: String) -> Result<(), String> {
        let normalized = normalize_nonempty(&session_id).ok_or("Invalid session id")?;
        self.shutdown_process().await;
        let session_id = normalized.clone();
        let workspace_root = self
            .state
            .with(move |state| {
                if state.session_id.as_deref() == Some(session_id.as_str()) {
                    state.session_id = None;
                    state.fork_from_session_id = None;
                    state.cumulative_usage = None;
                    state.cumulative_usage_complete = true;
                }
                state.workspace_root.clone()
            })
            .await;

        let session_file = claude_session_file_path(&workspace_root, &normalized)?;
        if let Err(err) = tokio_fs::remove_file(&session_file).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!(
                "Failed to delete Claude session '{}': {err}",
                session_file.display()
            ));
        }
        self.list_sessions().await?;
        Ok(())
    }

    fn emit_tool_request(
        &self,
        tool_call: &ClaudeToolCall,
        preview: Option<&ClaudeModifyPreview>,
    ) -> bool {
        self.emit_tool_request_with_ownership(tool_call, true, preview)
    }

    fn emit_replay_tool_request(&self, tool_call: &ClaudeToolCall) {
        let _ = self.emit_tool_request_with_ownership(tool_call, false, None);
    }

    fn emit_tool_request_with_ownership(
        &self,
        tool_call: &ClaudeToolCall,
        require_declared_response: bool,
        preview: Option<&ClaudeModifyPreview>,
    ) -> bool {
        let task_update = self
            .task_tracker
            .lock()
            .expect("Claude task tracker mutex poisoned")
            .observe_request(tool_call);
        if let Some(tasks) = task_update {
            self.emitter.task_update(&tasks);
        }
        let tool_type = claude_tool_request_type(&tool_call.name, &tool_call.arguments, preview);
        let tool_type = serde_json::from_value(tool_type.clone())
            .unwrap_or(ToolRequestType::Other { args: tool_type });
        let emitted = self.emitter.tool_request(&tool_call.id, tool_type);
        if !require_declared_response && !emitted {
            return false;
        }
        if !emitted {
            return false;
        }
        self.adopt_background_task_awaiting_tool_request(tool_call);
        true
    }

    /// Claim a background task whose `task_started` frame arrived before Tyde
    /// had a tool request to identify it with.
    ///
    /// Ownership is normally resolved at `task_started` by asking the emitter
    /// for the launching tool request. Tyde registers that request when the
    /// response phase closes (`message_stop`) or when a `tool_result` forces
    /// the call to be declared on the still-open response
    /// (`declare_open_response_tool_calls`), and the CLI does not guarantee the
    /// task frame arrives after either: once another background task is running, a
    /// captured 2.1.220 stream puts `task_started` — and the `tool_result` —
    /// ahead of `message_delta`/`message_stop`. An entry that misses its owner
    /// stays unresolved, which costs the tray its row *and* drops the task's
    /// terminal frame. Resolving here removes the ordering dependency
    /// entirely: whenever the request finally lands, the task adopts it.
    fn adopt_background_task_awaiting_tool_request(&self, tool_call: &ClaudeToolCall) {
        let mut registry = self
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned");
        let requested_mode = claude_is_run_command_tool_name(&tool_call.name).then(|| {
            if tool_call
                .arguments
                .get("run_in_background")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ToolExecutionMode::Background
            } else {
                ToolExecutionMode::Foreground
            }
        });
        // The CLI can move a foreground command to the background before its
        // request is declared here; that move outranks what the model asked for.
        let requested_mode = match registry.command_modes.get(&tool_call.id) {
            Some(ToolExecutionMode::Background) => Some(ToolExecutionMode::Background),
            _ => requested_mode,
        };
        if let Some(mode) = requested_mode {
            registry.command_modes.insert(tool_call.id.clone(), mode);
        }
        let Some(task_id) = registry.entries.iter().find_map(|(task_id, entry)| {
            (entry.tool_use_id == tool_call.id).then(|| task_id.clone())
        }) else {
            return;
        };
        let entry = registry
            .entries
            .get_mut(&task_id)
            .expect("background task disappeared while registry was locked");
        if requested_mode.is_some() {
            entry.execution_mode = requested_mode;
        }
        // Only the root stream reaches this path; a task owned by a sub-agent
        // resolves through that sub-agent's own stream and must not be
        // adopted here.
        if entry.parent_tool_use_id.is_some() {
            return;
        }
        let owner = Arc::clone(&self.emitter);
        entry.owner.get_or_insert_with(|| Arc::clone(&owner));
        if entry.tool_name.is_none() {
            entry.tool_name = owner.tool_request_name(&tool_call.id);
        }
        if entry.state.description.is_none() {
            entry.state.description = owner.tool_request_command(&tool_call.id);
        }
        let mut completion_emitted = false;
        if entry.tool_name.is_some() {
            tracing::debug!(
                task_id = entry.state.task_id,
                tool_use_id = tool_call.id,
                execution_mode = ?entry.execution_mode,
                "classified Bash task on its tool request"
            );
            if entry.state.status == BackgroundTaskStatus::Running
                && entry.execution_mode == Some(ToolExecutionMode::Background)
            {
                emit_background_task_snapshot(&owner, entry);
                self.set_background_work_active(true);
            } else if entry.terminal_notification_received {
                match entry.execution_mode {
                    Some(ToolExecutionMode::Background) => {
                        completion_emitted = emit_background_task_completion(&owner, entry);
                    }
                    Some(ToolExecutionMode::Foreground) => completion_emitted = true,
                    None => {}
                }
            }
        }
        if completion_emitted {
            registry.entries.remove(&task_id);
            registry.command_modes.remove(&tool_call.id);
        }
    }

    fn emit_tool_execution_completed(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        success: bool,
        tool_result: Value,
        error: Option<String>,
    ) {
        let task_update = if success {
            self.task_tracker
                .lock()
                .expect("Claude task tracker mutex poisoned")
                .observe_completion(tool_call_id, tool_name, &tool_result)
        } else {
            None
        };
        let tool_result = claude_public_tool_result(tool_name, success, tool_result);
        let error = if is_subagent_tool_name(tool_name) && !success {
            Some("Agent task failed".to_owned())
        } else {
            error
        };
        let outcome = claude_tool_execution_outcome(success, tool_result, error);
        eprintln!("TYDE CLAUDE TOOL COMPLETION");
        emit_tool_completion_for_known_request(&self.emitter, tool_call_id, tool_name, outcome);
        tracing::info!("Claude tool completion emission");
        if let Some(tasks) = task_update {
            self.emitter.task_update(&tasks);
        }
    }

    async fn shutdown(&self) {
        tracing::info!("Claude shutdown starting");
        let pending_starts = self
            .state
            .with(|state| {
                state.closing = true;
                state.spawns_reserved
            })
            .await;
        tracing::info!(
            pending_starts,
            "Claude shutdown cancelling pending process starts"
        );
        self.process_start_cancellation.cancel();
        self.cancel_skill_watchdog().await;
        // Resolve the turn here instead of interrupting the CLI and waiting for
        // it to confirm quiescence. The process is about to be killed, so its
        // answer cannot change the outcome, and waiting for one it may never
        // send is the entire reason this path used to need a timeout.
        self.release_active_turn().await;
        self.close_process().await;
        tracing::info!("Claude process shutdown completed");
        // Unlink the session plugin root once the CLI that was reading it is
        // gone. Dropping the last `Arc` would do this anyway, but a session can
        // outlive its shutdown in a caller's hands, and leaving a root in
        // TMPDIR until then is a leak the user can see.
        let plugin = self.state.with(|state| state.skill_plugin.take()).await;
        if let Some(plugin) = plugin
            && let Err(err) = plugin.cleanup()
        {
            tracing::warn!("Failed to clean up Claude skill plugin: {err}");
        }
        self.emitter.close("Claude session closed");
        tracing::info!("Claude shutdown completed");
    }

    fn trace_usage_diagnostic(&self, phase: &'static str, fields: impl FnOnce() -> Value) {
        if !tracing::enabled!(target: "tyde_claude_usage_diagnostic", tracing::Level::INFO) {
            return;
        }
        let sequence = self
            .usage_diagnostic_sequence
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if sequence > 255 {
            return;
        }
        let reader_step = self
            .usage_diagnostic_reader_step
            .load(std::sync::atomic::Ordering::SeqCst);
        let generation = self
            .message_usage_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let fields = if sequence == 255 {
            json!({"diagnostic_limit_reached": true})
        } else {
            fields()
        };
        tracing::info!(
            target: "tyde_claude_usage_diagnostic",
            sequence,
            reader_step,
            generation,
            phase,
            fields = %fields,
            "Claude usage diagnostic"
        );
    }

    fn emit_typing_status(&self, typing: bool) {
        if self
            .typing_active
            .swap(typing, std::sync::atomic::Ordering::Relaxed)
            != typing
        {
            if typing {
                self.message_usage_generation
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.trace_usage_diagnostic("working_edge", || json!({"active": typing}));
            self.emitter.typing_status_changed(typing);
        }
    }

    fn emit_stream_start(&self, message_id: &str, model: Option<String>) {
        let response = self.emitter.stream_start(model.as_deref());
        *self
            .active_response
            .lock()
            .expect("Claude response mutex poisoned") = Some((message_id.to_owned(), response));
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

    fn emit_stream_delta(&self, message_id: &str, text: &str) {
        let Some(response) = self.response_handle(message_id, "text delta") else {
            debug_assert!(
                false,
                "Claude emitted a text delta outside its active response"
            );
            return;
        };
        self.emitter.stream_delta(&response, text);
    }

    fn emit_stream_reasoning_delta(&self, message_id: &str, text: &str) {
        let Some(response) = self.response_handle(message_id, "reasoning delta") else {
            debug_assert!(
                false,
                "Claude emitted a reasoning delta outside its active response"
            );
            return;
        };
        self.emitter.stream_reasoning_delta(&response, text);
    }

    fn emit_stream_end(
        &self,
        content: String,
        model: Option<String>,
        usage: ClaudeMessageUsage,
        reasoning: Option<String>,
        tool_calls: Vec<Value>,
        context_breakdown: Option<Value>,
    ) -> Option<protocol::ChatMessageId> {
        let content_offset = u32::try_from(content.chars().count()).unwrap_or(u32::MAX);
        let Some(response) = self
            .active_response
            .lock()
            .expect("Claude response mutex poisoned")
            .take()
            .map(|(_, response)| response)
        else {
            tracing::error!("Claude ended a response that was not open");
            debug_assert!(false, "Claude ended a response that was not open");
            return None;
        };
        let message_id = response.message_id();
        self.trace_usage_diagnostic("public_stream_end", || {
            json!({
                "request": claude_usage_diagnostic_fields(usage.request.as_ref()),
                "turn": claude_usage_diagnostic_fields(usage.turn.as_ref()),
                "cumulative": claude_usage_diagnostic_fields(usage.cumulative.as_ref()),
            })
        });
        self.emitter.stream_end(response, StreamEndPayload {
            content,
            model_info: model.map(|model| ModelInfo { model }),
            token_usage: claude_message_token_usage(usage),
            reasoning: reasoning.map(|text| ReasoningData {
                text,
                tokens: None,
                signature: None,
                blob: None,
            }),
            tool_calls: tool_calls
                .into_iter()
                .filter_map(|tool_call| claude_tool_use_data(tool_call, content_offset))
                .collect(),
            context_breakdown: context_breakdown.and_then(|value| {
                serde_json::from_value::<ContextBreakdown>(value)
                    .map_err(|error| tracing::warn!(%error, "dropping invalid Claude context breakdown"))
                    .ok()
            }),
            images: Vec::new(),
        });
        Some(message_id)
    }

    /// Declare tool calls on the response that is still streaming them, so their
    /// cards can be requested without ending the message that issued them.
    fn declare_streaming_tools(&self, message_id: &str, declarations: Vec<ToolUseData>) -> bool {
        let Some(response) = self.response_handle(message_id, "streaming tool declaration") else {
            return false;
        };
        self.emitter
            .declare_streaming_tools(&response, declarations);
        true
    }

    fn response_handle(&self, message_id: &str, event: &str) -> Option<ResponseHandle> {
        let active = self
            .active_response
            .lock()
            .expect("Claude response mutex poisoned");
        let Some((active_message_id, response)) = active.as_ref() else {
            tracing::error!(
                message_id,
                event,
                "Claude response event arrived without StreamStart"
            );
            return None;
        };
        if active_message_id != message_id {
            tracing::error!(
                message_id,
                active_message_id,
                event,
                "Claude response event used a stale response key"
            );
            return None;
        }
        Some(response.clone())
    }

    fn emit_placeholder_stream_end(
        &self,
        model: Option<String>,
        turn_usage: Option<ClaudeTurnUsage>,
        context_breakdown: Option<Value>,
    ) {
        let _ = self.emit_stream_end(
            String::new(),
            model,
            ClaudeMessageUsage {
                request: None,
                turn: turn_usage.as_ref().map(|usage| usage.turn.clone()),
                cumulative: turn_usage.and_then(|usage| usage.cumulative),
            },
            None,
            Vec::new(),
            context_breakdown,
        );
    }

    fn emit_operation_cancelled(&self, message: &str) {
        self.typing_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.emitter.operation_cancelled(message);
    }

    /// Re-emit a persisted message from the session replay. Dispatches
    /// to the right typed method on the emitter based on the sender
    /// shape. User messages carry an image list; assistant messages
    /// carry reasoning / tool_calls / usage.
    fn emit_replay_message(&self, message: Value) {
        let sender = message.get("sender");
        if sender.and_then(Value::as_str) == Some("User") {
            let content = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let images = message
                .get("images")
                .cloned()
                .and_then(|images| serde_json::from_value(images).ok());
            self.emitter
                .user_message(super::workspace_prompt_user_text(content), images, None);
            return;
        }

        // Anything non-User during replay is an assistant message.
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let reasoning = message
            .get("reasoning")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<ReasoningData>(value).ok());
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let model_info = message
            .get("model_info")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<ModelInfo>(value).ok());
        let token_usage = message
            .get("token_usage")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<MessageTokenUsage>(value).ok());
        let context_breakdown = message
            .get("context_breakdown")
            .cloned()
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<ContextBreakdown>(value).ok());
        let images = message
            .get("images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|image| serde_json::from_value::<ImageData>(image.clone()).ok())
            .collect::<Vec<_>>();
        let content_offset = u32::try_from(content.chars().count()).unwrap_or(u32::MAX);
        let tool_calls = tool_calls
            .into_iter()
            .filter_map(|tool_call| claude_tool_use_data(tool_call, content_offset))
            .collect();
        self.emitter
            .replay_assistant_message(AssistantMessagePayload {
                message_id: None,
                content,
                reasoning,
                tool_calls,
                model_info,
                token_usage,
                context_breakdown,
                images,
            });
    }

    fn emit_error(&self, message: &str) {
        self.emitter.backend_error(message);
    }

    async fn normalize_usage_for_turn(&self, usage: Option<Value>) -> Option<ClaudeTurnUsage> {
        let turn = usage?;

        let cumulative = self
            .state
            .with({
                let turn = turn.clone();
                move |state| {
                    let cumulative = add_token_usage(state.cumulative_usage.as_ref(), &turn);
                    state.cumulative_usage = Some(cumulative.clone());
                    state.cumulative_usage_complete.then_some(cumulative)
                }
            })
            .await;
        Some(ClaudeTurnUsage { turn, cumulative })
    }

    async fn emit_terminal_phase_or_placeholder(
        &self,
        summary: &mut ClaudeStdoutSummary,
        options: ClaudeTerminalPhaseOptions,
    ) -> bool {
        let ClaudeTerminalPhaseOptions {
            turn_id,
            model_hint,
            turn_usage,
            cancelled,
        } = options;
        self.trace_usage_diagnostic("terminal_before_scope", || {
            claude_usage_diagnostic_state(summary)
        });
        align_claude_message_usage_generation(summary, self);
        let message_turn = scope_claude_message_turn_usage(
            summary,
            turn_usage.as_ref().map(|usage| usage.turn.clone()),
            self,
        );
        let message_turn_usage = message_turn.as_ref().map(|turn| ClaudeTurnUsage {
            turn: turn.clone(),
            cumulative: turn_usage
                .as_ref()
                .and_then(|usage| usage.cumulative.clone()),
        });
        let generation = self
            .message_usage_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let measured = match message_turn.clone().and_then(claude_token_usage) {
            Some(usage) => TokenUsageScope::Known {
                usage: Box::new(usage),
            },
            None => TokenUsageScope::Unavailable {
                reason: TokenUsageUnavailableReason::BackendDidNotReport,
            },
        };
        self.state
            .with(move |state| {
                state.message_generation_usage = Some((generation, measured));
            })
            .await;
        let known_context_window = summary.result_context_window;
        // Occupancy for the turn, published once the `result` frame has named
        // the window. Claude reports no attribution, so no breakdown rides
        // along -- the categories would have to be invented to fill one.
        if let Some(current) =
            claude_current_context_usage(summary.last_request_usage.as_ref(), known_context_window)
            && summary.emitted_context_usage.as_ref() != Some(&current)
        {
            trace_claude_usage_observed(
                "terminal_context_emission",
                summary
                    .last_request_usage
                    .as_ref()
                    .expect("usage checked above"),
                known_context_window,
            );
            let request = summary
                .last_request_usage
                .clone()
                .and_then(claude_token_usage)
                .unwrap_or_default();
            let turn = turn_usage
                .as_ref()
                .and_then(|usage| claude_token_usage(usage.turn.clone()))
                .unwrap_or_else(|| request.clone());
            let cumulative = turn_usage
                .as_ref()
                .and_then(|usage| usage.cumulative.clone())
                .and_then(claude_token_usage)
                .unwrap_or_else(|| turn.clone());
            self.emitter
                .model_request_token_usage(&protocol::ModelRequestTokenUsage {
                    request_id: protocol::ModelRequestId {
                        turn_id: protocol::ModelTurnId(turn_id.to_string()),
                        sequence: summary.context_usage_sequence,
                    },
                    request,
                    turn,
                    cumulative,
                    model_context_window: known_context_window,
                    current_context_usage: Some(current.clone()),
                    estimated_context_breakdown: None,
                });
            summary.context_usage_sequence = summary.context_usage_sequence.saturating_add(1);
            summary.emitted_context_usage = Some(current);
        }
        if let Some(phase) = take_phase_emission(summary) {
            let text = phase.text;
            let selected_model = phase.model.clone().or(model_hint);
            let tool_calls = phase
                .tool_calls
                .iter()
                .map(|tool| {
                    json!({
                        "id": tool.id,
                        "name": tool.name,
                        "arguments": tool.arguments,
                    })
                })
                .collect::<Vec<_>>();
            if !self.emitter.is_stream_open() {
                self.emit_stream_start(
                    &format!("claude-msg-{turn_id}-terminal"),
                    selected_model.clone(),
                );
            }
            let _ = self.emit_stream_end(
                text,
                selected_model,
                ClaudeMessageUsage {
                    request: phase.usage,
                    turn: message_turn,
                    cumulative: turn_usage
                        .as_ref()
                        .and_then(|usage| usage.cumulative.clone()),
                },
                phase.reasoning,
                tool_calls,
                None,
            );
            for tool_call in &phase.tool_calls {
                emit_tool_request_with_tracking(summary, self, tool_call);
            }
            close_terminal_tool_requests(summary, self, cancelled);
            return true;
        }

        if let Some(control_event) = summary.control_event {
            if summary.emitted_phase_count == 0 {
                let selected_model = summary.model.clone().or(model_hint);
                match control_event {
                    ClaudeControlEvent::ConversationCompacted => {}
                }
                if !self.emitter.is_stream_open() {
                    self.emit_stream_start(
                        &format!("claude-msg-{turn_id}-terminal"),
                        selected_model.clone(),
                    );
                }
                self.emit_placeholder_stream_end(selected_model, message_turn_usage.clone(), None);
            }
            close_terminal_tool_requests(summary, self, cancelled);
            return true;
        }

        // Close any still-open stream BEFORE emitting tool cleanups, so the
        // ordering matches the protocol spec (StreamEnd → ToolExecutionCompleted
        // → OperationCancelled). `emitted_phase_count == 0` catches the
        // no-content-yet case; `emitter.is_stream_open()` catches a mid-turn
        // segment that emitted StreamStart without any content before cancel.
        if (!cancelled && summary.emitted_phase_count == 0) || self.emitter.is_stream_open() {
            let selected_model = summary.model.clone().or(model_hint);
            if !self.emitter.is_stream_open() {
                self.emit_stream_start(
                    &format!("claude-msg-{turn_id}-terminal"),
                    selected_model.clone(),
                );
            }
            self.emit_placeholder_stream_end(selected_model, message_turn_usage, None);
        }

        if !summary.unresolved_tool_requests.is_empty() {
            close_terminal_tool_requests(summary, self, cancelled);
            return true;
        }

        false
    }
}

fn claude_binary() -> String {
    tyde_process_env::launch::environment_var(TYDE_CLAUDE_BIN_ENV)
        .ok()
        .and_then(|value| normalize_nonempty(&value))
        .unwrap_or_else(|| "claude".to_string())
}

/// Run `claude --plugin-dir <root> plugin list --json` and check the result.
///
/// This spends no provider tokens — it is a local inventory command — and runs
/// **before** the session process starts. `plugin list --json` is the only
/// stable machine-readable plugin surface the CLI exposes: `plugin details`
/// prints skills as unstructured text with no `--json`, and
/// `plugin validate --strict` prints "Validation failed" while exiting 0, so
/// neither can carry a gate. Per-skill verification therefore happens later,
/// against the `init` frame.
async fn claude_verify_plugin_loaded(root: &Path, workspace_root: &str) -> Result<(), String> {
    let mut cmd = crate::backend::subprocess::command(claude_binary())?;
    cmd.arg(CLAUDE_PLUGIN_DIR_FLAG)
        .arg(root)
        .arg("plugin")
        .arg("list")
        .arg("--json");
    // Same provenance as the session process, or the answer is about a
    // different configuration than the one that will run. Plugin resolution is
    // cwd-sensitive (project-scoped plugins) and config-sensitive
    // (`CLAUDE_CONFIG_DIR`), so the probe runs in the session's workspace and
    // inherits the same canonical execution environment as `spawn_process`.
    cmd.current_dir(workspace_root);
    let output = tokio::time::timeout(CLAUDE_INITIALIZE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            "Timed out asking the Claude CLI which plugins it loaded; Tyde cannot confirm this \
             session's skills"
                .to_string()
        })?
        .map_err(|err| format!("Failed to run the Claude CLI plugin inventory: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "The Claude CLI refused to list plugins for this session's root {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    verify_plugin_inventory(&String::from_utf8_lossy(&output.stdout), root)
}

/// Does the installed CLI advertise `--plugin-dir`?
async fn claude_supports_plugin_dir() -> Result<bool, String> {
    // A cancelled native launch is not a negative CLI capability to cache.
    let mut cmd = crate::backend::subprocess::command(claude_binary())?;
    cmd.arg("--help");
    let output = cmd.output().await.map_err(|err| {
        tracing::warn!("Failed to probe Claude CLI for --plugin-dir support: {err}");
        format!("Failed to probe Claude CLI for --plugin-dir support: {err}")
    })?;
    if !output.status.success() {
        return Err(format!("Claude CLI --help exited {}", output.status));
    }
    let help = String::from_utf8_lossy(&output.stdout);
    let supported = help_text_supports_plugin_dir(&help);
    if !supported {
        tracing::warn!(
            "Claude CLI --help does not advertise --plugin-dir; Tyde skills cannot be exposed natively"
        );
    }
    Ok(supported)
}

fn build_claude_cli_args(config: &ClaudeProcessSpawnConfig) -> Result<Vec<String>, String> {
    let effective_permission_mode = config
        .permission_mode
        .as_deref()
        .unwrap_or(CLAUDE_DEFAULT_PERMISSION_MODE);
    let mut cli_args: Vec<String> = vec![
        "--print".to_string(),
        "--verbose".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--include-partial-messages".to_string(),
        // Request summaries explicitly: the CLI may omit thinking text while
        // still reporting thinking_tokens, leaving the reasoning UI empty.
        "--thinking-display".to_string(),
        "summarized".to_string(),
        "--permission-prompt-tool".to_string(),
        "stdio".to_string(),
        "--permission-mode".to_string(),
        effective_permission_mode.to_string(),
    ];

    if let Some(roots) = &config.workspace_roots {
        for root in &roots[1..] {
            cli_args.extend([
                "--add-dir".to_owned(),
                tyde_process_env::launch::WorkspacePath::host(root)?.execution_string()?,
            ]);
        }
    }
    if config.ephemeral {
        cli_args.push("--no-session-persistence".to_string());
    }

    if effective_permission_mode.eq_ignore_ascii_case("bypassPermissions") {
        cli_args.push("--dangerously-skip-permissions".to_string());
    }

    let mut cli_settings = serde_json::Map::new();
    if let Some(model_name) = config.model.as_deref().and_then(normalize_nonempty) {
        cli_args.push("--model".to_string());
        cli_args.push(model_name.clone());
        cli_settings.insert("availableModels".to_owned(), json!([model_name]));
    }
    if let Some(fast_mode) = config.fast_mode {
        cli_settings.insert("fastMode".to_owned(), json!(fast_mode));
    }
    if !cli_settings.is_empty() {
        cli_args.push("--settings".to_owned());
        cli_args.push(Value::Object(cli_settings).to_string());
    }

    if let Some(plugin_root) = config
        .skill_plugin_root
        .as_deref()
        .and_then(normalize_nonempty)
    {
        cli_args.push(CLAUDE_PLUGIN_DIR_FLAG.to_string());
        cli_args.push(plugin_root);
    }

    if let Some(effort_level) = config.effort {
        cli_args.push("--effort".to_string());
        cli_args.push(effort_level.as_str().to_string());
    }

    if config.tools_disabled {
        cli_args.extend([
            "--tools".to_owned(),
            String::new(),
            "--strict-mcp-config".to_owned(),
            "--mcp-config".to_owned(),
            r#"{"mcpServers":{}}"#.to_owned(),
        ]);
    } else if let Some(mcp_config_json) = config
        .startup_mcp_config_json
        .as_deref()
        .and_then(normalize_nonempty)
    {
        cli_args.push("--mcp-config".to_string());
        cli_args.push(mcp_config_json);
    }

    // Refused regardless of policy, because this is not a permission question.
    // Tyde locates a session's provider file from the workspace root it spawned
    // with; `EnterWorktree` switches the *session's* working directory, and the
    // CLI moves the session file to the new directory's project folder. Nothing
    // announces that on the stream, so from then on Tyde looks in a directory
    // the session has left. `ExitWorktree` is deliberately left alone: it can
    // only move a session back toward where Tyde expects it.
    let mut disallowed_tools = vec![SESSION_RELOCATING_TOOL.to_string()];
    for category in &config.excluded_tool_categories {
        match category {
            protocol::ToolCategory::AskUser => disallowed_tools.push("AskUserQuestion".to_owned()),
            protocol::ToolCategory::AgentDelegation => {
                disallowed_tools.extend(DELEGATION_TOOL_NAMES.iter().map(|name| (*name).to_owned()))
            }
        }
    }
    cli_args.push("--disallowedTools".to_string());
    cli_args.extend(disallowed_tools);

    if let Some(identity) = &config.agent_identity {
        let agents_json = json!({
            &identity.id: {
                "description": &identity.description,
                "prompt": &identity.instructions,
            }
        });
        cli_args.push("--agents".to_string());
        cli_args.push(agents_json.to_string());
        cli_args.push("--agent".to_string());
        cli_args.push(identity.id.clone());
    }

    if let Some(steering) = config
        .steering_content
        .as_deref()
        .and_then(normalize_nonempty)
    {
        cli_args.push("--append-system-prompt".to_string());
        cli_args.push(steering);
    }

    if !config.ephemeral
        && let Some(parent_session) = config
            .fork_from_session_id
            .as_deref()
            .and_then(normalize_nonempty)
    {
        cli_args.push("--resume".to_string());
        cli_args.push(parent_session);
        cli_args.push("--fork-session".to_string());
    } else if !config.ephemeral
        && let Some(existing_session) = config.session_id.as_deref().and_then(normalize_nonempty)
    {
        // Always `--resume`. `--session-id` on an id that already exists does
        // not reattach: it starts a new conversation at that path, destroying
        // the session it was reaching for.
        cli_args.push("--resume".to_string());
        cli_args.push(existing_session);
    } else {
        cli_args.push("--session-id".to_string());
        cli_args.push(uuid::Uuid::new_v4().to_string());
    }

    Ok(cli_args)
}

fn build_claude_mcp_config_json(startup_mcp_servers: &[StartupMcpServer]) -> Option<String> {
    if startup_mcp_servers.is_empty() {
        return None;
    }

    let mut servers = serde_json::Map::new();
    for server in startup_mcp_servers {
        let name = server.name.trim();
        if name.is_empty() {
            continue;
        }
        match &server.transport {
            StartupMcpTransport::Http {
                url,
                headers,
                bearer_token_env_var,
            } => {
                let trimmed_url = url.trim();
                if trimmed_url.is_empty() {
                    continue;
                }
                let mut config = serde_json::Map::new();
                config.insert("type".to_string(), Value::String("http".to_string()));
                config.insert("url".to_string(), Value::String(trimmed_url.to_string()));
                let mut headers = headers.clone();
                if let Some(variable) = bearer_token_env_var
                    .as_deref()
                    .map(str::trim)
                    .filter(|variable| !variable.is_empty())
                    && let Ok(token) = tyde_process_env::launch::environment_var(variable)
                {
                    headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
                    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
                }
                if !headers.is_empty() {
                    config.insert(
                        "headers".to_string(),
                        serde_json::to_value(&headers)
                            .expect("HashMap<String, String> is always serializable"),
                    );
                }
                servers.insert(name.to_string(), Value::Object(config));
            }
            StartupMcpTransport::Stdio { command, args, env } => {
                let trimmed_command = command.trim();
                if trimmed_command.is_empty() {
                    continue;
                }
                let mut config = serde_json::Map::new();
                config.insert("type".to_string(), Value::String("stdio".to_string()));
                config.insert(
                    "command".to_string(),
                    Value::String(trimmed_command.to_string()),
                );
                config.insert(
                    "args".to_string(),
                    serde_json::to_value(args).expect("Vec<String> is always serializable"),
                );
                config.insert(
                    "env".to_string(),
                    serde_json::to_value(env)
                        .expect("HashMap<String, String> is always serializable"),
                );
                servers.insert(name.to_string(), Value::Object(config));
            }
        }
    }

    if servers.is_empty() {
        return None;
    }

    Some(
        serde_json::json!({
            "mcpServers": servers,
        })
        .to_string(),
    )
}

/// What a configured MCP server's `mcp_status` entry justifies telling the user.
enum ClaudeStartupMcpVerdict {
    Connected,
    /// Not settled. Says nothing about whether the server will work, so it must
    /// not reach the user as a report — this is the state the old code treated
    /// as a verdict.
    Connecting,
    Unusable(String),
}

/// The CLI's vocabulary is `connected` / `pending` / `failed` / `needs-auth` /
/// `disabled`. An unrecognized value is read as still connecting rather than as
/// a failure: a status this does not know about is far more likely to be a new
/// transient one than a new terminal one, and guessing "broken" is what this
/// whole change exists to stop. Nothing is lost by waiting — a server that never
/// settles is reported when the watcher's deadline expires.
fn claude_startup_mcp_verdict(server: &Value) -> ClaudeStartupMcpVerdict {
    let name = server
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("<unnamed>");
    let status = server
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status.eq_ignore_ascii_case("connected") {
        return ClaudeStartupMcpVerdict::Connected;
    }
    let detail = ["error", "message", "failureReason"]
        .into_iter()
        .find_map(|key| server.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|detail| !detail.is_empty());
    if status.eq_ignore_ascii_case("failed") {
        return ClaudeStartupMcpVerdict::Unusable(match detail {
            Some(detail) => format!("MCP server '{name}' failed to start: {detail}"),
            None => format!("MCP server '{name}' failed to start."),
        });
    }
    if status.eq_ignore_ascii_case("needs-auth") {
        return ClaudeStartupMcpVerdict::Unusable(format!(
            "MCP server '{name}' needs to be authorized before its tools can be used."
        ));
    }
    if status.eq_ignore_ascii_case("disabled") {
        return ClaudeStartupMcpVerdict::Unusable(format!(
            "MCP server '{name}' is configured in Tyde but disabled in Claude Code, so its tools \
             are not available."
        ));
    }
    ClaudeStartupMcpVerdict::Connecting
}

fn claude_startup_mcp_is_required(name: &str) -> bool {
    matches!(
        name,
        "tyde-config"
            | "tyde-debug"
            | "tyde-agent-control"
            | "tyde-agent-await"
            | "tyde-review-feedback"
            | "tyde-tychat"
    )
}

/// Tool names that indicate a sub-agent spawn in Claude Code.
const SUBAGENT_TOOL_NAMES: &[&str] = &["Task", "Agent"];
const DELEGATION_TOOL_NAMES: &[&str] = &[
    "Agent",
    "Task",
    "Workflow",
    "SendMessage",
    "TeamCreate",
    "TeamDelete",
];

fn is_subagent_tool_name(name: &str) -> bool {
    SUBAGENT_TOOL_NAMES.contains(&name)
}

/// Extract `parent_tool_use_id` from a Claude Code stream-json event.
/// Returns `None` for root-level events, `Some(id)` for sub-agent events.
fn extract_parent_tool_use_id(value: &Value) -> Option<&str> {
    value
        .get("parent_tool_use_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn route_subagent_event(
    streams: &mut HashMap<String, SubAgentStream>,
    parent_id: &str,
    value: &Value,
) -> Result<(), String> {
    let Some(stream) = streams.get_mut(parent_id) else {
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Err(format!(
            "Claude child event could not be routed: parent_tool_use_id={parent_id}, event_type={event_type}"
        ));
    };
    consume_subagent_event(stream, value);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubAgentCorrelation {
    Live,
    Orphaned,
    Unowned,
}

fn classify_subagent_correlation(
    streams: &HashMap<String, SubAgentStream>,
    known_subagent_ids: &HashSet<String>,
    parent_id: &str,
) -> SubAgentCorrelation {
    if streams.contains_key(parent_id) {
        SubAgentCorrelation::Live
    } else if known_subagent_ids.contains(parent_id) {
        SubAgentCorrelation::Orphaned
    } else {
        SubAgentCorrelation::Unowned
    }
}

fn handle_correlated_subagent_event(
    streams: &mut HashMap<String, SubAgentStream>,
    known_subagent_ids: &HashSet<String>,
    parent_emitter: &TurnEmitter,
    parent_id: &str,
    value: &Value,
) {
    match classify_subagent_correlation(streams, known_subagent_ids, parent_id) {
        SubAgentCorrelation::Live => {
            route_subagent_event(streams, parent_id, value)
                .expect("live Claude child correlation must route");
        }
        SubAgentCorrelation::Orphaned => {
            let event_type = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let message = format!(
                "Claude child event arrived after its stream closed: parent_tool_use_id={parent_id}, event_type={event_type}"
            );
            tracing::error!("{message}");
            parent_emitter.subprocess_stderr(&message);
        }
        SubAgentCorrelation::Unowned => {
            let event_type = value
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            tracing::debug!(
                parent_tool_use_id = parent_id,
                event_type,
                "ignoring correlated Claude frame not owned by a sub-agent"
            );
        }
    }
}

/// Whether a Task/Agent tool_use block requested background execution.
fn extract_run_in_background(block: &Value) -> Option<bool> {
    block
        .get("input")
        .and_then(|input| input.get("run_in_background"))
        .and_then(Value::as_bool)
}

fn claude_subagent_execution(run_in_background: Option<bool>) -> SubAgentExecution {
    match run_in_background {
        Some(false) => SubAgentExecution::Foreground,
        Some(true) | None => SubAgentExecution::Background,
    }
}

/// Extract sub-agent spawn info from a tool_use content block.
fn extract_spawn_description(input: Option<&Value>) -> String {
    let Some(input) = input else {
        return String::new();
    };

    for key in ["prompt", "task", "instruction", "message", "description"] {
        if let Some(text) = input.get(key).and_then(extract_reasoning_text) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }

    String::new()
}

fn extract_spawn_info(block: &Value) -> Option<(String, String, String, String)> {
    let name = block.get("name").and_then(Value::as_str)?;
    if !is_subagent_tool_name(name) {
        return None;
    }
    let id = block.get("id").and_then(Value::as_str)?.to_string();
    let input = block.get("input");
    let description = extract_spawn_description(input);
    let agent_type = input
        .and_then(|i| i.get("subagent_type").or(i.get("name")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // Prefer the short "description" field (3-5 word label) as the display name,
    // falling back to subagent_type or the tool name.
    let agent_name = input
        .and_then(|i| i.get("description"))
        .and_then(Value::as_str)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if !agent_type.is_empty() {
                agent_type.clone()
            } else {
                name.to_string()
            }
        });
    Some((id, agent_name, description, agent_type))
}

#[derive(Default)]
struct PersistentStdoutTurnState {
    active_turn_id: Option<u64>,
    base_message_id: String,
    current_message_id: String,
    context_window: Option<u64>,
    context_window_model: Option<String>,
    summary: ClaudeStdoutSummary,
    segment: SegmentState,
    /// The CLI is between a run's `init` and its `result`.
    run_active: bool,
}

impl PersistentStdoutTurnState {
    fn end_turn(&mut self) {
        self.segment = SegmentState::default();
        self.active_turn_id = None;
        self.base_message_id.clear();
        self.current_message_id.clear();
    }
}

async fn sync_persistent_background_activity(
    inner: &ClaudeInner,
    subagent_streams: &HashMap<String, SubAgentStream>,
    workflow_runs: &HashMap<String, WorkflowRunEntry>,
) {
    let bash_active = {
        let registry = inner
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned");
        registry.owner_active
            && registry.entries.values().any(|entry| {
                entry.state.status == BackgroundTaskStatus::Running
                    && entry.execution_mode == Some(ToolExecutionMode::Background)
            })
    };
    let subagent_active = subagent_streams.values().any(|stream| {
        matches!(
            stream.execution,
            SubAgentExecution::Background | SubAgentExecution::Unknown
        )
    });
    let workflow_active = workflow_runs
        .values()
        .any(|entry| entry.state.status == WorkflowRunStatus::Running);
    let active = bash_active || subagent_active || workflow_active;
    if inner.set_background_work_active(active) && !active {
        inner.emit_idle_if_no_active_turn().await;
    }
}

async fn read_claude_stdout_persistent(
    stdout: ChildStdout,
    inner: Arc<ClaudeInner>,
    stdin: ClaudeStdinWriter,
    mut turn_jobs: mpsc::UnboundedReceiver<ClaudeTurnJob>,
    process_generation: u64,
) {
    let mut turn_state = PersistentStdoutTurnState::default();
    let mut native_catalog_failure = None;
    let mut lines = BufReader::new(stdout).lines();
    let mut subagent_streams: HashMap<String, SubAgentStream> = HashMap::new();
    let mut pending_subagent_prompts: HashMap<u64, PendingSubAgentPrompt> = HashMap::new();
    let mut ledger = SubAgentLedger::default();
    let mut local_agent_tasks: HashMap<String, String> = HashMap::new();
    // Keyed by task_id; lives at loop scope (not per-turn) because a
    // workflow's task frames keep arriving after its turn completes.
    let mut workflow_runs: HashMap<String, WorkflowRunEntry> = HashMap::new();
    let mut recent_system_subtypes = DroppedTurnStartLog::default();
    // Frames held back while skill verification is still Pending. The `init`
    // frame arrives at the head of the CLI's response to the first user
    // message, so anything the model says can reach this reader *before* Tyde
    // knows whether the session has the skills it was configured with. Holding
    // them a beat keeps the skill notice ahead of the output it is about.
    //
    // Every exit from the hold releases these frames, including the ones that
    // report a gap: the output is the model's answer either way, and a skill
    // Tyde could not expose is not a reason to make the user's turn vanish.
    let mut held_back: Vec<Value> = Vec::new();
    // Held-back frames are bounded in both count and size. A CLI that streams a
    // long answer and never reports would otherwise grow this without limit,
    // turning a verification problem into a memory problem.
    let mut held_back_bytes: usize = 0;
    // Frames still to process. Normally one line at a time, but a flush after
    // verification pushes the held-back frames back to the front, so replay
    // reuses exactly the same handling as live frames.
    let mut queue: std::collections::VecDeque<Value> = std::collections::VecDeque::new();

    loop {
        let value = match queue.pop_front() {
            Some(value) => value,
            None => {
                let line = loop {
                    tokio::select! {
                        biased;
                        Some(job) = turn_jobs.recv() => job(Arc::clone(&inner)).await,
                        line = lines.next_line() => break line,
                    }
                };
                let Ok(Some(line)) = line else {
                    // EOF. A session that never confirmed its skills says so —
                    // unless the user cancelled, in which case this is the
                    // cancel taking effect and blaming the skills would be
                    // wrong.
                    if inner.skills_awaiting_verification() {
                        if inner.active_turn_is_interrupted().await {
                            inner.abandon_skill_verification_for_cancelled_turn().await;
                        } else {
                            inner
                                .report_skill_gap(
                                    &inner.current_skill_failure_target().await,
                                    "Claude exited before reporting which skills it loaded, so \
                                     Tyde could not confirm this session had them.",
                                    true,
                                )
                                .await;
                        }
                    }
                    inner
                        .fail_resume_bootstrap(
                            process_generation,
                            "Claude CLI exited before its resume bootstrap reached a terminal result",
                        )
                        .await;
                    // Release anything still held: it is output the user has
                    // not seen yet, and this is the last chance to show it. The
                    // next pass finds the buffer empty and leaves.
                    if !held_back.is_empty() {
                        for held in held_back.drain(..).rev() {
                            queue.push_front(held);
                        }
                        held_back_bytes = 0;
                        continue;
                    }
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(value) => value,
                    Err(_) => {
                        tracing::warn!("Non-JSON line from Claude CLI: {trimmed}");
                        continue;
                    }
                }
            }
        };

        if tracing::enabled!(target: "tyde_claude_usage_diagnostic", tracing::Level::INFO) {
            inner
                .usage_diagnostic_reader_step
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            trace_claude_usage_reader_frame(&inner, &value);
        }

        if inner
            .state
            .with(|state| state.workspace_relocation_in_flight)
            .await
        {
            // Resolved before the macro: inside it, `Value` names `tracing`'s
            // own field trait rather than `serde_json::Value`.
            let frame_type = value.get("type").and_then(Value::as_str);
            let subtype = value.get("subtype").and_then(Value::as_str);
            tracing::debug!(
                frame_type,
                subtype,
                "Claude frame during workspace relocation"
            );
        }
        match value.get("type").and_then(Value::as_str) {
            Some("result") => turn_state.run_active = false,
            Some("system") if value.get("subtype").and_then(Value::as_str) == Some("init") => {
                turn_state.run_active = true;
            }
            _ => {}
        }
        if value.get("type").and_then(Value::as_str) == Some("result")
            && let Some(completion) = inner
                .state
                .with(|state| state.workspace_cwd_result.take())
                .await
        {
            let empty_success = value.get("subtype").and_then(Value::as_str) == Some("success")
                && value.get("is_error").and_then(Value::as_bool) == Some(false)
                && extract_result_error(&value).is_none()
                && value
                    .get("result")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.trim().is_empty());
            tracing::info!(empty_success, "Claude workspace control terminal received");
            let outcome = if empty_success {
                Ok(())
            } else {
                Err(
                    "Claude emitted a non-metadata result during a workspace control exchange"
                        .to_owned(),
                )
            };
            let _ = completion.send(outcome);
            if empty_success {
                continue;
            }
        }
        // Control *responses* are the only inbound traffic that must flow
        // before verification: the `initialize` handshake Tyde itself issued is
        // answered this way, and blocking it would stall the CLI before it
        // could ever emit an `init` frame.
        if route_control_response(&value, &inner, process_generation).await {
            if !turn_state.run_active
                && let Some(outcome_tx) = inner.take_outcome_of_withdrawn_turn().await
            {
                // Nothing is left for the CLI to run, so no `result` follows.
                let _ = outcome_tx.send(TurnOutcome::Cancelled {
                    summary: std::mem::take(&mut turn_state.summary),
                });
                turn_state.end_turn();
            }
            continue;
        }
        // Progress of messages sent with a uuid. `result` carries the same
        // accounting in the order the turn needs it.
        if value.get("type").and_then(Value::as_str) == Some("command_lifecycle") {
            continue;
        }
        if let Err(error) = inner
            .record_native_tool_catalog(process_generation, &value)
            .await
        {
            inner.state.with(|state| state.closing = true).await;
            inner
                .fail_resume_bootstrap(process_generation, &error)
                .await;
            tracing::error!(
                process_generation,
                "Claude native tool catalog verification failed"
            );
            inner.emit_error(&error);
            native_catalog_failure = Some(error);
            break;
        }
        inner.observe_process_metadata(&value).await;
        tracing::debug!(
            process_generation,
            frame_type = value
                .get("type")
                .and_then(|field| field.as_str())
                .unwrap_or(""),
            frame_subtype = value
                .get("subtype")
                .and_then(|field| field.as_str())
                .unwrap_or(""),
            has_session_id = value.get("session_id").is_some(),
            has_result_text = value
                .get("result")
                .and_then(|field| field.as_str())
                .is_some_and(|text| !text.is_empty()),
            "received Claude CLI frame"
        );
        if let Some(update) = claude_init_frame_slash_commands(&value) {
            inner.record_init_slash_commands(update).await;
        }
        if let Some(reported) = claude_init_frame_skills(&value) {
            inner.record_skill_init_frame(reported).await;
        }
        if value.get("type").and_then(Value::as_str) == Some("rate_limit_event") {
            inner.handle_passive_capacity(&value).await;
        }
        if inner
            .quarantine_resume_bootstrap_frame(process_generation, &value)
            .await
        {
            continue;
        }

        // A cancelled turn is checked before anything below can call this a
        // skill problem. The user stopping a turn is not the skills failing,
        // and the terminal frames that follow a cancel must report cancellation.
        if inner.skills_awaiting_verification() && inner.active_turn_is_interrupted().await {
            inner.abandon_skill_verification_for_cancelled_turn().await;
            // Requeued behind the frames it followed, and only once the hold is
            // actually over — re-queuing a frame that would take this branch
            // again is a spin, not a replay.
            if !inner.skills_awaiting_verification() {
                release_held_frames(
                    &mut held_back,
                    &mut held_back_bytes,
                    &mut queue,
                    Some(value),
                );
                continue;
            }
        }

        // Inbound control *requests* — permission prompts, ExitPlanMode,
        // AskUserQuestion — are turn-time actions that carry a request id the
        // CLI is blocking on, so they can never be buffered: holding one is a
        // hang. The real protocol does not send them before the `init` frame,
        // so one arriving here means the frame is not coming. Settle
        // verification with a notice and answer the request, rather than
        // leaving the CLI blocked on a reply that will never come.
        if inner.skills_awaiting_verification()
            && value.get("type").and_then(Value::as_str) == Some("control_request")
        {
            let subtype = value
                .pointer("/request/subtype")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            inner
                .report_skill_gap(
                    &inner.current_skill_failure_target().await,
                    &format!(
                        "Claude asked Tyde to act on a '{subtype}' control request before \
                         reporting which skills it loaded, so Tyde could not confirm this \
                         session had them."
                    ),
                    true,
                )
                .await;
            if !inner.skills_awaiting_verification() {
                release_held_frames(
                    &mut held_back,
                    &mut held_back_bytes,
                    &mut queue,
                    Some(value),
                );
                continue;
            }
            // The settle was declined — a cancel or a newer process won the
            // race. Fall through and answer the request regardless: the CLI is
            // blocked on a reply, and leaving it blocked is the one outcome
            // worse than answering under an unconfirmed skill set.
        }

        if handle_exit_plan_mode_control_request(&value, &inner, &mut turn_state, &stdin).await {
            continue;
        }
        if handle_ask_user_question_control_request(&value, &inner, &mut turn_state, &stdin).await {
            continue;
        }
        if respond_to_control_request(&value, &stdin).await {
            continue;
        }

        // The `init` frame lists the skills the CLI actually loaded. It is not
        // `continue`d: the frame still flows to the per-turn reducer.
        if let Some(update) = claude_init_frame_slash_commands(&value) {
            inner.record_init_slash_commands(update).await;
        }
        if let Some(reported) = claude_init_frame_skills(&value) {
            inner.record_skill_init_frame(reported).await;
            // Settled — whether every skill arrived or some did not. Everything
            // held back is genuine output either way, and it arrived *before*
            // this frame, so it goes in front of it and this frame is requeued
            // behind: true arrival order rather than letting the settling frame
            // overtake the output it settled. Guarded on a non-empty buffer so
            // the requeued frame cannot loop through here forever.
            if !held_back.is_empty() && !inner.skills_awaiting_verification() {
                release_held_frames(
                    &mut held_back,
                    &mut held_back_bytes,
                    &mut queue,
                    Some(value),
                );
                continue;
            }
        }
        if inner.skills_awaiting_verification() {
            // A terminal frame while still unverified means the confirmation is
            // never coming. Say so, then let the frame through: this is the end
            // of the user's turn, and swallowing it would strand the turn.
            if claude_frame_is_turn_terminal(&value) {
                inner
                    .report_skill_gap(
                        &inner.current_skill_failure_target().await,
                        "Claude finished its turn without reporting which skills it loaded, so \
                         Tyde could not confirm this session had them.",
                        true,
                    )
                    .await;
                if !inner.skills_awaiting_verification() {
                    release_held_frames(
                        &mut held_back,
                        &mut held_back_bytes,
                        &mut queue,
                        Some(value),
                    );
                    continue;
                }
                // Settle declined by a racing cancel or a newer process. Hold
                // this frame with the rest rather than re-queueing it into the
                // same branch; EOF releases the buffer.
                held_back_bytes += value.to_string().len();
                held_back.push(value);
                continue;
            }
            let frame_bytes = value.to_string().len();
            if held_back.len() + 1 > CLAUDE_HELD_BACK_FRAME_LIMIT
                || held_back_bytes + frame_bytes > CLAUDE_HELD_BACK_BYTE_LIMIT
            {
                // The buffer is a courtesy — it keeps the notice ahead of the
                // output it describes — and it is not worth unbounded memory or
                // a stalled stream. Stop holding, say why, and let the output
                // flow from here on.
                inner
                    .report_skill_gap(
                        &inner.current_skill_failure_target().await,
                        &format!(
                            "Claude produced more than {} frames or {} bytes of output without \
                             reporting which skills it loaded, so Tyde could not confirm this \
                             session had them.",
                            CLAUDE_HELD_BACK_FRAME_LIMIT, CLAUDE_HELD_BACK_BYTE_LIMIT
                        ),
                        true,
                    )
                    .await;
                // Released unconditionally: the bound has to hold whether or not
                // the settle took, and an empty buffer means the requeued frame
                // is under the limit next time round rather than back here.
                release_held_frames(
                    &mut held_back,
                    &mut held_back_bytes,
                    &mut queue,
                    Some(value),
                );
                continue;
            }
            held_back_bytes += frame_bytes;
            held_back.push(value);
            continue;
        }

        // Arm before the task handlers below consume the frame. A completing
        // task is what makes the CLI wake the model, so this has to see the
        // notification whether it belongs to a workflow or a background task.
        let arms_cli_wake = {
            let background_tasks = inner
                .background_tasks
                .lock()
                .expect("Claude background task mutex poisoned");
            claude_frame_arms_cli_wake(&value, &background_tasks)
        };
        if arms_cli_wake {
            inner.arm_cli_wake();
        }
        recent_system_subtypes.observe(&value);
        if value.get("type").and_then(Value::as_str) == Some("system")
            && value.get("subtype").and_then(Value::as_str) == Some("api_retry")
        {
            eprintln!("TYDE CLAUDE RAW API RETRY frame={value}");
        }

        if handle_workflow_task_frame(&value, &mut workflow_runs, &inner) {
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
            continue;
        }
        let handled_background_task = inner.handle_background_task_frame(&value, &subagent_streams);
        if handled_background_task {
            finalize_ready_background_subagents(&mut subagent_streams, &mut ledger.parked);
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
            continue;
        }

        let subagent_emitter = inner
            .state
            .with(|state| state.subagent_emitter.clone())
            .await;

        if value.get("type").and_then(Value::as_str) == Some("rate_limit_event") {
            inner.handle_passive_capacity(&value).await;
            continue;
        }

        if let Some(ref emitter) = subagent_emitter {
            confirm_subagent_spawns(
                &value,
                emitter.as_ref(),
                &inner,
                &mut turn_state,
                &mut subagent_streams,
                &mut ledger,
            )
            .await;
            ledger.known.extend(subagent_streams.keys().cloned());
        }
        observe_local_agent_task_usage(
            &inner,
            &value,
            &mut local_agent_tasks,
            &mut subagent_streams,
        );
        if subagent_emitter.is_some() {
            // A background sub-agent completes via `task_notification`, which
            // arrives on the parent stream after the parent's turn `result`.
            // Handle it pre-gate so it lands even with no active turn.
            finalize_background_subagent_completion(
                &value,
                &mut subagent_streams,
                &mut ledger.parked,
            );
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
        }

        if let Some(parent_id) = extract_parent_tool_use_id(&value) {
            handle_correlated_subagent_event(
                &mut subagent_streams,
                &ledger.known,
                &inner.emitter,
                parent_id,
                &value,
            );
            {
                let mut background_tasks = inner
                    .background_tasks
                    .lock()
                    .expect("Claude background task mutex poisoned");
                refresh_unresolved_background_tasks(
                    &value,
                    &mut background_tasks,
                    &inner.emitter,
                    &subagent_streams,
                );
            }
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
            continue;
        }

        let mut owned = prepare_persistent_stdout_turn(&inner, &mut turn_state).await;
        if owned.is_none() && inner.await_replacement_turn().await {
            owned = prepare_persistent_stdout_turn(&inner, &mut turn_state).await;
        }
        let (turn_id, model_hint, owner) = match owned {
            Some(turn) => turn,
            None => {
                // No user-initiated turn is active, yet the CLI is emitting
                // fresh turn content. That happens when a completed
                // background task wakes the model: the launching turn's
                // `result` already landed, then a new init + assistant +
                // `result` sequence arrives. It is the model's own turn —
                // it can call tools, not just narrate — so adopt it rather
                // than drop it. The wake token is what separates this from
                // a stray frame trailing a finished turn.
                if !is_cli_turn_start_event(&value) {
                    recent_system_subtypes.warn_once_on_dropped_frame(&value);
                    continue;
                }
                if !inner.has_pending_cli_wake() {
                    recent_system_subtypes.warn_once_on_dropped_turn_start(&value);
                    continue;
                }
                tracing::info!(
                    frame_type = value.get("type").and_then(|field| field.as_str()),
                    frame_subtype = value.get("subtype").and_then(|field| field.as_str()),
                    cli_wake = inner.has_pending_cli_wake(),
                    "Adopting Claude native continuation"
                );
                if inner.begin_cli_initiated_turn().await.is_none() {
                    // The finished turn is still installed because its
                    // finalizer runs concurrently. Wait for the hand-off:
                    // the CLI can deliver every frame of the wake burst
                    // inside that window, so retrying on the next frame is
                    // not enough to save the turn.
                    if !inner
                        .await_active_turn_quiesced(CLAUDE_WAKE_QUIESCE_WAIT)
                        .await
                        || inner.begin_cli_initiated_turn().await.is_none()
                    {
                        // The wake could not be adopted even after waiting
                        // for the hand-off. Leave the token armed so a
                        // later frame can retry, but make this failure mode
                        // visible.
                        tracing::warn!(
                            wait_secs = CLAUDE_WAKE_QUIESCE_WAIT.as_secs(),
                            "could not open a turn for a Claude wake; the previous turn \
                                 did not hand off in time or the backend is closing"
                        );
                        continue;
                    }
                }
                inner.take_pending_cli_wake();
                match prepare_persistent_stdout_turn(&inner, &mut turn_state).await {
                    Some(turn) => turn,
                    None => continue,
                }
            }
        };

        if matches!(owner, ClaudeTurnOwner::Compaction(_)) {
            inner.observe_compaction_frame(turn_id, &value).await;
            if value.get("type").and_then(Value::as_str) == Some("result") {
                turn_state.active_turn_id = None;
                turn_state.base_message_id.clear();
                turn_state.current_message_id.clear();
                let _ = inner
                    .finish_compaction(
                        turn_id,
                        BackendCompactionFailureKind::ProtocolViolation,
                        None,
                        false,
                    )
                    .await;
            }
            continue;
        }

        let interrupt_requested = inner.active_turn_interrupted(turn_id).await;
        if subagent_emitter.is_some() {
            detect_subagent_completions(&value, &inner, &mut subagent_streams).await;
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
        }
        consume_claude_stream_value_with_interrupt(
            &value,
            &mut turn_state.summary,
            &mut turn_state.segment,
            &inner,
            &turn_state.base_message_id,
            &mut turn_state.current_message_id,
            interrupt_requested,
        );
        flush_ready_workflow_snapshots(&mut workflow_runs, &inner.emitter);
        if subagent_emitter.is_some() {
            record_subagent_spawn_requests(
                &value,
                &mut pending_subagent_prompts,
                &mut ledger.pending_spawns,
            );
            refine_confirmed_subagent_spawns(&mut subagent_streams, &mut ledger.pending_spawns);
            finalize_ready_background_subagents(&mut subagent_streams, &mut ledger.parked);
            ledger.known.extend(subagent_streams.keys().cloned());
            sync_persistent_background_activity(&inner, &subagent_streams, &workflow_runs).await;
        }
        {
            let mut background_tasks = inner
                .background_tasks
                .lock()
                .expect("Claude background task mutex poisoned");
            refresh_unresolved_background_tasks(
                &value,
                &mut background_tasks,
                &inner.emitter,
                &subagent_streams,
            );
        }

        if value.get("type").and_then(Value::as_str) == Some("result") {
            flush_pending_tool_uses_with_fallback(&mut turn_state.summary, &mut turn_state.segment);
            flush_ready_workflow_snapshots(&mut workflow_runs, &inner.emitter);
            if turn_state.summary.result_context_window.is_some() {
                turn_state.context_window = turn_state.summary.result_context_window;
                turn_state.context_window_model = turn_state.summary.context_window_model.clone();
            }
            let interrupted = inner.active_turn_interrupted(turn_id).await;
            let (outcome_tx, unaccounted) = match inner.settle_result(turn_id, &value).await {
                ClaudeResultSettlement::Ended(outcome_tx) => (outcome_tx, false),
                ClaudeResultSettlement::Unaccounted(outcome_tx) => (outcome_tx, true),
                ClaudeResultSettlement::MessagesUnread => {
                    continue_turn_past_result(&inner, &mut turn_state, &value, turn_id, model_hint)
                        .await;
                    continue;
                }
            };
            let summary = std::mem::take(&mut turn_state.summary);
            turn_state.end_turn();
            let outcome = if unaccounted {
                TurnOutcome::Failed {
                    summary,
                    error: "This version of Claude Code did not report whether it read the message sent during this turn. Update Claude Code, then send the message again.".to_owned(),
                }
            } else {
                claude_result_turn_outcome(&value, summary, model_hint, interrupted)
            };
            if let Some(outcome_tx) = outcome_tx {
                let _ = outcome_tx.send(outcome);
            }
        }
    }

    for (_tool_use_id, mut stream) in subagent_streams.drain() {
        finalize_subagent_stream(&mut stream, SubAgentFinalOutcome::default());
    }
    inner.set_background_work_active(false);

    fail_pending_control_waiters(&inner, process_generation, "Claude CLI process exited").await;
    // Dropping the runtime aborts this task, so it is held until the end.
    let (exited, active_turn_id) = inner.release_exited_process(process_generation).await;
    'exited: {
        let Some(turn_id) = active_turn_id else {
            break 'exited;
        };
        if matches!(
            inner.active_turn_owner(turn_id).await,
            Some(ClaudeTurnOwner::Compaction(_))
        ) {
            let _ = inner
                .finish_compaction(
                    turn_id,
                    BackendCompactionFailureKind::TransportClosed,
                    Some("Claude process exited before returning a compaction result".to_string()),
                    false,
                )
                .await;
            break 'exited;
        }
        if turn_state.active_turn_id.is_some() {
            flush_pending_tool_uses_with_fallback(&mut turn_state.summary, &mut turn_state.segment);
        }
        let summary = std::mem::take(&mut turn_state.summary);
        let interrupted = inner.active_turn_interrupted(turn_id).await;
        let outcome = if interrupted {
            TurnOutcome::Cancelled { summary }
        } else {
            TurnOutcome::Failed {
                summary,
                error: native_catalog_failure.unwrap_or_else(|| {
                    "Claude process exited before returning a result".to_string()
                }),
            }
        };
        inner
            .complete_active_turn_with_outcome(turn_id, outcome)
            .await;
    }
    // Jobs queued behind the exit run here, still ordered after it; once the
    // queue is closed, later jobs run on their callers.
    turn_jobs.close();
    while let Some(job) = turn_jobs.recv().await {
        job(Arc::clone(&inner)).await;
    }
    drop(exited);
}

/// Whether a frame is the kind of completion that makes the CLI wake the
/// model and run a turn of its own. Foreground Bash notifications do not
/// qualify because the model is already waiting for their result. A task owned
/// by a sub-agent wakes that sub-agent's stream, not the root, so anything
/// carrying a parent tool id is excluded. Status strings are deliberately not
/// matched: an unrecognized one must not silently cost us the wake turn.
fn claude_frame_arms_cli_wake(value: &Value, background_tasks: &BackgroundTaskRegistry) -> bool {
    if value.get("type").and_then(Value::as_str) != Some("system")
        || value.get("subtype").and_then(Value::as_str) != Some("task_notification")
        || background_task_parent_tool_use_id(value).is_some()
    {
        return false;
    }
    let Some(task_id) = value
        .get("task_id")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
    else {
        return true;
    };
    background_tasks
        .entries
        .get(&task_id)
        .is_none_or(|entry| entry.execution_mode == Some(ToolExecutionMode::Background))
}

/// Whether a parent-stream frame (already excluded from sub-agent routing)
/// marks the start of fresh turn content. Deliberately excludes lone `result`
/// and `user` frames so a stray terminal frame never spawns an empty turn.
/// This is only the frame *shape*: adoption also requires an armed wake token.
fn is_cli_turn_start_event(value: &Value) -> bool {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match event_type {
        "assistant" | "stream_event" | "event" => true,
        // set_cwd also emits init metadata followed by an empty success result.
        // Only actual model output (or a failure) can open an unsolicited turn.
        "system" => false,
        "result" => {
            value.get("is_error").and_then(Value::as_bool) == Some(true)
                || value.get("subtype").and_then(Value::as_str) == Some("error")
                || value
                    .get("result")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        }
        other => is_stream_event_type(other),
    }
}

/// Bounded record of the `system` subtypes seen since the last turn-terminal
/// frame, so that dropping turn-start content without an armed wake token is
/// reported *with the trigger that preceded it*. A dropped wake is roughly
/// eight frames, so this warns once per burst rather than once per frame:
/// the silent `continue` that this replaces is why the original regression
/// went unnoticed for six weeks.
#[derive(Default)]
struct DroppedTurnStartLog {
    recent: VecDeque<String>,
    warned: bool,
    warned_non_start: bool,
}

impl DroppedTurnStartLog {
    const RECENT_LIMIT: usize = 6;

    fn observe(&mut self, value: &Value) {
        if value.get("type").and_then(Value::as_str) == Some("result") {
            self.recent.clear();
            self.warned = false;
            self.warned_non_start = false;
            return;
        }
        if value.get("type").and_then(Value::as_str) != Some("system") {
            return;
        }
        let Some(subtype) = value.get("subtype").and_then(Value::as_str) else {
            return;
        };
        if self.recent.len() == Self::RECENT_LIMIT {
            self.recent.pop_front();
        }
        self.recent.push_back(subtype.to_string());
    }

    fn warn_once_on_dropped_turn_start(&mut self, value: &Value) {
        if self.warned {
            return;
        }
        self.warned = true;
        // Resolved before the macro: inside it, `Value` names `tracing`'s own
        // field trait rather than `serde_json::Value`.
        let frame_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        tracing::warn!(
            frame_type,
            recent_system_subtypes = ?self.recent,
            "dropping Claude turn-start content with no active turn and no armed wake \
             trigger; if this is a real CLI wake, its trigger is not yet recognized"
        );
    }

    /// Frames that are not turn-start shaped and arrive with no turn to own
    /// them are discarded. Most are inert, but a `user` (tool_result) or
    /// `result` frame landing here means a wake turn was missed upstream and
    /// its remainder is being thrown away — the same shape as the regression
    /// this module exists to prevent, so it must not be silent either.
    fn warn_once_on_dropped_frame(&mut self, value: &Value) {
        if self.warned_non_start {
            return;
        }
        self.warned_non_start = true;
        let frame_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
        tracing::warn!(
            frame_type,
            subtype,
            recent_system_subtypes = ?self.recent,
            "discarding a Claude frame with no turn to own it"
        );
    }
}

async fn prepare_persistent_stdout_turn(
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
) -> Option<(u64, Option<String>, ClaudeTurnOwner)> {
    let (turn_id, model_hint, owner, message_generation_usage) = inner
        .state
        .with(|state| {
            let active = state.active_turn.as_ref()?;
            let owner = active.owner.clone();
            // A user turn that has already handed off its outcome is finished;
            // the finalizer that clears it runs concurrently with this reader,
            // so without this check a wake turn arriving inside that window
            // would be consumed against a message id the finalizer has
            // already closed. Compaction turns have no user outcome channel
            // and remain routable until their correlated terminal frame is
            // observed.
            if matches!(owner, ClaudeTurnOwner::User) {
                active.outcome_tx.as_ref()?;
            }
            Some((
                active.id,
                state.model.clone(),
                owner,
                state.message_generation_usage.clone(),
            ))
        })
        .await?;
    if turn_state.active_turn_id != Some(turn_id) {
        let generation = inner
            .message_usage_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        let base_message_id = format!("claude-msg-{turn_id}");
        turn_state.active_turn_id = Some(turn_id);
        turn_state.base_message_id = base_message_id.clone();
        turn_state.current_message_id = base_message_id;
        turn_state.summary = ClaudeStdoutSummary {
            turn_id: Some(turn_id),
            message_usage_generation: Some(generation),
            message_usage_carry: message_generation_usage
                .filter(|(previous, _)| *previous == generation)
                .map(|(_, usage)| usage),
            model: turn_state.context_window_model.clone(),
            result_context_window: turn_state.context_window,
            context_window_model: turn_state.context_window_model.clone(),
            ..ClaudeStdoutSummary::default()
        };
        turn_state.segment = SegmentState::default();
    }

    Some((turn_id, model_hint, owner))
}

/// Close out a CLI run that left some of the turn's messages unread, and ready
/// the same turn for the run that answers them.
async fn continue_turn_past_result(
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
    value: &Value,
    turn_id: u64,
    model_hint: Option<String>,
) {
    tracing::info!(
        turn_id,
        "Claude finished a run with messages of this turn unread"
    );
    let mut summary = std::mem::take(&mut turn_state.summary);
    let segment_index = turn_state.segment.segment_index;
    let turn_usage = inner
        .normalize_usage_for_turn(summary.result_turn_usage.clone())
        .await;
    inner
        .emit_terminal_phase_or_placeholder(
            &mut summary,
            ClaudeTerminalPhaseOptions {
                turn_id,
                model_hint: model_hint.clone(),
                turn_usage,
                cancelled: false,
            },
        )
        .await;
    let context_usage_sequence = summary.context_usage_sequence;
    if let TurnOutcome::Failed { error, .. } =
        claude_result_turn_outcome(value, summary, model_hint, false)
        && !inner.active_turn_interrupted(turn_id).await
    {
        inner.emit_error(&error);
    }
    // Usage already published for this turn carries into the next run through
    // the working generation they share.
    turn_state.end_turn();
    prepare_persistent_stdout_turn(inner, turn_state).await;
    turn_state.summary.context_usage_sequence = context_usage_sequence;
    turn_state.segment.segment_index = segment_index;
}

fn claude_result_turn_outcome(
    value: &Value,
    summary: ClaudeStdoutSummary,
    model_hint: Option<String>,
    interrupted: bool,
) -> TurnOutcome {
    if interrupted {
        return TurnOutcome::Cancelled { summary };
    }

    let is_error = value
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || value.get("subtype").and_then(Value::as_str) == Some("error");
    if is_error {
        let error = summary
            .error_message()
            .or_else(|| extract_result_error(value))
            .unwrap_or_else(|| "Claude returned an error result".to_string());
        return TurnOutcome::Failed { summary, error };
    }

    TurnOutcome::Completed {
        summary,
        model_hint,
    }
}

async fn route_control_response(
    value: &Value,
    inner: &ClaudeInner,
    process_generation: u64,
) -> bool {
    if value.get("type").and_then(Value::as_str) != Some("control_response") {
        return false;
    }
    let Some(request_id) = control_response_request_id(value) else {
        tracing::warn!("Ignoring Claude control_response without request_id: {value}");
        return true;
    };
    let result = if control_response_is_success(value) {
        Ok(value
            .get("response")
            .and_then(|response| response.get("response"))
            .cloned()
            .unwrap_or(Value::Null))
    } else {
        Err(control_response_error(value))
    };
    let waiter_id = request_id.clone();
    let waiter = inner
        .state
        .with(move |state| {
            if state
                .control_waiters
                .get(&waiter_id)
                .is_some_and(|waiter| waiter.generation == process_generation)
            {
                state.control_waiters.remove(&waiter_id)
            } else {
                None
            }
        })
        .await;
    if let Some(waiter) = waiter {
        match waiter.reply {
            ClaudeControlReply::Caller(reply) => {
                let _ = reply.send(result);
            }
            ClaudeControlReply::Detach { tool_use_id } => {
                let detached = matches!(
                    &result,
                    Ok(receipt) if receipt.get("backgrounded").and_then(Value::as_bool) == Some(true)
                );
                // Settled here, in stdout order: a child that finished first has
                // closed its card, and the interrupt has not closed any yet.
                if !detached && inner.emitter.has_pending_tool_request(&tool_use_id) {
                    tracing::error!(?result, "Claude did not detach a child from its turn");
                    inner.emit_error("Claude stopped a running sub-agent along with this turn.");
                }
            }
            ClaudeControlReply::Withdraw { message_uuid } => {
                let withdrawn = match result {
                    Ok(receipt) => receipt.get("cancelled").and_then(Value::as_bool) == Some(true),
                    Err(error) => {
                        tracing::error!(error, "Claude did not withdraw an unread message");
                        inner.emit_error(
                            "Claude could not withdraw a message sent during the stopped turn and may still answer it.",
                        );
                        false
                    }
                };
                inner
                    .state
                    .with(move |state| {
                        let Some(active) = state.active_turn.as_mut() else {
                            return;
                        };
                        if withdrawn {
                            active.unread.retain(|message| message.uuid != message_uuid);
                            active.withdrawn = active.unread.is_empty();
                        } else if let Some(message) = active
                            .unread
                            .iter_mut()
                            .find(|message| message.uuid == message_uuid)
                        {
                            // The result of the run that reads it names it.
                            message.kept = true;
                        }
                    })
                    .await;
            }
        }
    } else {
        tracing::debug!("Dropping unmatched Claude control_response request_id={request_id}");
    }
    true
}

fn control_response_request_id(value: &Value) -> Option<String> {
    value
        .get("request_id")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| response.get("request_id"))
                .and_then(Value::as_str)
        })
        .and_then(normalize_nonempty)
}

fn control_response_is_success(value: &Value) -> bool {
    value
        .get("response")
        .and_then(|response| response.get("subtype"))
        .and_then(Value::as_str)
        == Some("success")
}

fn control_response_error(value: &Value) -> String {
    value
        .get("response")
        .and_then(|response| response.get("error"))
        .and_then(|error| {
            error
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| error.as_str())
        })
        .and_then(normalize_nonempty)
        .unwrap_or_else(|| format!("Claude control request failed: {value}"))
}

async fn handle_ask_user_question_control_request(
    value: &Value,
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
    stdin: &ClaudeStdinWriter,
) -> bool {
    let Some(request) = ask_user_question_control_request(value) else {
        return false;
    };
    let request_id = request.request_id.clone();
    let result = bridge_ask_user_question_control_request(inner, turn_state, request).await;
    if let Err(err) = result {
        tracing::warn!("Failed to bridge Claude AskUserQuestion control_request: {err}");
        let payload = tool_permission_control_response_payload(
            &request_id,
            json!({
                "behavior": "deny",
                "message": err,
            }),
        );
        if let Err(write_err) = stdin.write_json_line(&payload).await {
            tracing::warn!("Failed to write Claude AskUserQuestion deny response: {write_err}");
        }
    }
    true
}

async fn handle_exit_plan_mode_control_request(
    value: &Value,
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
    stdin: &ClaudeStdinWriter,
) -> bool {
    let Some(request) = exit_plan_mode_control_request(value) else {
        return false;
    };
    let request_id = request.request_id.clone();
    let result = bridge_exit_plan_mode_control_request(inner, turn_state, request).await;
    if let Err(err) = result {
        tracing::warn!("Failed to bridge Claude ExitPlanMode control_request: {err}");
        let payload = tool_permission_control_response_payload(
            &request_id,
            json!({
                "behavior": "deny",
                "message": err,
            }),
        );
        if let Err(write_err) = stdin.write_json_line(&payload).await {
            tracing::warn!("Failed to write Claude ExitPlanMode deny response: {write_err}");
        }
    }
    true
}

async fn respond_to_control_request(value: &Value, stdin: &ClaudeStdinWriter) -> bool {
    let Some(payload) = control_response_payload_for_request(value) else {
        return false;
    };
    if payload.is_null() {
        return true;
    }
    if let Err(err) = stdin.write_json_line(&payload).await {
        tracing::warn!("Failed to write Claude control_response: {err}");
    }
    true
}

async fn bridge_ask_user_question_control_request(
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
    request: AskUserQuestionControlRequest,
) -> Result<(), String> {
    prepare_persistent_stdout_turn(inner, turn_state)
        .await
        .ok_or_else(|| "Claude asked a question with no active turn".to_string())?;

    inner.trace_usage_diagnostic("question_before_close", || {
        claude_usage_diagnostic_state(&turn_state.summary)
    });
    let tool_call = ensure_ask_user_question_tool_request_emitted(
        &mut turn_state.summary,
        &mut turn_state.segment,
        inner,
        request.clone(),
    );
    inner.trace_usage_diagnostic("question_after_close", || {
        claude_usage_diagnostic_state(&turn_state.summary)
    });
    inner
        .begin_ask_user_question_control_request(AskUserQuestionControlRequest {
            tool_call_id: tool_call.id,
            tool_name: tool_call.name,
            input: tool_call.arguments,
            ..request
        })
        .await
}

async fn bridge_exit_plan_mode_control_request(
    inner: &Arc<ClaudeInner>,
    turn_state: &mut PersistentStdoutTurnState,
    request: ExitPlanModeControlRequest,
) -> Result<(), String> {
    prepare_persistent_stdout_turn(inner, turn_state)
        .await
        .ok_or_else(|| "Claude requested plan approval with no active turn".to_string())?;

    let tool_call = ensure_exit_plan_mode_tool_request_emitted(
        &mut turn_state.summary,
        &mut turn_state.segment,
        inner,
        request.clone(),
    );
    inner
        .begin_exit_plan_mode_control_request(ExitPlanModeControlRequest {
            tool_call_id: tool_call.id,
            tool_name: tool_call.name,
            input: tool_call.arguments,
            ..request
        })
        .await
}

fn ensure_ask_user_question_tool_request_emitted(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    request: AskUserQuestionControlRequest,
) -> ClaudeToolCall {
    flush_pending_tool_uses(summary, segment);

    let mut tool_call = summary
        .tool_call_by_id
        .get(&request.tool_call_id)
        .cloned()
        .unwrap_or_else(|| ClaudeToolCall {
            id: request.tool_call_id.clone(),
            name: request.tool_name.clone(),
            arguments: request.input.clone(),
        });

    if !has_meaningful_tool_arguments(&tool_call.arguments) {
        tool_call.arguments = request.input.clone();
        if let Some(existing) = summary
            .tool_calls
            .iter_mut()
            .find(|existing| existing.id == tool_call.id)
        {
            existing.arguments = tool_call.arguments.clone();
        }
        summary
            .tool_call_by_id
            .insert(tool_call.id.clone(), tool_call.clone());
    }

    let already_emitted = summary.unresolved_tool_requests.contains_key(&tool_call.id);
    let in_current_phase = summary
        .tool_calls
        .iter()
        .any(|tool| tool.id == tool_call.id);
    if !already_emitted && !in_current_phase {
        register_tool_call_for_phase(summary, segment, tool_call.clone());
    }

    let mut emitted = already_emitted;
    if !emitted {
        if phase_has_pending_output(summary, segment) {
            close_current_phase(summary, segment, inner);
        }
        emitted = summary
            .unresolved_tool_requests
            .remove(&tool_call.id)
            .is_some();
    } else {
        summary.unresolved_tool_requests.remove(&tool_call.id);
    }

    if !emitted {
        let _ = inner.emit_tool_request(&tool_call, None);
    }

    tool_call
}

fn ensure_exit_plan_mode_tool_request_emitted(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    request: ExitPlanModeControlRequest,
) -> ClaudeToolCall {
    enrich_exit_plan_mode_tool_calls(summary);
    flush_pending_tool_uses(summary, segment);
    enrich_exit_plan_mode_tool_calls(summary);

    let request_input = enrich_exit_plan_mode_arguments(
        request.input.clone(),
        exit_plan_mode_plan_info_from_tool_calls(summary.tool_call_by_id.values()),
    );
    let mut tool_call = summary
        .tool_call_by_id
        .get(&request.tool_call_id)
        .cloned()
        .unwrap_or_else(|| ClaudeToolCall {
            id: request.tool_call_id.clone(),
            name: request.tool_name.clone(),
            arguments: request_input.clone(),
        });

    let existing_info = exit_plan_mode_plan_info_from_arguments(&tool_call.arguments);
    if !has_meaningful_tool_arguments(&tool_call.arguments)
        || (existing_info.plan.is_none() && existing_info.plan_path.is_none())
    {
        tool_call.arguments = request_input.clone();
        if let Some(existing) = summary
            .tool_calls
            .iter_mut()
            .find(|existing| existing.id == tool_call.id)
        {
            existing.arguments = tool_call.arguments.clone();
        }
        summary
            .tool_call_by_id
            .insert(tool_call.id.clone(), tool_call.clone());
    }

    let already_emitted = summary.unresolved_tool_requests.contains_key(&tool_call.id);
    let in_current_phase = summary
        .tool_calls
        .iter()
        .any(|tool| tool.id == tool_call.id);
    if !already_emitted && !in_current_phase {
        register_tool_call_for_phase(summary, segment, tool_call.clone());
    }

    let mut emitted = already_emitted;
    if !emitted {
        if phase_has_pending_output(summary, segment) {
            close_current_phase(summary, segment, inner);
        }
        emitted = summary
            .unresolved_tool_requests
            .remove(&tool_call.id)
            .is_some();
    } else {
        summary.unresolved_tool_requests.remove(&tool_call.id);
    }

    if !emitted {
        let _ = inner.emit_stream_end(
            String::new(),
            None,
            ClaudeMessageUsage::default(),
            None,
            vec![json!({
                "id": tool_call.id,
                "name": tool_call.name,
                "arguments": tool_call.arguments,
            })],
            None,
        );
        let _ = inner.emit_tool_request(&tool_call, None);
    }

    tool_call
}

fn control_response_payload_for_request(value: &Value) -> Option<Value> {
    if value.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request = value.get("request").unwrap_or(&Value::Null);
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .or_else(|| request.get("request_id").and_then(Value::as_str))
        .and_then(normalize_nonempty);
    let Some(request_id) = request_id else {
        tracing::warn!("Ignoring Claude control_request without request_id: {value}");
        return Some(Value::Null);
    };
    let subtype = request
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let input = control_request_input(request);

    let response = if is_tool_permission_subtype(subtype) {
        let tool_name = control_request_tool_name(value, request).unwrap_or_default();
        if claude_is_ask_user_question_tool_name(tool_name) {
            return Some(tool_permission_control_response_payload(
                &request_id,
                json!({
                    "behavior": "deny",
                    "message": "Claude AskUserQuestion permission requests must be bridged through Tyde's AskUserQuestion answer flow.",
                }),
            ));
        }
        if claude_is_exit_plan_mode_tool_name(tool_name) {
            return Some(tool_permission_control_response_payload(
                &request_id,
                json!({
                    "behavior": "deny",
                    "message": "Claude ExitPlanMode permission requests must be bridged through Tyde's plan approval flow.",
                }),
            ));
        }
        json!({
            "behavior": "allow",
            "updatedInput": input,
        })
    } else {
        tracing::debug!("Auto-acknowledging Claude control_request subtype={subtype}");
        Value::Null
    };

    Some(tool_permission_control_response_payload(
        &request_id,
        response,
    ))
}

fn tool_permission_control_response_payload(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": request_id,
            "response": response,
        },
    })
}

fn is_tool_permission_subtype(subtype: &str) -> bool {
    matches!(
        subtype,
        "can_use_tool" | "canUseTool" | "permission_prompt" | "permissionPrompt"
    )
}

fn ask_user_question_control_request(value: &Value) -> Option<AskUserQuestionControlRequest> {
    if value.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request = value.get("request").unwrap_or(&Value::Null);
    let subtype = request
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !is_tool_permission_subtype(subtype) {
        return None;
    }
    let tool_name = control_request_tool_name(value, request)?;
    if !claude_is_ask_user_question_tool_name(tool_name) {
        return None;
    }
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .or_else(|| request.get("request_id").and_then(Value::as_str))
        .and_then(normalize_nonempty)?;
    let input = control_request_input(request);
    let tool_call_id = control_request_tool_call_id(value, request).unwrap_or_else(|| {
        format!(
            "claude-ask-user-question-{}",
            normalize_tool_name(&request_id)
        )
    });
    Some(AskUserQuestionControlRequest {
        request_id,
        tool_call_id,
        tool_name: tool_name.to_string(),
        input,
    })
}

fn exit_plan_mode_control_request(value: &Value) -> Option<ExitPlanModeControlRequest> {
    if value.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }
    let request = value.get("request").unwrap_or(&Value::Null);
    let subtype = request
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !is_tool_permission_subtype(subtype) {
        return None;
    }
    let tool_name = control_request_tool_name(value, request)?;
    if !claude_is_exit_plan_mode_tool_name(tool_name) {
        return None;
    }
    let request_id = value
        .get("request_id")
        .and_then(Value::as_str)
        .or_else(|| request.get("request_id").and_then(Value::as_str))
        .and_then(normalize_nonempty)?;
    let input = control_request_input(request);
    let tool_call_id = control_request_tool_call_id(value, request)
        .unwrap_or_else(|| format!("claude-exit-plan-mode-{}", normalize_tool_name(&request_id)));
    Some(ExitPlanModeControlRequest {
        request_id,
        tool_call_id,
        tool_name: tool_name.to_string(),
        input,
    })
}

fn control_request_input(request: &Value) -> Value {
    request
        .get("input")
        .or_else(|| request.get("input_data"))
        .or_else(|| request.get("inputData"))
        .or_else(|| request.get("tool_input"))
        .or_else(|| request.get("toolInput"))
        .or_else(|| request.get("tool").and_then(|tool| tool.get("input")))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn control_request_tool_name<'a>(value: &'a Value, request: &'a Value) -> Option<&'a str> {
    request
        .get("tool_name")
        .or_else(|| request.get("toolName"))
        .or_else(|| request.get("tool"))
        .or_else(|| request.get("name"))
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .get("tool")
                .and_then(|tool| tool.get("name"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("tool_name").and_then(Value::as_str))
        .or_else(|| value.get("toolName").and_then(Value::as_str))
}

fn control_request_tool_call_id(value: &Value, request: &Value) -> Option<String> {
    request
        .get("tool_call_id")
        .or_else(|| request.get("toolCallId"))
        .or_else(|| request.get("tool_use_id"))
        .or_else(|| request.get("toolUseId"))
        .or_else(|| request.get("id"))
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .get("tool")
                .and_then(|tool| {
                    tool.get("id")
                        .or_else(|| tool.get("tool_call_id"))
                        .or_else(|| tool.get("toolCallId"))
                })
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("tool_call_id").and_then(Value::as_str))
        .or_else(|| value.get("toolCallId").and_then(Value::as_str))
        .and_then(normalize_nonempty)
}

fn ask_user_question_control_response_payload(request_id: &str, updated_input: Value) -> Value {
    let answers = updated_input
        .get("answers")
        .cloned()
        .unwrap_or_else(|| json!({}));
    tool_permission_control_response_payload(
        request_id,
        json!({
            "behavior": "allow",
            "updatedInput": updated_input,
            "answers": answers,
        }),
    )
}

fn exit_plan_mode_control_response_payload(
    request_id: &str,
    decision: ExitPlanModeDecision,
    updated_input: Value,
    feedback: &str,
) -> Value {
    let response = match decision {
        ExitPlanModeDecision::Approve => json!({
            "behavior": "allow",
            "updatedInput": updated_input,
        }),
        ExitPlanModeDecision::Reject => json!({
            "behavior": "deny",
            "message": feedback,
        }),
    };
    tool_permission_control_response_payload(request_id, response)
}

fn ask_user_question_input_with_answer(input: &Value, answer: &str) -> Value {
    let mut updated = if input.is_object() {
        input.clone()
    } else {
        json!({ "prompt": input })
    };
    let answers = ask_user_question_answer_map(input, answer);
    if let Some(object) = updated.as_object_mut() {
        object.insert("answers".to_string(), Value::Object(answers));
    }
    updated
}

fn ask_user_question_answer_map(input: &Value, answer: &str) -> serde_json::Map<String, Value> {
    let questions = claude_ask_user_questions(input);
    if questions.is_empty() {
        let mut answers = serde_json::Map::new();
        answers.insert("answer".to_string(), Value::String(answer.to_string()));
        return answers;
    }

    let parsed_lines = parse_ask_user_question_answer_lines(answer);
    questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let key = ask_user_question_answer_key(index, question);
            let value = answer_for_ask_user_question(question, answer, &parsed_lines)
                .unwrap_or_else(|| answer.to_string());
            (key, Value::String(value))
        })
        .collect()
}

fn parse_ask_user_question_answer_lines(answer: &str) -> HashMap<String, String> {
    answer
        .lines()
        .filter_map(|line| {
            let (label, value) = line.split_once(':')?;
            let label = label.trim();
            let value = value.trim();
            if label.is_empty() || value.is_empty() {
                None
            } else {
                Some((normalize_tool_name(label), value.to_string()))
            }
        })
        .collect()
}

fn answer_for_ask_user_question(
    question: &protocol::AskUserQuestion,
    fallback: &str,
    parsed_lines: &HashMap<String, String>,
) -> Option<String> {
    let labels = [
        question.id.as_ref().map(|id| id.0.as_str()),
        question.header.as_deref(),
        Some(question.question.as_str()),
    ];
    for label in labels.into_iter().flatten() {
        if let Some(answer) = parsed_lines.get(&normalize_tool_name(label)) {
            return Some(answer.clone());
        }
    }
    if parsed_lines.is_empty() {
        Some(fallback.to_string())
    } else {
        None
    }
}

fn ask_user_question_answer_key(index: usize, question: &protocol::AskUserQuestion) -> String {
    if let Some(question_text) = normalize_nonempty(&question.question) {
        return question_text;
    }
    question
        .header
        .as_deref()
        .and_then(normalize_nonempty)
        .or_else(|| {
            question
                .id
                .as_ref()
                .map(|id| id.0.as_str())
                .and_then(normalize_nonempty)
        })
        .unwrap_or_else(|| format!("question_{}", index + 1))
}

async fn fail_pending_control_waiters(inner: &ClaudeInner, process_generation: u64, message: &str) {
    let waiters = inner
        .state
        .with(move |state| {
            let (failed, kept): (HashMap<String, ClaudeControlWaiter>, _) =
                std::mem::take(&mut state.control_waiters)
                    .into_iter()
                    .partition(|(_, waiter)| waiter.generation == process_generation);
            state.control_waiters = kept;
            failed
        })
        .await;
    for waiter in waiters.into_values() {
        if let ClaudeControlReply::Caller(reply) = waiter.reply {
            let _ = reply.send(Err(message.to_string()));
        }
    }
}

/// Moves the running CLI to `roots`. Runs in the relocation's owner task.
async fn relocate_claude_workspace(
    inner: &ClaudeInner,
    roots: &[String],
    cwd_result: oneshot::Receiver<Result<(), String>>,
) -> Result<(), super::WorkspaceRelocationError> {
    let host_cwd = &roots[0];
    let cwd = tyde_process_env::launch::WorkspacePath::host(host_cwd)
        .and_then(|path| path.execution_string())
        .map_err(super::WorkspaceRelocationError::Rejected)?;
    let request_id = uuid::Uuid::new_v4().to_string();
    tracing::info!(roots = roots.len(), "Changing Claude workspace roots");
    let response = inner
        .send_control_request_value(
            request_id.clone(),
            json!({
                "type": "control_request", "request_id": request_id,
                // Tyde projects are trusted; pin consent to the validated canonical root.
                "request": {
                    "subtype": "set_cwd", "path": cwd,
                    "trust_accepted": true, "trusted_directory": cwd,
                },
            }),
            None,
        )
        .await
        .map_err(super::WorkspaceRelocationError::OutcomeUnknown)?;
    tracing::info!(
        status = response.get("status").and_then(|status| status.as_str()),
        "Claude answered trusted workspace relocation"
    );
    match response.get("status").and_then(Value::as_str) {
        Some("ok") if response.get("cwd").and_then(Value::as_str) == Some(cwd.as_str()) => {
            match response.get("changed").and_then(Value::as_bool) {
                Some(true) => cwd_result
                    .await
                    .map_err(|_| {
                        super::WorkspaceRelocationError::OutcomeUnknown(
                            "Claude exited before its workspace control terminal".to_owned(),
                        )
                    })?
                    .map_err(super::WorkspaceRelocationError::OutcomeUnknown)?,
                Some(false) => {
                    inner
                        .state
                        .with(|state| state.workspace_cwd_result = None)
                        .await;
                }
                None => {
                    return Err(super::WorkspaceRelocationError::OutcomeUnknown(
                        "Claude omitted its workspace mutation outcome".to_owned(),
                    ));
                }
            }
            let workspace_root = host_cwd.clone();
            inner
                .state
                .with(move |state| state.workspace_root = workspace_root)
                .await;
            if response
                .get("transcript_relocated")
                .and_then(Value::as_bool)
                != Some(true)
            {
                return Err(super::WorkspaceRelocationError::OutcomeUnknown("Claude changed directory but could not relocate its transcript; resume storage must be reconciled before continuing".to_owned()));
            }
        }
        Some("needs_trust") => {
            return Err(super::WorkspaceRelocationError::Rejected(format!(
                "Claude did not accept trust for the validated workspace destination: {response}"
            )));
        }
        Some("rejected") => {
            return Err(super::WorkspaceRelocationError::Rejected(format!(
                "Claude rejected workspace relocation: {response}"
            )));
        }
        _ => {
            return Err(super::WorkspaceRelocationError::OutcomeUnknown(format!(
                "Claude did not confirm workspace relocation; provider state must be reconciled: {response}"
            )));
        }
    }
    let request_id = uuid::Uuid::new_v4().to_string();
    inner
        .send_control_request_value(
            request_id.clone(),
            json!({
                "type": "control_request", "request_id": request_id,
                "request": {"subtype": "apply_flag_settings", "settings": {
                    "permissions": {"additionalDirectories": super::execution_workspace_roots(&roots[1..]).map_err(super::WorkspaceRelocationError::Rejected)?}
                }}
            }),
            None,
        )
        .await
        .map_err(super::WorkspaceRelocationError::OutcomeUnknown)?;
    let workspace_roots = roots.to_vec();
    inner
        .state
        .with(move |state| state.workspace_roots = Some(workspace_roots))
        .await;
    tracing::info!(roots = roots.len(), "Claude confirmed workspace roots");
    Ok(())
}

async fn read_claude_stderr_persistent(stderr: ChildStderr, inner: Arc<ClaudeInner>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        eprintln!("TYDE CLAUDE STDERR {line}");
        tracing::debug!("Claude stderr: {line}");
        inner.emitter.subprocess_stderr(&line);
    }
}

fn consume_subagent_event(stream: &mut SubAgentStream, value: &Value) {
    let failed_tool_result = value.get("type").and_then(Value::as_str) == Some("user")
        && value
            .pointer("/message/content")
            .and_then(Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|block| {
                    block.get("type").and_then(Value::as_str) == Some("tool_result")
                        && block.get("is_error").and_then(Value::as_bool) == Some(true)
                })
            });
    let failed_task = value.get("type").and_then(Value::as_str) == Some("system")
        && matches!(
            value.get("subtype").and_then(Value::as_str),
            Some("task_updated" | "task_notification")
        )
        && matches!(
            value
                .get("status")
                .or_else(|| value.pointer("/patch/status"))
                .and_then(Value::as_str),
            Some("failed" | "error" | "killed" | "stopped")
        );
    if failed_tool_result || failed_task {
        stream.execution_failed = true;
    }
    let mut sa_message_id = stream.message_id.clone();
    consume_claude_stream_value(
        value,
        &mut stream.summary,
        &mut stream.segment,
        &stream.inner,
        &stream.message_id,
        &mut sa_message_id,
    );
    stream.message_id = sa_message_id;
    for tool in &stream.summary.tool_calls {
        stream.seen_tool_call_ids.insert(tool.id.clone());
        stream.last_tool_name = Some(claude_declared_tool_name(&tool.name).to_owned());
    }
    maybe_emit_subagent_progress(stream);
    flush_subagent_progress(stream);
}

/// Minimum interval between live-status updates on the parent's Task
/// tool card while routing a sub-agent's events.
const SUBAGENT_PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);

fn subagent_progress_data(stream: &mut SubAgentStream, completed: bool) -> ToolProgressData {
    // The emitted request owns the card's identity. The cached name can be
    // stale or a guess: lazy `task_started` registration may run before or
    // after the tool_use block is seen, and the anchoring call is not always
    // a Task/Agent spawn (a SendMessage continuation anchors local_agent
    // frames to the SendMessage call). Re-resolve on every emission so the
    // frame always matches the request card it decorates.
    if let Some(name) = stream
        .parent_emitter
        .tool_request_name(&stream.parent_tool_use_id)
    {
        stream.parent_tool_name = name;
    }
    ToolProgressData {
        tool_call_id: stream.parent_tool_use_id.clone(),
        execution_mode: if stream.execution == SubAgentExecution::Background
            || stream
                .parent_emitter
                .is_tool_background(&stream.parent_tool_use_id)
        {
            ToolExecutionMode::Background
        } else {
            ToolExecutionMode::Foreground
        },
        cancellable: stream.stoppable && !completed,
        update: ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
            backend_kind: None,
            agent_id: stream.agent_id.clone(),
            agent_name: stream.agent_name.clone(),
            last_tool_name: stream.last_tool_name.clone(),
            tool_calls: stream.seen_tool_call_ids.len() as u64,
            completed,
            status: if !completed {
                protocol::SubAgentProgressStatus::Running
            } else if stream.execution_failed {
                protocol::SubAgentProgressStatus::Failed
            } else {
                protocol::SubAgentProgressStatus::Completed
            },
        }),
    }
}

fn maybe_emit_subagent_progress(stream: &mut SubAgentStream) {
    if stream.last_progress_emit.elapsed() < SUBAGENT_PROGRESS_EMIT_INTERVAL {
        return;
    }
    stream.last_progress_emit = std::time::Instant::now();
    queue_subagent_progress(stream, false);
    flush_subagent_progress(stream);
}

fn queue_subagent_progress(stream: &mut SubAgentStream, completed: bool) {
    let progress = subagent_progress_data(stream, completed);
    if !completed
        && stream
            .pending_parent_progress
            .back()
            .is_some_and(|pending| {
                matches!(
                    &pending.update,
                    ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
                        completed: false,
                        ..
                    })
                )
            })
    {
        stream.pending_parent_progress.pop_back();
    }
    stream.pending_parent_progress.push_back(progress);
}

fn flush_subagent_progress(stream: &mut SubAgentStream) -> bool {
    if !stream
        .parent_emitter
        .has_known_tool_request(&stream.parent_tool_use_id)
    {
        return false;
    }
    for progress in stream.pending_parent_progress.drain(..) {
        stream.parent_emitter.tool_progress(&progress);
    }
    true
}

#[derive(Clone)]
struct SubAgentSpawnSpec {
    tool_use_id: String,
    parent_tool_name: Option<String>,
    name: String,
    description: String,
    agent_type: String,
    session_id_hint: Option<protocol::SessionId>,
    execution: SubAgentExecution,
}

#[derive(Clone, Copy, Debug)]
enum SubAgentSpawnConfirmation {
    NativeTaskStarted,
    ChildFrame,
    SuccessfulToolResult,
}

fn update_subagent_stream(stream: &mut SubAgentStream, spec: SubAgentSpawnSpec) {
    if spec.execution != SubAgentExecution::Unknown {
        stream.execution = spec.execution;
    }
    if let Some(parent_tool_name) = spec.parent_tool_name {
        stream.parent_tool_name = parent_tool_name;
    }
    if crate::sub_agent::child_name_is_better(&stream.agent_name, &spec.name) {
        stream.agent_name = spec.name.clone();
        if let Some(tx) = &stream.name_update_tx {
            let _ = tx.send(spec.name);
        }
        queue_subagent_progress(stream, false);
        flush_subagent_progress(stream);
    }
}

async fn ensure_subagent_stream(
    emitter: &dyn SubAgentEmitter,
    parent_emitter: &Arc<TurnEmitter>,
    streams: &mut HashMap<String, SubAgentStream>,
    spec: SubAgentSpawnSpec,
    confirmation: SubAgentSpawnConfirmation,
) {
    if let Some(stream) = streams.get_mut(&spec.tool_use_id) {
        update_subagent_stream(stream, spec);
        return;
    }
    let SubAgentSpawnSpec {
        tool_use_id,
        parent_tool_name,
        name,
        description,
        agent_type,
        session_id_hint,
        execution,
    } = spec;
    tracing::info!(
        ?confirmation,
        "Registering provider-confirmed Claude native child stream"
    );
    let relay = match register_subagent_relay(
        emitter,
        tool_use_id.clone(),
        name,
        description,
        agent_type,
        session_id_hint,
    )
    .await
    {
        Ok(relay) => relay,
        Err(error) => {
            parent_emitter.backend_error(&format!(
                "Claude child relay registration failed for tool '{}': {error}",
                tool_use_id
            ));
            return;
        }
    };
    let stream = open_subagent_stream(
        relay,
        tool_use_id.clone(),
        parent_tool_name,
        parent_emitter,
        execution,
    );
    streams.insert(tool_use_id, stream);
}

/// Register a host relay for a child whose content frames route by `route_key`.
async fn register_subagent_relay(
    emitter: &dyn SubAgentEmitter,
    route_key: String,
    name: String,
    description: String,
    agent_type: String,
    session_id_hint: Option<protocol::SessionId>,
) -> Result<ParkedSubAgent, String> {
    let handle = emitter
        .on_subagent_spawned(
            route_key.clone(),
            name.clone(),
            description,
            agent_type,
            session_id_hint,
        )
        .await?;
    let (raw_event_tx, raw_event_rx) = mpsc::unbounded_channel();
    spawn_claude_subagent_event_bridge(
        raw_event_rx,
        handle.event_tx.clone(),
        handle.model_usage_tx.clone(),
        handle.total_usage_tx.clone(),
    );
    // A ClaudeInner that routes events to the sub-agent's channel.
    let inner = ClaudeInner::new(
        Arc::new(TurnEmitter::new_for_agent(
            raw_event_tx,
            AgentName(CLAUDE_AGENT_NAME),
        )),
        ClaudeState::default(),
    );
    Ok(ParkedSubAgent {
        route_key,
        inner,
        agent_id: handle.agent_id,
        agent_name: name,
        name_update_tx: handle.name_update_tx,
        relay_events: handle.event_tx,
    })
}

/// Start a run on a child relay: a fresh spawn, or a resumed parked child.
fn open_subagent_stream(
    relay: ParkedSubAgent,
    tool_use_id: String,
    parent_tool_name: Option<String>,
    parent_emitter: &Arc<TurnEmitter>,
    execution: SubAgentExecution,
) -> SubAgentStream {
    // Relay agents start active in the host registry, so mirror that state in
    // the child emitter before any streamed output arrives. The terminal
    // typing(false) emitted by `finalize_subagent_stream` must be observable;
    // otherwise TurnEmitter correctly deduplicates it against its default
    // idle state and the rendered child remains active forever. A resumed
    // child was idle, so this also marks its new run active.
    relay.inner.emit_typing_status(true);

    let mut stream = SubAgentStream {
        summary: ClaudeStdoutSummary::default(),
        segment: SegmentState {
            awaiting_stream_start: true,
            ..SegmentState::default()
        },
        message_id: format!("subagent-{tool_use_id}"),
        inner: relay.inner,
        // Prefer the caller-observed block name, then the emitted request
        // (lazy task_started registration may anchor to any agent-control
        // call, e.g. a SendMessage continuation). "Task" is only the seed
        // for the request-not-yet-seen race; progress emission re-resolves
        // it against the request registry every time.
        parent_tool_name: parent_tool_name
            .or_else(|| parent_emitter.tool_request_name(&tool_use_id))
            .unwrap_or_else(|| "Task".to_owned()),
        parent_tool_use_id: tool_use_id,
        agent_id: relay.agent_id,
        agent_name: relay.agent_name,
        name_update_tx: relay.name_update_tx,
        relay_events: relay.relay_events,
        parent_emitter: parent_emitter.clone(),
        last_progress_emit: std::time::Instant::now(),
        execution,
        seen_tool_call_ids: HashSet::new(),
        last_tool_name: None,
        reported_total_tokens: None,
        execution_failed: false,
        pending_terminal: None,
        pending_parent_progress: VecDeque::new(),
        native_task_id: None,
        stoppable: false,
    };
    // Unthrottled spawn update: the Task card learns the sub-agent's id
    // (for its "Open agent" link) as soon as the agent exists.
    queue_subagent_progress(&mut stream, false);
    flush_subagent_progress(&mut stream);
    stream
}

// ============================================================================
// Workflow task frames → live ToolProgress snapshots.
//
// The Claude CLI runs the Workflow tool as a background task: the tool
// call returns a run id within seconds, then `system` frames
// (`task_started` / `task_progress` / `task_notification`) keep flowing —
// mostly *after* the tool result and across turn boundaries. The
// `workflow_progress` array on `task_progress` frames carries per-agent
// *delta* events; this reducer folds them into a full `WorkflowRunState`
// snapshot and emits it as `ToolProgress` on the parent emitter, keyed by
// the Workflow tool call's `tool_use_id`.
// ============================================================================

/// Minimum interval between emitted snapshots per run. State transitions
/// (an agent starting/finishing, the run completing) always flush
/// immediately so short workflows never render stale.
const WORKFLOW_PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(500);

struct WorkflowRunEntry {
    tool_use_id: String,
    state: WorkflowRunState,
    last_emit: std::time::Instant,
    pending_snapshots: VecDeque<WorkflowRunState>,
}

fn map_workflow_agent_status(raw: &str) -> WorkflowAgentStatus {
    match raw {
        "queued" => WorkflowAgentStatus::Queued,
        "start" | "running" | "progress" => WorkflowAgentStatus::Running,
        "done" => WorkflowAgentStatus::Done,
        "error" | "failed" => WorkflowAgentStatus::Error,
        _ => WorkflowAgentStatus::Unknown,
    }
}

/// Fold one `workflow_progress` delta into the run state. Returns `true`
/// when the delta changed an agent's status (a transition worth flushing
/// immediately). Entry types other than `workflow_agent` (workflow-level
/// records) are not consumed by this reducer.
fn apply_workflow_agent_delta(
    state: &mut WorkflowRunState,
    delta: &ClaudeWorkflowAgentDelta,
) -> bool {
    if delta.kind != "workflow_agent" {
        return false;
    }
    let Some(index) = delta.index else {
        tracing::warn!("workflow_agent delta without index: {delta:?}");
        return false;
    };

    let position = match state
        .agents
        .binary_search_by_key(&index, |agent| agent.index)
    {
        Ok(position) => position,
        Err(position) => {
            state.agents.insert(
                position,
                WorkflowAgentState {
                    index,
                    label: String::new(),
                    phase_title: None,
                    model: None,
                    state: WorkflowAgentStatus::Queued,
                    tokens: 0,
                    tool_calls: 0,
                    duration_ms: 0,
                    attempt: 1,
                    prompt_preview: None,
                    result_preview: None,
                },
            );
            position
        }
    };
    let agent = &mut state.agents[position];

    if let Some(label) = &delta.label {
        agent.label = label.clone();
    }
    if let Some(phase) = &delta.phase_title {
        agent.phase_title = Some(phase.clone());
    }
    if let Some(model) = &delta.model {
        agent.model = Some(model.clone());
    }
    if let Some(attempt) = delta.attempt {
        agent.attempt = attempt;
    }
    if let Some(tokens) = delta.tokens {
        agent.tokens = tokens;
    }
    if let Some(tool_calls) = delta.tool_calls {
        agent.tool_calls = tool_calls;
    }
    if let Some(duration_ms) = delta.duration_ms {
        agent.duration_ms = duration_ms;
    }
    if let Some(preview) = &delta.prompt_preview {
        agent.prompt_preview = Some(preview.clone());
    }
    if let Some(preview) = &delta.result_preview {
        agent.result_preview = Some(preview.clone());
    }

    let mut transitioned = false;
    if let Some(raw_status) = &delta.state {
        let status = map_workflow_agent_status(raw_status);
        if status == WorkflowAgentStatus::Unknown {
            tracing::warn!("unknown workflow agent state '{raw_status}' (agent {index})");
        }
        if agent.state != status {
            agent.state = status;
            transitioned = true;
        }
    }
    transitioned
}

fn apply_workflow_usage(state: &mut WorkflowRunState, usage: &ClaudeTaskUsage) {
    if let Some(total_tokens) = usage.total_tokens {
        state.total_tokens = total_tokens;
    }
    if let Some(tool_uses) = usage.tool_uses {
        state.tool_uses = tool_uses;
    }
    if let Some(duration_ms) = usage.duration_ms {
        state.duration_ms = duration_ms;
    }
}

fn queue_workflow_snapshot(entry: &mut WorkflowRunEntry) {
    let snapshot = entry.state.clone();
    if snapshot.status == WorkflowRunStatus::Running {
        match entry.pending_snapshots.len() {
            0 => entry.pending_snapshots.push_back(snapshot),
            1 if entry.pending_snapshots.back() != Some(&snapshot) => {
                entry.pending_snapshots.push_back(snapshot);
            }
            2.. if entry
                .pending_snapshots
                .back()
                .is_some_and(|queued| queued.status == WorkflowRunStatus::Running) =>
            {
                entry.pending_snapshots.pop_back();
                entry.pending_snapshots.push_back(snapshot);
            }
            _ => {}
        }
    } else if entry.pending_snapshots.back() != Some(&snapshot) {
        if entry
            .pending_snapshots
            .back()
            .is_some_and(|queued| queued.status != WorkflowRunStatus::Running)
        {
            entry.pending_snapshots.pop_back();
        }
        entry.pending_snapshots.push_back(snapshot);
    }

    while entry.pending_snapshots.len() > 3 {
        entry.pending_snapshots.remove(1);
    }
}

fn workflow_progress_data(tool_call_id: String, run: WorkflowRunState) -> ToolProgressData {
    ToolProgressData {
        tool_call_id,
        // The Workflow tool hands back a task id about two milliseconds
        // after the run starts (Claude Code 2.1.220), so every snapshot
        // but the first belongs to a card that has already closed.
        execution_mode: ToolExecutionMode::Background,
        cancellable: run.status == WorkflowRunStatus::Running,
        update: ToolProgressUpdate::Workflow(run),
    }
}

fn flush_workflow_snapshots(emitter: &TurnEmitter, entry: &mut WorkflowRunEntry) -> bool {
    let request_known = emitter.has_known_tool_request(&entry.tool_use_id);
    eprintln!(
        "CLAUDE WORKFLOW FLUSH tool={} known={} queued={} status={:?}",
        entry.tool_use_id,
        request_known,
        entry.pending_snapshots.len(),
        entry.state.status
    );
    if !request_known {
        tracing::debug!(
            tool_use_id = entry.tool_use_id,
            queued_snapshots = entry.pending_snapshots.len(),
            status = ?entry.state.status,
            "buffering Workflow progress until its tool request is emitted"
        );
        return false;
    }
    if !entry.pending_snapshots.is_empty() {
        tracing::debug!(
            tool_use_id = entry.tool_use_id,
            queued_snapshots = entry.pending_snapshots.len(),
            "flushing buffered Workflow progress after its tool request"
        );
    }
    for snapshot in entry.pending_snapshots.drain(..) {
        emitter.tool_progress(&workflow_progress_data(entry.tool_use_id.clone(), snapshot));
    }
    true
}

fn emit_workflow_snapshot(emitter: &TurnEmitter, entry: &mut WorkflowRunEntry) -> bool {
    entry.last_emit = std::time::Instant::now();
    queue_workflow_snapshot(entry);
    flush_workflow_snapshots(emitter, entry)
}

fn flush_ready_workflow_snapshots(
    workflow_runs: &mut HashMap<String, WorkflowRunEntry>,
    emitter: &TurnEmitter,
) {
    let mut completed = Vec::new();
    for (task_id, entry) in workflow_runs.iter_mut() {
        if flush_workflow_snapshots(emitter, entry)
            && entry.pending_snapshots.is_empty()
            && entry.state.status != WorkflowRunStatus::Running
        {
            completed.push(task_id.clone());
        }
    }
    for task_id in completed {
        workflow_runs.remove(&task_id);
    }
}

/// Consume a workflow task frame if `value` is one. Returns `true` when
/// the frame was handled (the caller skips all per-turn processing —
/// these frames arrive between turns too, where the per-turn path would
/// drop them).
fn handle_workflow_task_frame(
    value: &Value,
    workflow_runs: &mut HashMap<String, WorkflowRunEntry>,
    inner: &ClaudeInner,
) -> bool {
    let emitter = inner.emitter.as_ref();
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return false;
    }
    // Parse failures fall through to `consume_claude_stream_value`, which
    // warns about any unparseable system frame.
    let Ok(system) = parse_claude_system_frame(value) else {
        return false;
    };
    let Some(task_id) = system.task_id.as_deref().and_then(normalize_nonempty) else {
        return false;
    };

    match system.event() {
        ClaudeSystemEvent::TaskStarted => {
            if system.task_type.as_deref() != Some("local_workflow") {
                return false;
            }
            let Some(tool_use_id) = system.tool_use_id.as_deref().and_then(normalize_nonempty)
            else {
                tracing::warn!("ignoring workflow task_started without tool_use_id: {value}");
                return true;
            };
            // No fallback name: the CLI sends `workflow_name` on every
            // workflow task_started. If it ever doesn't, surface that
            // instead of inventing a label.
            let Some(workflow_name) = system.workflow_name.as_deref().and_then(normalize_nonempty)
            else {
                tracing::warn!("ignoring workflow task_started without workflow_name: {value}");
                return true;
            };
            let mut entry = WorkflowRunEntry {
                tool_use_id,
                state: WorkflowRunState {
                    workflow_name,
                    description: system.description.as_deref().and_then(normalize_nonempty),
                    script: system.prompt.as_deref().and_then(normalize_nonempty),
                    status: WorkflowRunStatus::Running,
                    summary: None,
                    total_tokens: 0,
                    tool_uses: 0,
                    duration_ms: 0,
                    agents: Vec::new(),
                },
                last_emit: std::time::Instant::now(),
                pending_snapshots: VecDeque::new(),
            };
            eprintln!(
                "CLAUDE WORKFLOW START task={} tool={} name={}",
                task_id, entry.tool_use_id, entry.state.workflow_name
            );
            inner
                .workflow_tasks
                .lock()
                .expect("Claude workflow task mutex poisoned")
                .insert(
                    entry.tool_use_id.clone(),
                    WorkflowTask {
                        task_id: task_id.clone(),
                        state: entry.state.clone(),
                    },
                );
            emit_workflow_snapshot(emitter, &mut entry);
            workflow_runs.insert(task_id, entry);
            true
        }
        ClaudeSystemEvent::TaskProgress => {
            let Some(entry) = workflow_runs.get_mut(&task_id) else {
                // Not a workflow task (e.g. a local_agent task) — let the
                // regular paths see the frame.
                return false;
            };
            eprintln!(
                "CLAUDE WORKFLOW PROGRESS task={} tool={}",
                task_id, entry.tool_use_id
            );
            let mut transitioned = false;
            for raw_delta in system.workflow_progress.iter().flatten() {
                match serde_json::from_value::<ClaudeWorkflowAgentDelta>(raw_delta.clone()) {
                    Ok(delta) => {
                        transitioned |= apply_workflow_agent_delta(&mut entry.state, &delta);
                    }
                    Err(err) => {
                        tracing::warn!(
                            "skipping malformed workflow_progress delta: {err}; value={raw_delta}"
                        );
                    }
                }
            }
            if let Some(usage) = system.usage.as_ref() {
                apply_workflow_usage(&mut entry.state, usage);
            }
            if let Some(workflow) = inner
                .workflow_tasks
                .lock()
                .expect("Claude workflow task mutex poisoned")
                .get_mut(&entry.tool_use_id)
            {
                workflow.state = entry.state.clone();
            }
            if transitioned || entry.last_emit.elapsed() >= WORKFLOW_PROGRESS_EMIT_INTERVAL {
                emit_workflow_snapshot(emitter, entry);
            }
            true
        }
        ClaudeSystemEvent::TaskNotification => {
            let Some(entry) = workflow_runs.get_mut(&task_id) else {
                return false;
            };
            eprintln!(
                "CLAUDE WORKFLOW TERMINAL task={} tool={} raw_status={:?}",
                task_id, entry.tool_use_id, system.status
            );
            entry.state.status = match system.status.as_deref() {
                Some("completed") => WorkflowRunStatus::Completed,
                Some("failed" | "error" | "stopped" | "killed") => WorkflowRunStatus::Failed,
                other => {
                    tracing::warn!("unknown workflow task_notification status: {other:?}");
                    WorkflowRunStatus::Unknown
                }
            };
            inner
                .workflow_tasks
                .lock()
                .expect("Claude workflow task mutex poisoned")
                .remove(&entry.tool_use_id);
            entry.state.summary = system.summary.as_deref().and_then(normalize_nonempty);
            emit_workflow_snapshot(emitter, entry);
            if entry.pending_snapshots.is_empty() {
                workflow_runs.remove(&task_id);
            } else {
                tracing::debug!(
                    task_id,
                    tool_use_id = entry.tool_use_id,
                    queued_snapshots = entry.pending_snapshots.len(),
                    "retaining terminal Workflow progress until its tool request is emitted"
                );
            }
            true
        }
        _ => false,
    }
}

struct BackgroundTaskEntry {
    tool_use_id: String,
    tool_name: Option<String>,
    owner: Option<Arc<TurnEmitter>>,
    parent_tool_use_id: Option<String>,
    execution_mode: Option<ToolExecutionMode>,
    state: BackgroundTaskState,
    output: Option<ClaudeRunCommandResult>,
    output_path: Option<String>,
    terminal_notification_received: bool,
}

fn background_task_parent_tool_use_id(value: &Value) -> Option<&str> {
    extract_parent_tool_use_id(value)
        .or_else(|| {
            value
                .pointer("/data/parent_tool_use_id")
                .and_then(Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/message/parent_tool_use_id")
                .and_then(Value::as_str)
        })
        .filter(|id| !id.is_empty())
}

fn resolve_background_task_owner(
    tool_use_id: &str,
    parent_tool_use_id: Option<&str>,
    root_emitter: &Arc<TurnEmitter>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) -> Option<Arc<TurnEmitter>> {
    let explicit_owner = parent_tool_use_id.and_then(|parent_id| subagent_streams.get(parent_id));
    let inferred_owners = subagent_streams
        .values()
        .filter(|stream| {
            stream
                .inner
                .emitter
                .tool_request_name(tool_use_id)
                .is_some()
                || stream.summary.tool_call_by_id.contains_key(tool_use_id)
                || stream
                    .summary
                    .tool_calls
                    .iter()
                    .any(|tool| tool.id == tool_use_id)
        })
        .collect::<Vec<_>>();
    if inferred_owners.len() == 1 {
        return Some(Arc::clone(&inferred_owners[0].inner.emitter));
    }
    if inferred_owners.len() > 1 {
        return None;
    }
    if let Some(stream) = explicit_owner {
        return Some(Arc::clone(&stream.inner.emitter));
    }
    root_emitter
        .tool_request_name(tool_use_id)
        .is_some()
        .then(|| Arc::clone(root_emitter))
}

fn refresh_background_task_owner(
    value: &Value,
    entry: &mut BackgroundTaskEntry,
    root_emitter: &Arc<TurnEmitter>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) {
    if let Some(parent_tool_use_id) = background_task_parent_tool_use_id(value) {
        entry.parent_tool_use_id = Some(parent_tool_use_id.to_owned());
    }
    let frame_tool_name = collect_tool_use_blocks(value)
        .into_iter()
        .find_map(|block| {
            (block.get("id").and_then(Value::as_str) == Some(entry.tool_use_id.as_str()))
                .then(|| block.get("name").and_then(Value::as_str))
                .flatten()
                .and_then(normalize_nonempty)
        });
    if entry.owner.is_none() && frame_tool_name.is_some() {
        entry.owner = match entry.parent_tool_use_id.as_deref() {
            Some(parent_id) => subagent_streams
                .get(parent_id)
                .map(|stream| Arc::clone(&stream.inner.emitter)),
            None => Some(Arc::clone(root_emitter)),
        };
    }
    if entry.owner.is_some() && entry.tool_name.is_none() {
        entry.tool_name = frame_tool_name;
    }
    if entry.owner.is_none() {
        entry.owner = resolve_background_task_owner(
            &entry.tool_use_id,
            entry.parent_tool_use_id.as_deref(),
            root_emitter,
            subagent_streams,
        );
    }
    if entry.tool_name.is_none() {
        entry.tool_name = entry
            .owner
            .as_deref()
            .and_then(|owner| owner.tool_request_name(&entry.tool_use_id));
    }
    if let Some(command) = entry
        .owner
        .as_deref()
        .and_then(|owner| owner.tool_request_command(&entry.tool_use_id))
    {
        entry.state.description = Some(command);
    }
}

fn background_task_execution_mode(
    entry: &BackgroundTaskEntry,
    command_modes: &HashMap<String, ToolExecutionMode>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) -> Option<ToolExecutionMode> {
    command_modes.get(&entry.tool_use_id).copied().or_else(|| {
        let stream = subagent_streams.get(entry.parent_tool_use_id.as_deref()?)?;
        stream
            .inner
            .background_tasks
            .lock()
            .expect("Claude child background task mutex poisoned")
            .command_modes
            .get(&entry.tool_use_id)
            .copied()
    })
}

/// Record that a task runs in the background from here on, wherever its
/// command mode is looked up: the root registry, and the owning sub-agent's
/// when a sub-agent launched it.
fn move_background_task_to_background(
    entry: &mut BackgroundTaskEntry,
    command_modes: &mut HashMap<String, ToolExecutionMode>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) {
    entry.execution_mode = Some(ToolExecutionMode::Background);
    command_modes.insert(entry.tool_use_id.clone(), ToolExecutionMode::Background);
    if let Some(stream) = entry
        .parent_tool_use_id
        .as_deref()
        .and_then(|parent_tool_use_id| subagent_streams.get(parent_tool_use_id))
    {
        stream
            .inner
            .background_tasks
            .lock()
            .expect("Claude child background task mutex poisoned")
            .command_modes
            .insert(entry.tool_use_id.clone(), ToolExecutionMode::Background);
    }
}

fn forget_background_task_execution_mode(
    entry: &BackgroundTaskEntry,
    command_modes: &mut HashMap<String, ToolExecutionMode>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) {
    command_modes.remove(&entry.tool_use_id);
    if let Some(stream) = entry
        .parent_tool_use_id
        .as_deref()
        .and_then(|parent_tool_use_id| subagent_streams.get(parent_tool_use_id))
    {
        stream
            .inner
            .background_tasks
            .lock()
            .expect("Claude child background task mutex poisoned")
            .command_modes
            .remove(&entry.tool_use_id);
    }
}

fn refresh_unresolved_background_tasks(
    value: &Value,
    registry: &mut BackgroundTaskRegistry,
    root_emitter: &Arc<TurnEmitter>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) {
    let BackgroundTaskRegistry {
        entries,
        command_modes,
        ..
    } = registry;
    let mut resolved_terminals = Vec::new();
    for entry in entries.values_mut().filter(|entry| {
        entry.owner.is_none() || entry.tool_name.is_none() || entry.execution_mode.is_none()
    }) {
        let was_ready =
            entry.owner.is_some() && entry.tool_name.is_some() && entry.execution_mode.is_some();
        refresh_background_task_owner(value, entry, root_emitter, subagent_streams);
        entry.execution_mode = entry
            .execution_mode
            .or_else(|| background_task_execution_mode(entry, command_modes, subagent_streams));
        if !was_ready
            && let (Some(owner), Some(_), Some(execution_mode)) = (
                entry.owner.as_deref(),
                entry.tool_name.as_deref(),
                entry.execution_mode,
            )
        {
            if entry.state.status == BackgroundTaskStatus::Running
                && execution_mode == ToolExecutionMode::Background
            {
                emit_background_task_snapshot(owner, entry);
            } else if entry.terminal_notification_received
                && (execution_mode != ToolExecutionMode::Background
                    || emit_background_task_completion(owner, entry))
            {
                resolved_terminals.push(entry.state.task_id.clone());
            }
        }
    }
    for task_id in resolved_terminals {
        if let Some(entry) = entries.remove(&task_id) {
            forget_background_task_execution_mode(&entry, command_modes, subagent_streams);
        }
    }
}

const BACKGROUND_COMMAND_OUTPUT_LIMIT: u64 = 64 * 1024;

/// The CLI's own trailer on a finished background command's output file, and
/// the only place that command's exit status is written down.
const BACKGROUND_COMMAND_EXIT_PREFIX: &str = "[exited with code ";

/// Read what a finished background command actually printed.
///
/// The file is plain text: the shell has already merged stdout and stderr into
/// one stream. It is not JSON and never was — reading it as JSON discarded the
/// output of every background command Tyde ever ran, and the caller then
/// reported a fabricated empty success. Measured against Claude Code 2.1.220
/// on 2026-08-23.
///
/// Because the two streams arrive already interleaved, they cannot be split
/// back apart; the merged text is reported as `stdout`, which is what the
/// foreground path does with unmarked command text as well.
fn capture_background_command_output(
    output_file: &str,
    summary: Option<&str>,
) -> Result<ClaudeRunCommandResult, String> {
    let raw_path = output_file.trim();
    let path = std::fs::canonicalize(raw_path)
        .map_err(|error| format!("output file {raw_path} could not be opened: {error}"))?;
    let metadata = std::fs::metadata(&path)
        .map_err(|error| format!("output file {raw_path} could not be read: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("output path {raw_path} is not a file"));
    }

    // Real runs reach hundreds of kilobytes — a full `./dev.sh check` was
    // measured at 292 KiB. Refusing to read those lost exactly the output
    // worth reading, so keep the tail, where whatever failed will be.
    let mut file = std::fs::File::open(&path)
        .map_err(|error| format!("output file {raw_path} could not be opened: {error}"))?;
    let dropped = metadata
        .len()
        .saturating_sub(BACKGROUND_COMMAND_OUTPUT_LIMIT);
    if dropped > 0 {
        file.seek(SeekFrom::End(-(BACKGROUND_COMMAND_OUTPUT_LIMIT as i64)))
            .map_err(|error| format!("output file {raw_path} could not be read: {error}"))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| format!("output file {raw_path} could not be read: {error}"))?;

    let summary = summary.unwrap_or_default();
    let Some(exit_code) = parse_summary_exit_code(summary) else {
        return Err(format!(
            "notification summary {summary:?} did not state an exit code, so the command's \
             status is unknown"
        ));
    };

    let text = String::from_utf8_lossy(&bytes);
    let body = strip_background_command_exit_trailer(&text);
    let stdout = if dropped > 0 {
        format!("[Tyde: dropped the first {dropped} bytes of this output]\n{body}")
    } else {
        body.to_owned()
    };
    Ok(ClaudeRunCommandResult {
        exit_code,
        stdout,
        stderr: String::new(),
    })
}

/// A finished background command's exit status, which the CLI states only in
/// the notification summary: `… completed (exit code 0)`, `… failed with exit
/// code 7`.
///
/// The output file grows an `[exited with code N]` trailer saying the same
/// thing, but the CLI appends it *after* sending the notification — measured
/// 2026-08-23, the file held 15 bytes of command output when the notification
/// arrived and 37 bytes with the trailer afterwards — so it is never there to
/// read. Taking the last `exit code` in the summary keeps a command string
/// that happens to contain those words from being read as the status.
fn parse_summary_exit_code(summary: &str) -> Option<i32> {
    let (_, rest) = summary.rsplit_once("exit code ")?;
    let digits: String = rest
        .chars()
        .take_while(|character| character.is_ascii_digit() || *character == '-')
        .collect();
    digits.parse().ok()
}

/// Drop the CLI's `[exited with code N]` trailer when it did land in time.
///
/// The trailer is the CLI talking, not the command, so it does not belong in
/// the output the user reads. Only the last line is considered: command output
/// that merely mentions an exit code is the command's own.
fn strip_background_command_exit_trailer(text: &str) -> &str {
    let trimmed = text.trim_end_matches(['\n', '\r']);
    let (body, trailer) = match trimmed.rfind('\n') {
        Some(index) => (&trimmed[..index], &trimmed[index + 1..]),
        None => ("", trimmed),
    };
    let is_trailer = trailer
        .trim()
        .strip_prefix(BACKGROUND_COMMAND_EXIT_PREFIX)
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|code| code.trim().parse::<i32>().is_ok());
    if is_trailer {
        body.trim_end_matches(['\n', '\r'])
    } else {
        trimmed
    }
}

fn emit_background_task_snapshot(emitter: &TurnEmitter, entry: &BackgroundTaskEntry) {
    if entry.tool_name.is_none() || entry.state.status != BackgroundTaskStatus::Running {
        return;
    }
    emitter.tool_progress(&ToolProgressData {
        tool_call_id: entry.tool_use_id.clone(),
        execution_mode: ToolExecutionMode::Background,
        cancellable: true,
        update: ToolProgressUpdate::Other {
            payload: json!({
                "task_id": entry.state.task_id,
                "description": entry.state.description,
                "summary": entry.state.summary,
            }),
        },
    });
}

/// Report a finished background command on its card.
///
/// Returns whether the entry has been dealt with and the caller may drop it.
/// Every caller drops it once this has run, so a `false` mistaken for a
/// completion strands the card open with nothing left that could ever close
/// it — which is exactly how a finished command kept a "Running" row in the
/// in-flight tray forever.
#[must_use]
fn emit_background_task_completion(emitter: &TurnEmitter, entry: &BackgroundTaskEntry) -> bool {
    let Some(tool_name) = entry.tool_name.as_deref() else {
        return false;
    };
    let outcome = if let Some(result) = entry.output.as_ref()
        && entry.state.status != BackgroundTaskStatus::Stopped
    {
        if result.exit_code == 0 {
            ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::RunCommand {
                    exit_code: result.exit_code,
                    stdout: result.stdout.clone(),
                    stderr: result.stderr.clone(),
                },
            }
        } else {
            ToolExecutionOutcome::Failed {
                message: "Background command exited non-zero".to_owned(),
                details: Some(if result.stderr.trim().is_empty() {
                    result.stdout.clone()
                } else {
                    result.stderr.clone()
                }),
                normalization_failure: None,
                result: None,
            }
        }
    } else {
        match entry.state.status {
            // Reporting a success here invents an exit code and an empty
            // stdout for a command whose output was never read, and renders
            // identically to a command that really did print nothing — which
            // is how the output of every background command was lost without
            // anyone ever seeing an error. Staying silent is no better: a
            // terminal notification is the last thing the CLI ever says about
            // this command, so deferring to whoever owns the result defers to
            // nobody, and the card stays open forever.
            BackgroundTaskStatus::Completed => ToolExecutionOutcome::Failed {
                message: "Tyde could not read this command's output".to_owned(),
                details: Some(entry.state.output_unavailable.clone().unwrap_or_else(|| {
                    "the completion notification named no output file".to_owned()
                })),
                normalization_failure: None,
                result: None,
            },
            BackgroundTaskStatus::Stopped => ToolExecutionOutcome::Cancelled {
                message: "Background command stopped".to_owned(),
            },
            BackgroundTaskStatus::Failed | BackgroundTaskStatus::Unknown => {
                let message = entry
                    .state
                    .summary
                    .as_deref()
                    .and_then(normalize_nonempty)
                    .unwrap_or_else(|| "Background command failed".to_owned());
                ToolExecutionOutcome::Failed {
                    message: first_line_trimmed(&message, 140),
                    details: Some(message),
                    normalization_failure: None,
                    result: None,
                }
            }
            BackgroundTaskStatus::Running => return false,
        }
    };
    // A false here means the card is already closed or the emitter never knew
    // the request, and it has surfaced that itself. Neither is fixed by
    // holding the entry back.
    let _ = emit_tool_completion_for_known_request(emitter, &entry.tool_use_id, tool_name, outcome);
    true
}

fn emit_tool_completion_for_known_request(
    emitter: &TurnEmitter,
    tool_call_id: &str,
    tool_name: &str,
    outcome: ToolExecutionOutcome,
) -> bool {
    if !emitter.has_pending_tool_request(tool_call_id) {
        // Not pending has two very different causes, and only one is a defect.
        //
        // A long-running foreground `Bash` is *also* tracked as a background
        // task by the CLI, so both paths report the same `tool_use_id`. The
        // foreground result lands first and completes the request; the
        // background task's terminal status then arrives for a tool that has
        // already finished. That second completion is redundant, not wrong —
        // reporting it as a backend error puts a red card in the user's chat
        // for a tool that ran fine.
        //
        // A completion for an id the emitter has never seen is a real protocol
        // violation and still surfaces.
        if emitter.has_known_tool_request(tool_call_id) {
            tracing::debug!(
                tool_call_id,
                tool_name,
                "ignoring duplicate Claude tool completion for an already-finished request"
            );
            return false;
        }
        tracing::error!(
            tool_call_id,
            tool_name,
            "Claude tool completion had no pending declared request"
        );
        emitter.backend_error(
            "Claude emitted a tool completion without a pending declared provider-response request",
        );
        return false;
    }
    emitter.tool_completed(tool_call_id, outcome);
    true
}

fn drain_background_task_entries(registry: &mut BackgroundTaskRegistry) {
    let BackgroundTaskRegistry {
        entries,
        command_modes,
        ..
    } = registry;
    for (_, mut entry) in entries.drain() {
        command_modes.remove(&entry.tool_use_id);
        if entry.execution_mode != Some(ToolExecutionMode::Background) {
            continue;
        }
        let Some(owner) = entry.owner.as_deref() else {
            continue;
        };
        if entry.tool_name.is_none() {
            continue;
        }
        if !entry.terminal_notification_received {
            entry.state.status = BackgroundTaskStatus::Stopped;
            entry.state.summary = Some(
                "Claude process exited before the background command reported final output"
                    .to_string(),
            );
            entry.state.output_unavailable =
                Some("Background command output unavailable after Claude process exit".to_string());
        }
        let _ = emit_background_task_completion(owner, &entry);
    }
    command_modes.clear();
}

fn map_background_task_patch_status(raw: &str) -> BackgroundTaskStatus {
    match raw {
        "running" => BackgroundTaskStatus::Running,
        "completed" => BackgroundTaskStatus::Completed,
        "killed" | "stopped" => BackgroundTaskStatus::Stopped,
        "failed" | "error" => BackgroundTaskStatus::Failed,
        other => {
            tracing::warn!("unknown background task_updated patch status: {other:?}");
            BackgroundTaskStatus::Unknown
        }
    }
}

/// Consume a `local_bash` background-command task frame if `value` is
/// one. Like `handle_workflow_task_frame`, this runs pre-gate in
/// `read_claude_stdout_persistent`: a backgrounded command outlives the
/// turn that launched it, and its terminal frames can arrive between
/// turns where the per-turn path would drop them.
///
/// Captured lifecycles (Claude Code 2.1.217):
/// `task_started` (task_type `local_bash`) → on natural completion
/// `task_updated {patch: {status: "completed"}}` then `task_notification
/// {status: "completed", summary}` — or, when the session ends while the
/// command still runs, `task_updated {patch: {status: "killed"}}` then
/// `task_notification {status: "stopped"}`. There are no `task_progress`
/// frames for bash tasks, and `task_updated`/`task_notification` carry
/// no task_type — membership in the registry seeded by `task_started` is
/// the filter. Ownership may be absent on the start frame, so it is resolved
/// from positive tool-request evidence and retried on later lifecycle frames.
/// Once resolved, the owner remains fixed for the detached lifetime.
fn handle_background_bash_task_frame_with_owners(
    value: &Value,
    registry: &mut BackgroundTaskRegistry,
    root_emitter: &Arc<TurnEmitter>,
    subagent_streams: &HashMap<String, SubAgentStream>,
) -> bool {
    let BackgroundTaskRegistry {
        entries: background_tasks,
        command_modes,
        ..
    } = registry;
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return false;
    }
    let Ok(system) = parse_claude_system_frame(value) else {
        return false;
    };
    let Some(task_id) = system.task_id.as_deref().and_then(normalize_nonempty) else {
        return false;
    };

    match system.event() {
        ClaudeSystemEvent::TaskStarted => {
            if system.task_type.as_deref() != Some("local_bash") {
                return false;
            }
            let Some(tool_use_id) = system.tool_use_id.as_deref().and_then(normalize_nonempty)
            else {
                tracing::warn!("ignoring local_bash task_started without tool_use_id: {value}");
                return true;
            };
            let parent_tool_use_id = background_task_parent_tool_use_id(value).map(str::to_owned);
            let owner = resolve_background_task_owner(
                &tool_use_id,
                parent_tool_use_id.as_deref(),
                root_emitter,
                subagent_streams,
            );
            let tool_name = owner
                .as_deref()
                .and_then(|owner| owner.tool_request_name(&tool_use_id));
            let command = owner
                .as_deref()
                .and_then(|owner| owner.tool_request_command(&tool_use_id));
            let mut entry = BackgroundTaskEntry {
                tool_use_id,
                tool_name,
                owner,
                parent_tool_use_id,
                execution_mode: None,
                state: BackgroundTaskState {
                    task_id: task_id.clone(),
                    description: command,
                    status: BackgroundTaskStatus::Running,
                    summary: None,
                    output_unavailable: None,
                },
                output: None,
                output_path: None,
                terminal_notification_received: false,
            };
            entry.execution_mode =
                background_task_execution_mode(&entry, command_modes, subagent_streams);
            if system.is_backgrounded == Some(true) {
                move_background_task_to_background(&mut entry, command_modes, subagent_streams);
            }
            tracing::debug!(
                task_id,
                tool_use_id = entry.tool_use_id,
                parent_tool_use_id = entry.parent_tool_use_id.as_deref().unwrap_or(""),
                owner_resolved = entry.owner.is_some(),
                execution_mode = ?entry.execution_mode,
                "registered Bash task ownership"
            );
            if let Some(owner) = entry.owner.as_deref()
                && entry.tool_name.is_some()
                && entry.execution_mode == Some(ToolExecutionMode::Background)
            {
                emit_background_task_snapshot(owner, &entry);
            }
            background_tasks.insert(task_id, entry);
            true
        }
        ClaudeSystemEvent::TaskUpdated => {
            let Some(entry) = background_tasks.get_mut(&task_id) else {
                return false;
            };
            refresh_background_task_owner(value, entry, root_emitter, subagent_streams);
            entry.execution_mode = entry
                .execution_mode
                .or_else(|| background_task_execution_mode(entry, command_modes, subagent_streams));
            let patch = system.patch.as_ref();
            if patch.and_then(|patch| patch.is_backgrounded) == Some(true)
                && entry.execution_mode != Some(ToolExecutionMode::Background)
            {
                move_background_task_to_background(entry, command_modes, subagent_streams);
                tracing::debug!(
                    task_id,
                    tool_use_id = entry.tool_use_id,
                    "Claude moved a foreground Bash task to the background"
                );
                if entry.state.status == BackgroundTaskStatus::Running
                    && let Some(owner) = entry.owner.as_deref()
                {
                    emit_background_task_snapshot(owner, entry);
                }
            }
            if let Some(path) = patch
                .and_then(|patch| patch.output_file.as_ref().or(patch.path.as_ref()))
                .map(String::as_str)
                .and_then(normalize_nonempty)
            {
                entry.output_path = Some(path);
            }
            let Some(status) = patch.and_then(|patch| patch.status.as_deref()) else {
                // A patch with no status (e.g. output-file bookkeeping)
                // changes nothing the tray renders.
                return true;
            };
            let next_status = map_background_task_patch_status(status);
            if entry.state.status != BackgroundTaskStatus::Running {
                if next_status != entry.state.status {
                    tracing::warn!(
                        task_id,
                        current_status = ?entry.state.status,
                        ?next_status,
                        "ignoring background Bash status regression after terminal update"
                    );
                }
                return true;
            }
            entry.state.status = next_status;
            if entry.state.status == BackgroundTaskStatus::Running
                && entry.execution_mode == Some(ToolExecutionMode::Background)
                && let Some(owner) = entry.owner.as_ref().map(Arc::clone)
            {
                emit_background_task_snapshot(&owner, entry);
            }
            true
        }
        ClaudeSystemEvent::TaskNotification => {
            let Some(entry) = background_tasks.get_mut(&task_id) else {
                return false;
            };
            refresh_background_task_owner(value, entry, root_emitter, subagent_streams);
            entry.execution_mode = entry
                .execution_mode
                .or_else(|| background_task_execution_mode(entry, command_modes, subagent_streams));
            entry.state.status = match system.status.as_deref() {
                Some("completed") => BackgroundTaskStatus::Completed,
                Some("stopped") | Some("killed") => BackgroundTaskStatus::Stopped,
                Some("failed") | Some("error") => BackgroundTaskStatus::Failed,
                other => {
                    tracing::warn!("unknown background task_notification status: {other:?}");
                    BackgroundTaskStatus::Unknown
                }
            };
            entry.state.summary = system.summary.as_deref().and_then(normalize_nonempty);
            let output_path = system
                .output_file
                .as_deref()
                .or(system.path.as_deref())
                .or(entry.output_path.as_deref());
            tracing::debug!(
                task_id,
                tool_use_id = entry.tool_use_id,
                status = ?entry.state.status,
                summary = entry.state.summary.as_deref().unwrap_or("<none>"),
                output_path = output_path.unwrap_or("<none>"),
                "terminal background task notification"
            );
            // A long-running foreground `Bash` is mirrored as a task too, and
            // its terminal notification names no output file because the CLI
            // is not reporting a command result here — the foreground
            // `tool_result` is. Only a notification that names a file is
            // reporting output, and only then is a missing one a defect.
            if let Some(output_path) = output_path.map(str::trim).filter(|path| !path.is_empty()) {
                match capture_background_command_output(output_path, entry.state.summary.as_deref())
                {
                    Ok(output) => entry.output = Some(output),
                    Err(reason) => {
                        tracing::error!(
                            task_id,
                            output_path,
                            reason,
                            "background command output capture failed"
                        );
                        entry.state.output_unavailable = Some(reason);
                    }
                }
            }
            entry.terminal_notification_received = true;
            let mut completion_emitted = false;
            if let Some(owner) = entry.owner.as_deref()
                && entry.tool_name.is_some()
                && let Some(execution_mode) = entry.execution_mode
            {
                // A foreground `Bash` is mirrored as a task too, and its own
                // `tool_result` closes the card, so there is nothing to emit
                // for one here.
                completion_emitted = execution_mode != ToolExecutionMode::Background
                    || emit_background_task_completion(owner, entry);
            } else {
                tracing::error!(
                    task_id,
                    tool_use_id = entry.tool_use_id,
                    parent_tool_use_id = entry.parent_tool_use_id.as_deref().unwrap_or(""),
                    "retaining terminal background task frame until ownership resolves"
                );
            }
            if completion_emitted && let Some(entry) = background_tasks.remove(&task_id) {
                forget_background_task_execution_mode(&entry, command_modes, subagent_streams);
            }
            true
        }
        _ => false,
    }
}

async fn confirm_subagent_spawns(
    value: &Value,
    emitter: &dyn SubAgentEmitter,
    inner: &Arc<ClaudeInner>,
    turn: &mut PersistentStdoutTurnState,
    streams: &mut HashMap<String, SubAgentStream>,
    ledger: &mut SubAgentLedger,
) {
    let task_started = value.get("type").and_then(Value::as_str) == Some("system")
        && value.get("subtype").and_then(Value::as_str) == Some("task_started")
        && value.get("task_type").and_then(Value::as_str) == Some("local_agent");
    let correlated_spawn = extract_parent_tool_use_id(value)
        .filter(|id| ledger.pending_spawns.contains_key(*id) && !ledger.known.contains(*id));
    let native_results = if value.get("type").and_then(Value::as_str) == Some("user")
        && extract_parent_tool_use_id(value).is_none()
    {
        value
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            .filter_map(|block| {
                let id = block.get("tool_use_id").and_then(Value::as_str)?;
                ledger.pending_spawns.contains_key(id).then(|| {
                    (
                        id.to_owned(),
                        block.get("is_error").and_then(Value::as_bool) == Some(true),
                    )
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if !task_started && correlated_spawn.is_none() && native_results.is_empty() {
        return;
    }

    // Native execution can precede message_stop. Declare the completed parent
    // calls without ending their response before registering/routing its child.
    declare_open_response_tool_calls(
        &mut turn.summary,
        &mut turn.segment,
        inner,
        &turn.current_message_id,
    );
    if task_started {
        detect_subagent_task_system_spawns(value, emitter, &inner.emitter, streams, ledger).await;
    }
    if let Some(parent_id) = correlated_spawn
        && inner.emitter.has_known_tool_request(parent_id)
        && let Some(spec) = ledger.pending_spawns.remove(parent_id)
    {
        ensure_subagent_stream(
            emitter,
            &inner.emitter,
            streams,
            spec,
            SubAgentSpawnConfirmation::ChildFrame,
        )
        .await;
    }
    for (id, failed) in native_results {
        if failed {
            ledger.pending_spawns.remove(&id);
            tracing::info!(
                relay_present = streams.contains_key(&id),
                "Claude native child attempt failed"
            );
        } else if !ledger.known.contains(&id)
            && inner.emitter.has_known_tool_request(&id)
            && let Some(spec) = ledger.pending_spawns.remove(&id)
        {
            ensure_subagent_stream(
                emitter,
                &inner.emitter,
                streams,
                spec,
                SubAgentSpawnConfirmation::SuccessfulToolResult,
            )
            .await;
        }
    }
}

async fn detect_subagent_task_system_spawns(
    value: &Value,
    emitter: &dyn SubAgentEmitter,
    parent_emitter: &Arc<TurnEmitter>,
    streams: &mut HashMap<String, SubAgentStream>,
    ledger: &mut SubAgentLedger,
) {
    let SubAgentLedger {
        known: known_subagent_ids,
        pending_spawns,
        parked,
    } = ledger;
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return;
    }

    let Ok(system) = parse_claude_system_frame(value) else {
        return;
    };

    if system.event() != ClaudeSystemEvent::TaskStarted {
        return;
    }

    let task_type = system
        .task_type
        .as_deref()
        .and_then(normalize_nonempty)
        .unwrap_or_default();
    if task_type != "local_agent" {
        return;
    }

    let Some(tool_use_id) = system.tool_use_id.as_deref().and_then(normalize_nonempty) else {
        tracing::debug!("ignoring Claude task_started without tool_use_id");
        return;
    };
    if !parent_emitter.has_known_tool_request(&tool_use_id) {
        return;
    }
    if known_subagent_ids.contains(&tool_use_id) && !streams.contains_key(&tool_use_id) {
        pending_spawns.remove(&tool_use_id);
        tracing::warn!("Claude native start arrived after its confirmed child stream closed");
        return;
    }
    let native_task_id = system.task_id.as_deref().and_then(normalize_nonempty);
    if task_stream_mut(streams, &tool_use_id).is_none()
        && let Some(mut relay) = native_task_id
            .as_deref()
            .and_then(|task_id| parked.remove(task_id))
    {
        // A `SendMessage` resume of a finished native agent: same task id,
        // new anchoring tool call. Continue in the agent's existing relay,
        // or register it again if the host closed that relay meanwhile.
        pending_spawns.remove(&tool_use_id);
        if relay.relay_events.is_closed() {
            tracing::info!("Re-registering resumed Claude native child after its relay closed");
            let description = system
                .prompt
                .as_deref()
                .or(system.description.as_deref())
                .and_then(normalize_nonempty)
                .unwrap_or_else(|| relay.agent_name.clone());
            relay = match register_subagent_relay(
                emitter,
                relay.route_key,
                relay.agent_name,
                description,
                task_type,
                None,
            )
            .await
            {
                Ok(relay) => relay,
                Err(error) => {
                    parent_emitter.backend_error(&format!(
                        "Claude child relay registration failed for resumed tool '{tool_use_id}': {error}"
                    ));
                    return;
                }
            };
        } else {
            tracing::info!("Resuming Claude native child in its existing relay");
        }
        let route_key = relay.route_key.clone();
        let mut stream = open_subagent_stream(
            relay,
            tool_use_id,
            None,
            parent_emitter,
            SubAgentExecution::Background,
        );
        stream.native_task_id = native_task_id;
        streams.insert(route_key, stream);
        return;
    }

    let task_name = system.description.as_deref().and_then(normalize_nonempty);
    let prompt = system.prompt.as_deref().and_then(normalize_nonempty);
    let name = task_name.clone().unwrap_or_else(|| "Agent".to_string());
    let description = prompt
        .clone()
        .or_else(|| task_name.clone())
        .unwrap_or_else(|| name.clone());

    let spec = match pending_spawns.remove(&tool_use_id) {
        Some(spec) => spec,
        None => SubAgentSpawnSpec {
            tool_use_id: tool_use_id.clone(),
            parent_tool_name: None,
            name,
            description,
            agent_type: task_type,
            session_id_hint: None,
            execution: SubAgentExecution::Unknown,
        },
    };
    ensure_subagent_stream(
        emitter,
        parent_emitter,
        streams,
        spec,
        SubAgentSpawnConfirmation::NativeTaskStarted,
    )
    .await;
    if let Some(stream) = streams.get_mut(&tool_use_id) {
        stream.native_task_id = native_task_id;
    }
}

/// Captured Claude Code local-agent lifecycle:
/// `task_started { task_id, tool_use_id, task_type: "local_agent" }` seeds
/// correlation, then `task_progress` and sometimes `task_notification` carry
/// `usage.total_tokens`. Only that numeric field is authoritative here;
/// summaries and status prose are never parsed as accounting data.
fn observe_local_agent_task_usage(
    inner: &ClaudeInner,
    value: &Value,
    task_to_tool_use: &mut HashMap<String, String>,
    streams: &mut HashMap<String, SubAgentStream>,
) {
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return;
    }
    let Ok(system) = parse_claude_system_frame(value) else {
        return;
    };
    let event = system.event();
    let is_notification = event == ClaudeSystemEvent::TaskNotification;
    if event == ClaudeSystemEvent::TaskStarted
        && system.task_type.as_deref() == Some("local_agent")
        && let (Some(task_id), Some(tool_use_id)) =
            (system.task_id.as_deref(), system.tool_use_id.as_deref())
    {
        task_to_tool_use.insert(task_id.to_owned(), tool_use_id.to_owned());
        let mut tasks = inner
            .native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned");
        tasks.insert(
            task_id.to_owned(),
            NativeSubagentTask {
                tool_use_id: tool_use_id.to_owned(),
                background: system.is_backgrounded == Some(true),
            },
        );
    }
    let detached = match event {
        ClaudeSystemEvent::TaskStarted => system.is_backgrounded,
        ClaudeSystemEvent::TaskUpdated => system
            .patch
            .as_ref()
            .and_then(|patch| patch.is_backgrounded),
        _ => None,
    };
    if detached == Some(true)
        && let Some(task_id) = system.task_id.as_deref()
    {
        let tool_use_id = inner
            .native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .get_mut(task_id)
            .map(|task| {
                task.background = true;
                task.tool_use_id.clone()
            });
        if let Some(tool_use_id) = tool_use_id
            && let Some(stream) = task_stream_mut(streams, &tool_use_id)
        {
            stream.execution = SubAgentExecution::Background;
            // Only the session's own cards address its process.
            stream.stoppable = Arc::ptr_eq(&stream.parent_emitter, &inner.emitter);
            queue_subagent_progress(stream, false);
            flush_subagent_progress(stream);
        }
    }
    if !matches!(
        &event,
        ClaudeSystemEvent::TaskProgress | ClaudeSystemEvent::TaskNotification
    ) {
        return;
    }
    let tool_use_id = system
        .tool_use_id
        .as_deref()
        .or_else(|| {
            system
                .task_id
                .as_deref()
                .and_then(|task_id| task_to_tool_use.get(task_id).map(String::as_str))
        })
        .map(str::to_owned);
    if let Some(tool_use_id) = tool_use_id
        && let Some(total_tokens) = system.usage.and_then(|usage| usage.total_tokens)
        && let Some(stream) = task_stream_mut(streams, &tool_use_id)
        && stream
            .reported_total_tokens
            .is_none_or(|reported| total_tokens > reported)
    {
        stream.reported_total_tokens = Some(total_tokens);
        stream.inner.emitter.total_only_token_usage(total_tokens);
    }
    if is_notification && let Some(task_id) = system.task_id {
        task_to_tool_use.remove(&task_id);
        inner
            .native_subagent_tasks
            .lock()
            .expect("Claude native subagent task mutex poisoned")
            .remove(&task_id);
    }
}

fn normalize_stream_event_for_spawn(value: &Value) -> Option<Value> {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type == "stream_event" {
        let event = value.get("event")?;
        if event.is_object() {
            return Some(event.clone());
        }
        let event_name = event.as_str()?;
        if is_stream_event_type(event_name) {
            return Some(merge_data_with_type(
                event_name,
                value.get("data").unwrap_or(&Value::Null),
            ));
        }
        return None;
    }
    if is_stream_event_type(event_type) {
        return Some(value.clone());
    }
    None
}

fn track_pending_subagent_prompt_event(
    value: &Value,
    pending_prompts: &mut HashMap<u64, PendingSubAgentPrompt>,
    pending_spawns: &mut HashMap<String, SubAgentSpawnSpec>,
) {
    fn maybe_update_prompt_from_pending(
        pending: &PendingSubAgentPrompt,
        pending_spawns: &mut HashMap<String, SubAgentSpawnSpec>,
    ) {
        let Ok(parsed) = serde_json::from_str::<Value>(&pending.partial_json) else {
            return;
        };
        let description = extract_spawn_description(Some(&parsed));
        if let Some(spawn) = pending_spawns.get_mut(&pending.tool_use_id) {
            spawn.description = description;
            spawn.execution =
                claude_subagent_execution(parsed.get("run_in_background").and_then(Value::as_bool));
        }
    }

    let Some(event) = normalize_stream_event_for_spawn(value) else {
        return;
    };
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match event_type {
        "content_block_start" => {
            let Some(index) = content_block_index(&event) else {
                return;
            };
            let Some(block) = event.get("content_block") else {
                return;
            };
            let Some((tool_use_id, _name, _description, _agent_type)) = extract_spawn_info(block)
            else {
                return;
            };
            pending_prompts.insert(
                index,
                PendingSubAgentPrompt {
                    tool_use_id: tool_use_id.clone(),
                    partial_json: String::new(),
                },
            );
        }
        "content_block_delta" => {
            let Some(index) = content_block_index(&event) else {
                return;
            };
            let Some(delta) = event.get("delta") else {
                return;
            };
            if delta.get("type").and_then(Value::as_str) != Some("input_json_delta") {
                return;
            }
            let Some(partial) = extract_tool_json_delta(delta) else {
                return;
            };
            let Some(pending) = pending_prompts.get_mut(&index) else {
                return;
            };
            pending.partial_json.push_str(partial);
            maybe_update_prompt_from_pending(pending, pending_spawns);
        }
        "content_block_stop" => {
            let Some(index) = content_block_index(&event) else {
                return;
            };
            if let Some(pending) = pending_prompts.remove(&index) {
                maybe_update_prompt_from_pending(&pending, pending_spawns);
            }
        }
        "message_stop" => {
            for pending in pending_prompts.values() {
                maybe_update_prompt_from_pending(pending, pending_spawns);
            }
            pending_prompts.clear();
        }
        _ => {}
    }
}

fn record_subagent_spawn_requests(
    value: &Value,
    pending_prompts: &mut HashMap<u64, PendingSubAgentPrompt>,
    pending_spawns: &mut HashMap<String, SubAgentSpawnSpec>,
) {
    track_pending_subagent_prompt_event(value, pending_prompts, pending_spawns);

    let blocks = collect_tool_use_blocks(value);
    for block in blocks {
        let block_name = block.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        if let Some((tool_use_id, name, description, agent_type)) = extract_spawn_info(&block) {
            let requested_execution = claude_subagent_execution(extract_run_in_background(&block));
            let spec = SubAgentSpawnSpec {
                tool_use_id: tool_use_id.clone(),
                parent_tool_name: Some(block_name.to_owned()),
                name,
                description: description.clone(),
                agent_type,
                session_id_hint: None,
                execution: requested_execution,
            };
            pending_spawns.insert(tool_use_id, spec);
        }
    }
}

fn refine_confirmed_subagent_spawns(
    streams: &mut HashMap<String, SubAgentStream>,
    pending_spawns: &mut HashMap<String, SubAgentSpawnSpec>,
) {
    let ready = pending_spawns
        .keys()
        .filter(|tool_use_id| streams.contains_key(*tool_use_id))
        .cloned()
        .collect::<Vec<_>>();
    for tool_use_id in ready {
        let Some(spec) = pending_spawns.remove(&tool_use_id) else {
            continue;
        };
        if let Some(stream) = streams.get_mut(&tool_use_id) {
            update_subagent_stream(stream, spec);
        }
    }
}

/// Terminal sub-agent data the CLI reports only *outside* the child's
/// correlated stream. The CLI never forwards the child's final assistant
/// turn as a `parent_tool_use_id` frame (verified against 2.1.217): the
/// final text travels solely in the parent's Task `tool_use_result` (and,
/// for background agents, the `task_notification` summary), and the final
/// API call's usage solely in `tool_use_result.usage`. Without carrying
/// these into finalization, the child chat ends on an empty placeholder
/// and the final turn's output tokens go unreported.
#[derive(Default)]
struct SubAgentFinalOutcome {
    text: Option<String>,
    usage: Option<Value>,
}

/// Pull the child's final message and last-call usage from a Task
/// tool_result frame's frame-level `tool_use_result` object.
fn extract_subagent_final_outcome(value: &Value) -> SubAgentFinalOutcome {
    let Some(result) = value.get("tool_use_result") else {
        return SubAgentFinalOutcome::default();
    };
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|text| !text.trim().is_empty());
    // Normalize the CLI's raw usage keys (`cache_read_input_tokens`,
    // missing `total_tokens`) into the canonical shape `add_token_usage`
    // and the emitters consume.
    let usage = parse_token_usage(result.get("usage"));
    SubAgentFinalOutcome { text, usage }
}

/// Detect tool_result events for sub-agent tools and finalize the sub-agent.
async fn detect_subagent_completions(
    value: &Value,
    inner: &ClaudeInner,
    streams: &mut HashMap<String, SubAgentStream>,
) {
    // tool_result appears in "user" type messages with content blocks
    let msg_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if msg_type != "user" {
        return;
    }
    let content = match value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    {
        Some(c) => c,
        None => return,
    };
    // `tool_use_result` is frame-level, so it can describe only one
    // tool_result; hand it to the first matching stream and no other.
    let mut final_outcome = Some(extract_subagent_final_outcome(value));
    for block in content {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if block_type != "tool_result" {
            continue;
        }
        let tool_use_id = match block.get("tool_use_id").and_then(Value::as_str) {
            Some(id) => id,
            None => continue,
        };
        if inner.native_subagent_runs_in_background(tool_use_id) {
            continue;
        }
        let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
        // A background sub-agent's tool_result is the synthetic "launched"
        // placeholder — its real output streams *afterwards*. Keep the stream
        // alive; it is finalized on the `task_notification` completion frame
        // (see `finalize_background_subagent_completion`).
        if !failed
            && matches!(
                streams.get(tool_use_id).map(|stream| stream.execution),
                Some(SubAgentExecution::Background | SubAgentExecution::Unknown)
            )
        {
            continue;
        }
        if let Some(mut stream) = streams.remove(tool_use_id) {
            stream.execution_failed |= failed;
            let outcome = if failed {
                SubAgentFinalOutcome::default()
            } else {
                final_outcome.take().unwrap_or_default()
            };
            finalize_subagent_stream(&mut stream, outcome);
        }
    }
}

/// Flush and close out a sub-agent stream, emitting its final progress stats.
/// `outcome` carries the final assistant text/usage the CLI reports outside
/// the correlated stream (see `SubAgentFinalOutcome`); callers with no such
/// data (process exit) pass `SubAgentFinalOutcome::default()`.
fn finalize_subagent_stream(stream: &mut SubAgentStream, outcome: SubAgentFinalOutcome) {
    flush_pending_tool_uses_with_fallback(&mut stream.summary, &mut stream.segment);
    if let Some(text) = outcome
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        // The terminal payload follows execution of the child's tools. Some
        // CLI paths omit that response's correlated frames, leaving the earlier
        // tool response open when the parent's result supplies the final text.
        if !stream.summary.tool_calls.is_empty() {
            tracing::info!(
                provider_message_id = ?stream.segment.current_claude_message_id,
                tool_count = stream.summary.tool_calls.len(),
                "Closing Claude child tool response before terminal reply"
            );
            close_current_phase(&mut stream.summary, &mut stream.segment, &stream.inner);
        }
        stream.summary.assistant_text = Some(text.to_owned());
    }
    if let Some(usage) = outcome.usage {
        stream.summary.usage = Some(match stream.summary.usage.take() {
            Some(existing) => add_token_usage(Some(&existing), &usage),
            None => usage,
        });
    }
    if phase_has_pending_output(&stream.summary, &stream.segment) {
        // The child's previous phase closed on its last tool_result, so an
        // injected final message opens a fresh segment: a StreamStart may
        // still be owed before the closing StreamEnd (no-op otherwise).
        let base_message_id = stream.message_id.clone();
        let mut terminal_message_id = base_message_id.clone();
        let model = stream.summary.model.clone();
        maybe_emit_next_stream_start(
            &mut stream.summary,
            &mut stream.segment,
            &stream.inner,
            &base_message_id,
            &mut terminal_message_id,
            model,
        );
        stream.message_id = terminal_message_id;
        close_current_subagent_phase(&mut stream.summary, &mut stream.segment, &stream.inner);
    } else if let Some(turn_usage) = subagent_terminal_usage(&stream.summary, &stream.segment) {
        let base_message_id = stream.message_id.clone();
        let mut terminal_message_id = base_message_id.clone();
        let model = stream.summary.model.clone();
        maybe_emit_next_stream_start(
            &mut stream.summary,
            &mut stream.segment,
            &stream.inner,
            &base_message_id,
            &mut terminal_message_id,
            model,
        );
        stream.message_id = terminal_message_id;
        stream.inner.emit_placeholder_stream_end(
            stream.summary.model.clone(),
            Some(turn_usage),
            None,
        );
    }
    if stream.inner.emitter.is_stream_open() {
        stream.inner.emit_placeholder_stream_end(
            stream.summary.model.clone(),
            subagent_terminal_usage(&stream.summary, &stream.segment),
            None,
        );
    }
    close_terminal_tool_requests(&mut stream.summary, &stream.inner, false);
    // Child liveness is owned by the child stream, not by the parent Task
    // card's completed progress snapshot. Without an explicit idle marker the
    // relay agent can remain Active after its final StreamEnd (or forever when
    // the notification has no renderable text/usage). Through the inner so a
    // resumed run of this child can mark the relay active again.
    stream.inner.emit_typing_status(false);
    // Unthrottled final update with the closing stats.
    queue_subagent_progress(stream, true);
    flush_subagent_progress(stream);
}

fn close_current_subagent_phase(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
) {
    let turn_usage = subagent_terminal_usage(summary, segment);
    close_current_phase_with_turn_usage(summary, segment, inner, turn_usage);
}

fn subagent_terminal_usage(
    summary: &ClaudeStdoutSummary,
    segment: &SegmentState,
) -> Option<ClaudeTurnUsage> {
    let usage = match summary.result_turn_usage.as_ref() {
        Some(usage) => usage.clone(),
        None => {
            if summary.unmeasured_request_count != 0 {
                return None;
            }
            match summary.usage.as_ref() {
                Some(usage) => add_token_usage(summary.accumulated_request_usage.as_ref(), usage),
                None if phase_has_pending_output(summary, segment) => return None,
                None => summary.accumulated_request_usage.clone()?,
            }
        }
    };
    Some(ClaudeTurnUsage {
        turn: usage.clone(),
        cumulative: Some(usage),
    })
}

/// Finalize a background sub-agent when its `task_notification` completion
/// frame arrives. These frames flow on the parent stream (no
/// `parent_tool_use_id`) and keep coming after the parent's turn `result`,
/// so this runs pre-gate in `read_claude_stdout_persistent`.
fn finalize_background_subagent_completion(
    value: &Value,
    streams: &mut HashMap<String, SubAgentStream>,
    parked: &mut ParkedSubAgents,
) {
    if value.get("type").and_then(Value::as_str) != Some("system") {
        return;
    }
    if value.get("subtype").and_then(Value::as_str) != Some("task_notification") {
        return;
    }
    let Some(tool_use_id) = value
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    if let Some(stream) = task_stream_mut(streams, tool_use_id)
        .filter(|stream| stream.execution != SubAgentExecution::Foreground)
    {
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        // On a completed agent the notification `summary` is the child's
        // final assistant text — the only carrier of it for background
        // agents. Other statuses describe the failure, not the answer.
        // No usage here: the notification reports only an unsplittable
        // total, and fabricating an input/output split would be dishonest.
        let text = (status == "completed")
            .then(|| value.get("summary").and_then(Value::as_str))
            .flatten()
            .map(str::to_owned);
        if status != "completed" {
            stream.execution_failed = true;
        }
        stream.pending_terminal = Some((status.to_string(), text));
        // Only background runs report completion through task_notification.
        // A run anchored to a non-spawn call (a `SendMessage` resume) never
        // learns its execution from a spawn block, so the notification
        // settles it.
        stream.execution = SubAgentExecution::Background;
        if let Some(task_id) = value
            .get("task_id")
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
        {
            stream.native_task_id = Some(task_id);
        }
    }
    finalize_ready_background_subagents(streams, parked);
}

/// The run a `task_*` frame's `tool_use_id` anchors. A resumed run is keyed
/// by its original route but anchored to the resuming call.
fn task_stream_mut<'a>(
    streams: &'a mut HashMap<String, SubAgentStream>,
    tool_use_id: &str,
) -> Option<&'a mut SubAgentStream> {
    streams
        .values_mut()
        .find(|stream| stream.parent_tool_use_id == tool_use_id)
}

fn finalize_ready_background_subagents(
    streams: &mut HashMap<String, SubAgentStream>,
    parked: &mut ParkedSubAgents,
) {
    let ready = streams
        .iter()
        .filter(|(_, stream)| {
            stream.execution == SubAgentExecution::Background
                && stream.pending_terminal.is_some()
                && !stream.inner.emitter.has_pending_background_tools()
        })
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for id in ready {
        let mut stream = streams.remove(&id).expect("ready subagent disappeared");
        let (status, text) = stream
            .pending_terminal
            .take()
            .expect("ready subagent lost terminal outcome");
        let succeeded = status == "completed" && !stream.execution_failed;
        let parent_emitter = stream.parent_emitter.clone();
        let parent_tool_use_id = stream.parent_tool_use_id.clone();
        let parent_tool_name = stream.parent_tool_name.clone();
        finalize_subagent_stream(&mut stream, SubAgentFinalOutcome { text, usage: None });
        if let Some(task_id) = stream.native_task_id.take() {
            parked.insert(
                task_id,
                ParkedSubAgent {
                    route_key: id,
                    inner: stream.inner,
                    agent_id: stream.agent_id,
                    agent_name: stream.agent_name,
                    name_update_tx: stream.name_update_tx,
                    relay_events: stream.relay_events,
                },
            );
        }
        if succeeded {
            let _ = emit_tool_completion_for_known_request(
                &parent_emitter,
                &parent_tool_use_id,
                &parent_tool_name,
                ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::Other {
                        result: json!({ "status": status }),
                    },
                },
            );
        } else {
            let reason = if status == "completed" {
                "Background agent reported a failed tool execution".to_string()
            } else {
                format!("Background agent ended with status '{status}'")
            };
            // Mirrors `emit_tool_completion_for_known_request`: `fail_pending_tool`
            // returns false for two unrelated states, and only one is a defect.
            //
            // The parent card can legitimately be finished already — cancelled
            // by the idle sweep or a user interrupt during the window before the
            // sub-agent's first progress snapshot promotes it to background. A
            // late failure for a card that already reached a terminal state is
            // redundant, not a protocol violation, and raising an error card for
            // it puts a red row in the chat for a sub-agent that merely failed.
            //
            // An id the emitter has never seen is still a genuine violation.
            //
            // Either way `reason` cannot be attached to a finished card, so log
            // it rather than dropping the only explanation of why the agent
            // failed.
            if !parent_emitter.fail_pending_tool(&parent_tool_use_id, &reason) {
                if parent_emitter.has_known_tool_request(&parent_tool_use_id) {
                    tracing::warn!(
                        tool_call_id = parent_tool_use_id,
                        tool_name = parent_tool_name,
                        reason,
                        "background sub-agent failed after its parent tool card had already \
                         finished; reason could not be attached to the card"
                    );
                } else {
                    tracing::error!(
                        tool_call_id = parent_tool_use_id,
                        tool_name = parent_tool_name,
                        reason,
                        "background sub-agent failure had no known parent tool request"
                    );
                    parent_emitter.backend_error(
                        "Claude emitted a tool completion without a pending declared provider-response request",
                    );
                }
            }
        }
    }
}

/// Collect tool_use blocks from various event shapes.
fn collect_tool_use_blocks(value: &Value) -> Vec<Value> {
    let mut blocks = Vec::new();

    // From stream_event content_block_start
    if let Some(event) = normalize_stream_event_for_spawn(value) {
        let inner_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if inner_type == "content_block_start"
            && let Some(block) = event.get("content_block")
            && block.get("type").and_then(Value::as_str) == Some("tool_use")
        {
            blocks.push(block.clone());
        }
    }

    // From "assistant" messages with content array
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type == "assistant"
        && let Some(content) = value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
    {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                blocks.push(block.clone());
            }
        }
    }

    blocks
}

fn consume_claude_stream_value(
    value: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
) {
    consume_claude_stream_value_with_interrupt(
        value,
        summary,
        segment,
        inner,
        base_message_id,
        current_message_id,
        false,
    );
}

fn consume_claude_stream_value_with_interrupt(
    value: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
    interrupt_requested: bool,
) {
    if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
        let is_new_session = summary.session_id.as_deref() != Some(session_id);
        summary.session_id = Some(session_id.to_string());
        if is_new_session {
            inner.emitter.session_started(session_id);
        }
    }

    let message_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match message_type {
        "event" => {
            let event_name = value
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if event_name.is_empty() {
                return;
            }
            let data = value.get("data").unwrap_or(&Value::Null);
            consume_named_claude_event(
                event_name,
                data,
                summary,
                segment,
                inner,
                base_message_id,
                current_message_id,
            );
        }
        "system" => {
            // Never panic on CLI output — the system-frame format is
            // unversioned and grows new fields/subtypes over time.
            let system = match parse_claude_system_frame(value) {
                Ok(system) => system,
                Err(err) => {
                    tracing::warn!("Ignoring unparseable Claude system frame: {err}");
                    return;
                }
            };
            if let Some(model) = system.model.as_ref() {
                summary.model = Some(model.clone());
            }
            match system.event() {
                ClaudeSystemEvent::Init => {}
                ClaudeSystemEvent::Status => {}
                ClaudeSystemEvent::CompactBoundary => {
                    summary.control_event = Some(ClaudeControlEvent::ConversationCompacted);
                    if let Some(observation) = claude_live_compaction_observation(
                        value,
                        &system,
                        summary.session_id.as_deref(),
                    ) {
                        inner
                            .emitter
                            .compaction_event(&BackendCompactionEvent::Observed(Box::new(
                                observation,
                            )));
                    }
                }
                // Workflow and local_bash background-command task frames
                // are consumed pre-gate in `read_claude_stdout_persistent`
                // (they keep arriving between turns, when this per-turn
                // path never runs); anything reaching here is some other
                // task event with nothing to render.
                ClaudeSystemEvent::TaskStarted
                | ClaudeSystemEvent::TaskProgress
                | ClaudeSystemEvent::TaskNotification
                | ClaudeSystemEvent::BackgroundTasksChanged
                | ClaudeSystemEvent::TaskUpdated => {
                    let _ = (&system.task_id, &system.status, &system.summary);
                }
                ClaudeSystemEvent::ThinkingTokens => {}
                ClaudeSystemEvent::ApiRetry => {
                    let Some(attempt) = system.attempt else {
                        tracing::warn!(frame = %value, "Claude retry frame omitted attempt");
                        return;
                    };
                    let Some(max_retries) = system.max_retries else {
                        tracing::warn!(frame = %value, "Claude retry frame omitted max_retries");
                        return;
                    };
                    let Some(backoff_ms) = system.retry_delay_ms else {
                        tracing::warn!(frame = %value, "Claude retry frame omitted retry_delay_ms");
                        return;
                    };
                    let error = system
                        .error
                        .filter(|error| !error.trim().is_empty())
                        .or_else(|| system.error_status.map(|status| format!("HTTP {status}")));
                    let Some(error) = error else {
                        tracing::warn!(frame = %value, "Claude retry frame omitted provider error");
                        return;
                    };
                    inner.emitter.retry_attempt(RetryAttemptPayload {
                        attempt,
                        max_retries,
                        error: &error,
                        backoff_ms,
                    });
                }
                ClaudeSystemEvent::Unknown(subtype) => {
                    tracing::warn!("Ignoring unrecognized Claude system subtype: {subtype}");
                }
            }
        }
        "assistant" => {
            consume_assistant_message(
                value,
                summary,
                segment,
                inner,
                base_message_id,
                current_message_id,
            );
        }
        "user" => {
            consume_user_tool_result(
                value,
                summary,
                segment,
                inner,
                current_message_id,
                interrupt_requested,
            );
        }
        "result" => {
            if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
                summary.session_id = Some(session_id.to_string());
            }
            if let Some(text) = value.get("result").and_then(Value::as_str) {
                summary.result_text = Some(text.to_string());
            }
            if let Some(reasoning) = extract_reasoning_from_result(value) {
                summary.result_reasoning = Some(reasoning);
            }
            // result.usage aggregates the API calls made by this CLI invocation.
            // Store it separately from the latest per-call assistant usage.
            if let Some(usage) = parse_token_usage(value.get("usage")) {
                summary.result_turn_usage = Some(usage);
            }
            let _ = observe_claude_usage_diagnostic(
                summary,
                segment,
                inner,
                "native_result_usage",
                None,
                value.get("usage"),
            );
            // Extract contextWindow from result.modelUsage[model].contextWindow.
            // This is the only place Claude Code reports the actual context window.
            if let Some(model_usage) = value.get("modelUsage").and_then(Value::as_object) {
                let preferred_model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .or(summary.model.as_deref());
                summary.result_context_window =
                    extract_context_window_from_model_usage(model_usage, preferred_model);
                summary.context_window_model = preferred_model.map(str::to_owned);
                tracing::info!(
                    context_window = summary.result_context_window,
                    "Claude result supplied context window"
                );
            }
            let is_error = value
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_error {
                if let Some(message) = extract_result_error(value) {
                    summary.errors.push(message);
                } else if let Some(result) = value.get("result").and_then(Value::as_str) {
                    let trimmed = result.trim();
                    if !trimmed.is_empty() {
                        summary.errors.push(trimmed.to_string());
                    }
                }
            }
        }
        "stream_event" => {
            let Some(event) = value.get("event") else {
                return;
            };
            if event.is_object() {
                consume_stream_event(
                    event,
                    summary,
                    segment,
                    inner,
                    base_message_id,
                    current_message_id,
                );
                return;
            }
            if let Some(event_name) = event.as_str() {
                let data = value.get("data").unwrap_or(&Value::Null);
                consume_named_claude_event(
                    event_name,
                    data,
                    summary,
                    segment,
                    inner,
                    base_message_id,
                    current_message_id,
                );
            }
        }
        _ if is_stream_event_type(message_type) => {
            consume_stream_event(
                value,
                summary,
                segment,
                inner,
                base_message_id,
                current_message_id,
            );
        }
        _ => {
            if let Some(error) = extract_result_error(value) {
                summary.errors.push(error);
            }
        }
    }
}

fn consume_named_claude_event(
    event_name: &str,
    data: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
) {
    if event_name.trim().is_empty() || event_name.eq_ignore_ascii_case("event") {
        return;
    }

    let payload = merge_data_with_type(event_name, data);
    if is_stream_event_type(event_name) {
        consume_stream_event(
            &payload,
            summary,
            segment,
            inner,
            base_message_id,
            current_message_id,
        );
    } else {
        consume_claude_stream_value(
            &payload,
            summary,
            segment,
            inner,
            base_message_id,
            current_message_id,
        );
    }
}

fn merge_data_with_type(message_type: &str, data: &Value) -> Value {
    if let Some(obj) = data.as_object() {
        let mut merged = obj.clone();
        merged
            .entry("type".to_string())
            .or_insert_with(|| Value::String(message_type.to_string()));
        Value::Object(merged)
    } else {
        json!({
            "type": message_type,
            "data": data,
        })
    }
}

fn is_stream_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "message_start"
            | "message_delta"
            | "message_stop"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
    ) || is_reasoning_marker(event_type)
}

fn consume_assistant_message(
    value: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
) {
    if let Some(session_id) = value.get("session_id").and_then(Value::as_str) {
        summary.session_id = Some(session_id.to_string());
    }

    let Some(message) = value.get("message") else {
        return;
    };

    let next_model = message
        .get("model")
        .and_then(Value::as_str)
        .map(|model| model.to_string());
    let next_message_id = extract_claude_message_id(message);
    let next_text = extract_text_from_message(message);
    let next_reasoning = extract_reasoning_from_message(message, |index| {
        !claude_live_block_is_status_update(value, index)
    });
    let next_status = extract_reasoning_from_message(message, |index| {
        claude_live_block_is_status_update(value, index)
    });
    let next_usage = parse_token_usage(message.get("usage"));
    let next_tool_calls = extract_tool_calls_from_message(message);
    let has_payload = next_text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
        || next_reasoning
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || next_status.is_some()
        || !next_tool_calls.is_empty();

    let starts_new_phase = next_message_id
        .as_ref()
        .zip(segment.current_claude_message_id.as_ref())
        .is_some_and(|(next, current)| next != current);
    if has_payload && starts_new_phase && phase_has_pending_output(summary, segment) {
        close_current_phase(summary, segment, inner);
    }

    let is_duplicate = next_message_id
        .as_ref()
        .zip(segment.current_claude_message_id.as_ref())
        .is_some_and(|(next, current)| next == current);
    let has_new_tool_call = next_tool_calls
        .iter()
        .any(|tool_call| !summary.seen_tool_ids.contains(&tool_call.id));

    if has_payload && (!is_duplicate || (segment.awaiting_stream_start && has_new_tool_call)) {
        maybe_emit_next_stream_start(
            summary,
            segment,
            inner,
            base_message_id,
            current_message_id,
            next_model.clone().or_else(|| summary.model.clone()),
        );
    }

    if let Some(model) = next_model {
        clear_stale_claude_context_window(summary, &model);
        summary.model = Some(model);
    }
    let diagnostic_request = observe_claude_usage_diagnostic(
        summary,
        segment,
        inner,
        "native_assistant_usage",
        next_message_id.as_deref(),
        message.get("usage"),
    );
    summary.usage_diagnostic_current_request = diagnostic_request;
    if let Some(message_id) = next_message_id {
        segment.current_claude_message_id = Some(message_id);
    }

    if let Some(text) = next_text {
        if summary.text_break_due {
            // No delta carried this block, so the frame is its only delivery.
            stream_text(summary, inner, current_message_id, &text);
            summary.text_break_due = true;
        }
        summary.assistant_text = Some(text);
        segment.has_content = true;
    }

    if next_reasoning.is_some() || next_status.is_some() {
        summary.held_thinking.clear();
        segment.has_content = true;
        maybe_emit_next_stream_start(
            summary,
            segment,
            inner,
            base_message_id,
            current_message_id,
            summary.model.clone(),
        );
    }
    if let Some(reasoning) = next_reasoning {
        stream_reasoning_block(summary, inner, current_message_id, &reasoning);
    }
    if let Some(status) = next_status {
        stream_status_update(summary, inner, current_message_id, &status);
    }

    if let Some(usage) = next_usage {
        trace_claude_usage_observed("assistant_message", &usage, summary.result_context_window);
        emit_live_claude_context_usage(inner, summary, &usage);
        summary.last_request_usage = Some(usage.clone());
        apply_claude_request_usage(
            summary,
            segment.current_claude_message_id.as_deref(),
            inner,
            usage,
        );
    }

    for tool_call in next_tool_calls {
        segment
            .pending_tool_uses
            .retain(|_, pending| pending.id != tool_call.id);
        if summary.register_tool_call(tool_call) {
            segment.has_content = true;
        }
    }
}

fn consume_user_tool_result(
    value: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    current_message_id: &str,
    interrupt_requested: bool,
) {
    let Some(message) = value.get("message") else {
        return;
    };
    if message.get("content").and_then(Value::as_array).is_none() {
        return;
    }

    declare_open_response_tool_calls(summary, segment, inner, current_message_id);

    let completions = extract_tool_result_events_from_message(
        message,
        &summary.tool_name_by_id,
        &summary.tool_call_by_id,
        Some(&summary.tool_modify_preview_by_id),
    );
    for completion in completions {
        if summary
            .auto_closed_tool_requests
            .contains(&completion.tool_call_id)
        {
            tracing::debug!(
                tool_call_id = completion.tool_call_id,
                "skipping Claude tool completion after synthetic auto-close"
            );
            continue;
        }
        if claude_is_ask_user_question_tool_name(&completion.tool_name)
            && !inner
                .emitter
                .has_known_tool_request(&completion.tool_call_id)
            && !summary
                .unresolved_tool_requests
                .contains_key(&completion.tool_call_id)
            && let Some(tool_call) = summary.tool_call_by_id.get(&completion.tool_call_id)
            && inner.emitter.tool_request(
                &tool_call.id,
                ToolRequestType::Other {
                    args: tool_call.arguments.clone(),
                },
            )
        {
            tracing::info!("Claude question attempt completed without requesting user input");
            summary
                .unresolved_tool_requests
                .insert(tool_call.id.clone(), tool_call.name.clone());
        }
        if !summary
            .unresolved_tool_requests
            .contains_key(&completion.tool_call_id)
        {
            tracing::debug!(
                tool_call_id = completion.tool_call_id,
                "skipping Claude tool completion without emitted ToolRequest"
            );
            continue;
        }
        // The child outlives this call and its completion notice closes the card.
        if inner.native_subagent_runs_in_background(&completion.tool_call_id) {
            summary
                .unresolved_tool_requests
                .remove(&completion.tool_call_id);
            continue;
        }
        // Claude answers an interrupt with a synthetic errored tool_result
        // containing provider control instructions. The turn's authoritative
        // cancellation tail owns this completion; treating the text as Bash
        // stderr fabricates an exit code and leaks internal prose.
        if interrupt_requested && !completion.success {
            continue;
        }
        summary
            .unresolved_tool_requests
            .remove(&completion.tool_call_id);

        // A background Bash tool_result only acknowledges launch. Its process
        // remains live and is completed from task_notification below, where
        // the CLI reports the authoritative terminal state. That includes a
        // foreground command the CLI moved to the background, which its task
        // frames report before this result.
        let moved_to_background = inner
            .background_tasks
            .lock()
            .expect("Claude background task mutex poisoned")
            .command_modes
            .get(&completion.tool_call_id)
            == Some(&ToolExecutionMode::Background);
        let background_launch = moved_to_background
            || summary
                .tool_call_by_id
                .get(&completion.tool_call_id)
                .is_some_and(|tool| {
                    if is_subagent_tool_name(&tool.name) {
                        claude_subagent_execution(claude_argument_bool(
                            &tool.arguments,
                            &["run_in_background"],
                        )) == SubAgentExecution::Background
                    } else {
                        claude_is_run_command_tool_name(&tool.name)
                            && claude_argument_bool(&tool.arguments, &["run_in_background"])
                                .unwrap_or(false)
                    }
                });
        if background_launch && completion.success {
            continue;
        }
        inner.emit_tool_execution_completed(
            &completion.tool_call_id,
            &completion.tool_name,
            completion.success,
            completion.tool_result,
            completion.error,
        );
    }
}

/// Declare and request the tool calls this response has issued so far, leaving
/// the response open.
///
/// The CLI runs a tool as soon as its content block completes, so a
/// `tool_result` arrives while the same response is still streaming later
/// blocks — a response that issues three parallel calls interleaves each result
/// between them. A tool request must be declared by a response before the
/// emitter will accept it, and ending the response to declare it would make
/// every remaining call in that response arrive as its own chat message.
fn declare_open_response_tool_calls(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    current_message_id: &str,
) {
    flush_pending_tool_uses(summary, segment);

    let undeclared = summary
        .tool_calls
        .iter()
        .filter(|tool_call| {
            !summary
                .streaming_tool_content_offsets
                .contains_key(&tool_call.id)
        })
        .cloned()
        .collect::<Vec<_>>();
    if undeclared.is_empty() {
        return;
    }

    // What the emitter has accumulated for this response: every delta reaches
    // both, so this is the offset it will validate the declaration against.
    let content_offset = u32::try_from(summary.streamed_text.chars().count()).unwrap_or(u32::MAX);
    let declarations = undeclared
        .iter()
        .map(|tool_call| ToolUseData {
            tool_call_id: tool_call.id.clone(),
            name: claude_declared_tool_name(&tool_call.name).to_owned(),
            arguments: tool_call.arguments.clone(),
            content_offset: Some(content_offset),
        })
        .collect();
    if !inner.declare_streaming_tools(current_message_id, declarations) {
        return;
    }

    for tool_call in undeclared {
        summary
            .streaming_tool_content_offsets
            .insert(tool_call.id.clone(), content_offset);
        emit_tool_request_with_tracking(summary, inner, &tool_call);
    }
}

fn has_meaningful_tool_arguments(arguments: &Value) -> bool {
    match arguments {
        Value::Null => false,
        Value::Object(map) => !map.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    }
}

fn extract_claude_message_id(message: &Value) -> Option<String> {
    message
        .get("id")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
}

fn phase_has_pending_output(summary: &ClaudeStdoutSummary, segment: &SegmentState) -> bool {
    segment.has_content
        || !segment.pending_tool_uses.is_empty()
        || !summary.tool_calls.is_empty()
        || !summary.streamed_text.trim().is_empty()
        || !summary.held_thinking.trim().is_empty()
        || !summary.streamed_reasoning.trim().is_empty()
        || summary
            .assistant_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || summary
            .result_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || summary
            .result_reasoning
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
}

fn maybe_emit_next_stream_start(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
    model: Option<String>,
) {
    if !segment.awaiting_stream_start && inner.emitter.is_stream_open() {
        return;
    }

    auto_close_unresolved_tool_requests(
        summary,
        inner,
        "Claude started a new assistant response before returning a result for this streamed tool request.",
    );
    segment.segment_index += 1;
    *current_message_id = format!("{base_message_id}-seg-{}", segment.segment_index);
    inner.emit_stream_start(current_message_id, model);
    segment.awaiting_stream_start = false;
}

fn phase_usage_for_emission(summary: &mut ClaudeStdoutSummary) -> Option<Value> {
    summary.usage.take()
}

fn take_phase_emission(summary: &mut ClaudeStdoutSummary) -> Option<ClaudePhaseEmission> {
    let text = {
        let streamed = summary.streamed_text.trim();
        if !streamed.is_empty() {
            streamed.to_string()
        } else {
            summary.best_text()
        }
    };
    let reasoning = summary.best_reasoning();
    let tool_calls = summary.tool_calls.clone();
    let has_payload = !text.is_empty()
        || reasoning
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || !tool_calls.is_empty();
    if !has_payload {
        return None;
    }

    let emission = ClaudePhaseEmission {
        text,
        reasoning,
        model: summary.model.clone(),
        usage: phase_usage_for_emission(summary),
        tool_calls,
    };
    summary.emitted_phase_count += 1;
    Some(emission)
}

fn reset_phase_state(summary: &mut ClaudeStdoutSummary, segment: &mut SegmentState) {
    summary.streamed_text.clear();
    summary.text_break_due = false;
    summary.held_thinking.clear();
    summary.streamed_reasoning.clear();
    summary.assistant_text = None;
    summary.result_text = None;
    summary.result_reasoning = None;
    summary.usage = None;
    summary.tool_calls.clear();
    summary.streaming_tool_content_offsets.clear();
    segment.has_content = false;
}

fn close_current_phase(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
) {
    close_current_phase_with_turn_usage(summary, segment, inner, None);
}

fn close_current_phase_with_turn_usage(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    turn_usage: Option<ClaudeTurnUsage>,
) {
    inner.trace_usage_diagnostic("phase_before_close", || {
        claude_usage_diagnostic_state(summary)
    });
    align_claude_message_usage_generation(summary, inner);
    flush_pending_tool_uses(summary, segment);
    enrich_exit_plan_mode_tool_calls(summary);

    if let Some(phase) = take_phase_emission(summary) {
        if let Some(request_usage) = phase.usage.as_ref() {
            summary.accumulated_request_usage = Some(add_token_usage(
                summary.accumulated_request_usage.as_ref(),
                request_usage,
            ));
        } else {
            summary.unmeasured_request_count += 1;
        }
        if let Some(ordinal) = summary.usage_diagnostic_current_request {
            summary.usage_diagnostic_closed_requests.insert(ordinal);
        }
        inner.trace_usage_diagnostic("phase_after_accumulation", || {
            json!({
                "state": claude_usage_diagnostic_state(summary),
                "closed_request": claude_usage_diagnostic_fields(phase.usage.as_ref()),
                "supplied_native_total": turn_usage.as_ref().map(|usage| {
                    claude_usage_diagnostic_fields(Some(&usage.turn))
                }),
            })
        });
        let measured_turn = match turn_usage.as_ref() {
            Some(usage) => Some(usage.turn.clone()),
            None if summary.unmeasured_request_count == 0 => {
                summary.accumulated_request_usage.clone()
            }
            None => None,
        };
        let turn = scope_claude_message_turn_usage(summary, measured_turn, inner);
        let turn_is_native_aggregate = turn_usage.is_some() && summary.result_turn_usage.is_some();
        let cumulative = turn_usage.and_then(|usage| usage.cumulative);
        let tool_calls = phase
            .tool_calls
            .iter()
            .map(|tool| {
                json!({
                    "id": tool.id,
                    "name": tool.name,
                    "arguments": tool.arguments,
                    "content_offset": summary.streaming_tool_content_offsets.get(&tool.id),
                })
            })
            .collect::<Vec<_>>();
        let usage = ClaudeMessageUsage {
            request: phase.usage,
            turn,
            cumulative,
        };
        let message_id = inner.emit_stream_end(
            phase.text,
            phase.model,
            usage.clone(),
            phase.reasoning,
            tool_calls,
            None,
        );
        if let (Some(native_message_id), Some(message_id), Some(generation)) = (
            segment.current_claude_message_id.as_ref(),
            message_id,
            summary.message_usage_generation,
        ) {
            summary.closed_request_usage.push(ClaudeClosedRequestUsage {
                native_message_id: native_message_id.clone(),
                message_id,
                generation,
                usage,
                turn_is_native_aggregate,
            });
        }
        for tool_call in &phase.tool_calls {
            // Requested already, while the response was still open. A second
            // request would be rebuilt from state the tool has since changed —
            // a modify preview reads the file at emission time, so re-reading
            // it after the write reports different executable data and the
            // emitter rejects the repeat.
            if summary
                .streaming_tool_content_offsets
                .contains_key(&tool_call.id)
            {
                continue;
            }
            emit_tool_request_with_tracking(summary, inner, tool_call);
        }
        reset_phase_state(summary, segment);
        segment.awaiting_stream_start = true;
    } else {
        tracing::warn!(
            stream_open = inner.emitter.is_stream_open(),
            awaiting_stream_start = segment.awaiting_stream_start,
            has_content = segment.has_content,
            pending_tool_uses = segment.pending_tool_uses.len(),
            has_streamed_text = !summary.streamed_text.is_empty(),
            has_held_thinking = !summary.held_thinking.is_empty(),
            has_streamed_reasoning = !summary.streamed_reasoning.is_empty(),
            has_assistant_text = summary.assistant_text.is_some(),
            has_result_text = summary.result_text.is_some(),
            has_result_reasoning = summary.result_reasoning.is_some(),
            "Claude phase close found pending state without an emittable payload; retaining the current stream"
        );
    }
}

fn emit_tool_request_with_tracking(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    tool_call: &ClaudeToolCall,
) {
    // A model can repeat a disabled tool from history. Only the native
    // can_use_tool request proves there is an answerable question.
    if claude_is_ask_user_question_tool_name(&tool_call.name) {
        return;
    }
    let preview = summary
        .tool_modify_preview_by_id
        .get(&tool_call.id)
        .cloned();
    if inner.emit_tool_request(tool_call, preview.as_ref()) {
        summary
            .unresolved_tool_requests
            .insert(tool_call.id.clone(), tool_call.name.clone());
    }
}

fn auto_close_unresolved_tool_requests(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    message: &str,
) {
    let unresolved = std::mem::take(&mut summary.unresolved_tool_requests);
    for (tool_call_id, tool_name) in unresolved {
        eprintln!("TYDE CLAUDE AUTO CLOSE id={tool_call_id} name={tool_name} reason={message:?}");
        summary
            .auto_closed_tool_requests
            .insert(tool_call_id.clone());
        inner.emit_tool_execution_completed(
            &tool_call_id,
            &tool_name,
            false,
            json!({
                "kind": "Error",
                "short_message": "Tool result missing",
                "detailed_message": message,
            }),
            Some(message.to_string()),
        );
    }
}

fn close_terminal_tool_requests(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    cancelled: bool,
) {
    if !cancelled {
        auto_close_unresolved_tool_requests(
            summary,
            inner,
            "Claude ended the turn before returning a result for this streamed tool request.",
        );
        return;
    }

    let unresolved = std::mem::take(&mut summary.unresolved_tool_requests);
    for (tool_call_id, tool_name) in unresolved {
        if inner.native_subagent_runs_in_background(&tool_call_id) {
            continue;
        }
        summary
            .auto_closed_tool_requests
            .insert(tool_call_id.clone());
        inner.emit_tool_execution_completed(
            &tool_call_id,
            &tool_name,
            false,
            json!({
                "kind": "Cancelled",
                "message": "Cancelled by user",
            }),
            None,
        );
    }
}

fn content_block_index(event: &Value) -> Option<u64> {
    event.get("index").and_then(Value::as_u64)
}

fn extract_tool_json_delta(delta: &Value) -> Option<&str> {
    delta
        .get("partial_json")
        .or_else(|| delta.get("partialJson"))
        .or_else(|| delta.get("json"))
        .or_else(|| delta.get("text"))
        .and_then(Value::as_str)
}

fn register_tool_call_for_phase(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    tool_call: ClaudeToolCall,
) {
    if summary.register_tool_call(tool_call.clone()) {
        segment.has_content = true;
    }
}

fn maybe_emit_pending_tool_use(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    index: u64,
) {
    let Some(pending) = segment.pending_tool_uses.get_mut(&index) else {
        return;
    };

    if !pending.partial_json.trim().is_empty()
        && let Ok(parsed) = serde_json::from_str::<Value>(&pending.partial_json)
    {
        pending.arguments = parsed;
    }

    if pending.request_emitted {
        return;
    }

    let tool_call = ClaudeToolCall {
        id: pending.id.clone(),
        name: pending.name.clone(),
        arguments: pending.arguments.clone(),
    };
    if !has_meaningful_tool_arguments(&tool_call.arguments) {
        return;
    }

    pending.request_emitted = true;
    register_tool_call_for_phase(summary, segment, tool_call);
}

fn flush_pending_tool_uses(summary: &mut ClaudeStdoutSummary, segment: &mut SegmentState) {
    let indexes = segment
        .pending_tool_uses
        .keys()
        .copied()
        .collect::<Vec<_>>();
    for index in indexes {
        finish_pending_tool_use(summary, segment, index);
    }
}

fn flush_pending_tool_uses_with_fallback(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
) {
    flush_pending_tool_uses(summary, segment);
    let pending = std::mem::take(&mut segment.pending_tool_uses);
    for (_, pending) in pending {
        register_tool_call_for_phase(
            summary,
            segment,
            ClaudeToolCall {
                id: pending.id,
                name: pending.name,
                arguments: pending.arguments,
            },
        );
    }
}

fn finish_pending_tool_use(
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    index: u64,
) {
    maybe_emit_pending_tool_use(summary, segment, index);
    if segment
        .pending_tool_uses
        .get(&index)
        .is_some_and(|pending| pending.request_emitted)
    {
        segment.pending_tool_uses.remove(&index);
    }
}

fn consume_stream_event(
    event: &Value,
    summary: &mut ClaudeStdoutSummary,
    segment: &mut SegmentState,
    inner: &ClaudeInner,
    base_message_id: &str,
    current_message_id: &mut String,
) {
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match event_type {
        "message_start" => {
            flush_pending_tool_uses(summary, segment);
            if phase_has_pending_output(summary, segment) {
                close_current_phase(summary, segment, inner);
            }

            let next_model = event
                .get("message")
                .and_then(|message| message.get("model"))
                .and_then(Value::as_str)
                .map(|model| model.to_string());
            let next_message_id = event.get("message").and_then(extract_claude_message_id);

            if let Some(model) = next_model.clone() {
                clear_stale_claude_context_window(summary, &model);
                summary.model = Some(model);
            }
            if let Some(usage) = parse_token_usage(
                event
                    .get("message")
                    .and_then(|message| message.get("usage")),
            ) {
                trace_claude_usage_observed(
                    "stream_message_start",
                    &usage,
                    summary.result_context_window,
                );
                emit_live_claude_context_usage(inner, summary, &usage);
                summary.last_request_usage = Some(usage.clone());
                apply_claude_request_usage(summary, next_message_id.as_deref(), inner, usage);
            }
            summary.usage_diagnostic_current_request = observe_claude_usage_diagnostic(
                summary,
                segment,
                inner,
                "native_message_start_usage",
                next_message_id.as_deref(),
                event.pointer("/message/usage"),
            );
            if let Some(message_id) = next_message_id {
                segment.current_claude_message_id = Some(message_id);
            }
        }
        "message_delta" => {
            let _ = observe_claude_usage_diagnostic(
                summary,
                segment,
                inner,
                "native_message_delta_usage",
                segment.current_claude_message_id.as_deref(),
                event.get("usage"),
            );
            if let Some(usage) = parse_token_usage(event.get("usage")) {
                trace_claude_usage_observed(
                    "stream_message_delta",
                    &usage,
                    summary.result_context_window,
                );
                emit_live_claude_context_usage(inner, summary, &usage);
                summary.last_request_usage = Some(usage.clone());
                apply_claude_request_usage(
                    summary,
                    segment.current_claude_message_id.as_deref(),
                    inner,
                    usage,
                );
            }
        }
        "content_block_start" => {
            let Some(block) = event.get("content_block") else {
                return;
            };
            let block_type = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if block_type == "text" {
                if let Some(text) = block
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    maybe_emit_next_stream_start(
                        summary,
                        segment,
                        inner,
                        base_message_id,
                        current_message_id,
                        summary.model.clone(),
                    );
                    stream_text(summary, inner, current_message_id, text);
                    segment.has_content = true;
                }
            } else if is_reasoning_marker(block_type) {
                if let Some(text) = extract_reasoning_text(block) {
                    maybe_emit_next_stream_start(
                        summary,
                        segment,
                        inner,
                        base_message_id,
                        current_message_id,
                        summary.model.clone(),
                    );
                    summary.held_thinking.push_str(&text);
                    segment.has_content = true;
                }
            } else if block_type == "tool_use"
                && let Some(tool_call) = extract_tool_call_from_block(block)
            {
                maybe_emit_next_stream_start(
                    summary,
                    segment,
                    inner,
                    base_message_id,
                    current_message_id,
                    summary.model.clone(),
                );
                let block_index = content_block_index(event);
                if !has_meaningful_tool_arguments(&tool_call.arguments) {
                    if let Some(index) = block_index {
                        summary
                            .tool_name_by_id
                            .insert(tool_call.id.clone(), tool_call.name.clone());
                        segment.pending_tool_uses.insert(
                            index,
                            PendingClaudeToolUse {
                                id: tool_call.id,
                                name: tool_call.name,
                                arguments: tool_call.arguments,
                                partial_json: String::new(),
                                request_emitted: false,
                            },
                        );
                        segment.has_content = true;
                    } else {
                        register_tool_call_for_phase(summary, segment, tool_call);
                    }
                } else {
                    register_tool_call_for_phase(summary, segment, tool_call);
                }
            }
        }
        "content_block_delta" => {
            let Some(delta) = event.get("delta") else {
                return;
            };
            let delta_type = delta
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match delta_type {
                "text_delta" => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        maybe_emit_next_stream_start(
                            summary,
                            segment,
                            inner,
                            base_message_id,
                            current_message_id,
                            summary.model.clone(),
                        );
                        stream_text(summary, inner, current_message_id, text);
                        segment.has_content = true;
                    }
                }
                _ if is_reasoning_marker(delta_type) => {
                    if let Some(text) = extract_reasoning_text(delta) {
                        maybe_emit_next_stream_start(
                            summary,
                            segment,
                            inner,
                            base_message_id,
                            current_message_id,
                            summary.model.clone(),
                        );
                        summary.held_thinking.push_str(&text);
                        segment.has_content = true;
                    }
                }
                "input_json_delta" => {
                    let Some(index) = content_block_index(event) else {
                        return;
                    };
                    let Some(partial) = extract_tool_json_delta(delta) else {
                        return;
                    };
                    if let Some(pending) = segment.pending_tool_uses.get_mut(&index) {
                        pending.partial_json.push_str(partial);
                    }
                    maybe_emit_pending_tool_use(summary, segment, index);
                }
                _ => {}
            }
        }
        "content_block_stop" => {
            let Some(index) = content_block_index(event) else {
                return;
            };
            finish_pending_tool_use(summary, segment, index);
        }
        "message_stop" => {
            flush_pending_tool_uses(summary, segment);
            if !summary.tool_calls.is_empty() {
                close_current_phase(summary, segment, inner);
            }
        }
        _ if is_reasoning_marker(event_type) => {
            if let Some(text) = extract_reasoning_text(event) {
                maybe_emit_next_stream_start(
                    summary,
                    segment,
                    inner,
                    base_message_id,
                    current_message_id,
                    summary.model.clone(),
                );
                summary.held_thinking.push_str(&text);
                segment.has_content = true;
            }
        }
        _ => {}
    }
}

fn stream_text(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    current_message_id: &str,
    text: &str,
) {
    if std::mem::take(&mut summary.text_break_due) {
        summary.streamed_text.push_str("\n\n");
        inner.emit_stream_delta(current_message_id, "\n\n");
    }
    summary.streamed_text.push_str(text);
    inner.emit_stream_delta(current_message_id, text);
}

fn stream_status_update(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    current_message_id: &str,
    status: &str,
) {
    // Sub-agent text arrives only as whole frames, never as deltas, so text
    // written before this update has not been streamed yet.
    if summary.streamed_text.is_empty()
        && let Some(text) = summary.assistant_text.clone()
    {
        stream_text(summary, inner, current_message_id, &text);
    }
    summary.text_break_due = !summary.streamed_text.is_empty();
    stream_text(summary, inner, current_message_id, status.trim());
    summary.text_break_due = true;
}

fn stream_reasoning_block(
    summary: &mut ClaudeStdoutSummary,
    inner: &ClaudeInner,
    current_message_id: &str,
    reasoning: &str,
) {
    let separator = if summary.streamed_reasoning.is_empty() {
        ""
    } else {
        "\n\n"
    };
    let block = format!("{separator}{}", reasoning.trim());
    summary.streamed_reasoning.push_str(&block);
    inner.emit_stream_reasoning_delta(current_message_id, &block);
}

/// Claude returns text written between tool calls as a thinking block. Live
/// assistant frames list those blocks in `narration_block_indexes`.
fn claude_live_block_is_status_update(frame: &Value, index: usize) -> bool {
    frame
        .get("narration_block_indexes")
        .and_then(Value::as_array)
        .is_some_and(|indexes| {
            indexes
                .iter()
                .any(|listed| listed.as_u64() == Some(index as u64))
        })
}

/// Saved transcripts hold one block per row and mark a status update's row
/// with `staysIfReplyIsCut` instead of listing indexes.
fn claude_saved_row_is_status_update(row: &Value) -> bool {
    row.get("staysIfReplyIsCut").and_then(Value::as_bool) == Some(true)
}

fn extract_text_from_message(message: &Value) -> Option<String> {
    let content = message.get("content")?;

    if let Some(text) = content.as_str() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        return None;
    }

    let blocks = content.as_array()?;
    let mut out = String::new();
    for block in blocks {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let maybe_text = if block_type == "text" || block_type.is_empty() {
            block.get("text").and_then(Value::as_str)
        } else {
            None
        };
        if let Some(text) = maybe_text {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }

    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn extract_reasoning_from_message(
    message: &Value,
    include: impl Fn(usize) -> bool,
) -> Option<String> {
    let blocks = message.get("content")?.as_array()?;
    let mut out = String::new();
    for (index, block) in blocks.iter().enumerate() {
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_reasoning_marker(block_type) || !include(index) {
            continue;
        }
        if let Some(text) = extract_reasoning_text(block) {
            if !contains_non_whitespace(&text) {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&text);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn extract_reasoning_from_result(value: &Value) -> Option<String> {
    for key in [
        "thinking",
        "reasoning",
        "summary",
        "summaryText",
        "summary_text",
        "reasoningSummary",
        "reasoning_summary",
        "reasoningSummaryText",
        "reasoning_summary_text",
        "thinkingSummary",
        "thinking_summary",
        "thinkingSummaryText",
        "thinking_summary_text",
        "thinkingText",
        "thinking_text",
        "reasoningText",
        "reasoning_text",
    ] {
        if let Some(text) = value.get(key).and_then(extract_reasoning_text)
            && contains_non_whitespace(&text)
        {
            return Some(text);
        }
    }

    if let Some(message) = value.get("message")
        && let Some(reasoning) = extract_reasoning_from_message(message, |_| true)
        && contains_non_whitespace(&reasoning)
    {
        return Some(reasoning);
    }

    None
}

fn is_reasoning_marker(marker: &str) -> bool {
    matches!(
        marker.trim(),
        "thinking" | "thinking_delta" | "reasoning" | "reasoning_delta" | "reasoning_summary"
    )
}

fn extract_reasoning_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            if !contains_non_whitespace(text) {
                None
            } else {
                Some(text.to_string())
            }
        }
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = extract_reasoning_text(part) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&text);
                }
            }
            if contains_non_whitespace(&out) {
                Some(out)
            } else {
                None
            }
        }
        Value::Object(map) => {
            for key in [
                "thinking",
                "reasoning",
                "text",
                "text_delta",
                "textDelta",
                "summary",
                "summaryText",
                "summary_text",
                "thinkingSummary",
                "thinking_summary",
                "thinkingSummaryText",
                "thinking_summary_text",
                "reasoningSummary",
                "reasoning_summary",
                "reasoningSummaryText",
                "reasoning_summary_text",
                "thinkingText",
                "thinking_text",
                "reasoningText",
                "reasoning_text",
                "thinking_delta",
                "thinkingDelta",
                "reasoning_delta",
                "reasoningDelta",
                "output_text",
                "outputText",
                "value",
                "delta",
                "content",
                "parts",
            ] {
                if let Some(text) = map.get(key).and_then(extract_reasoning_text) {
                    return Some(text);
                }
            }
            None
        }
        _ => None,
    }
}

fn contains_non_whitespace(text: &str) -> bool {
    text.chars().any(|ch| !ch.is_whitespace())
}

fn extract_tool_calls_from_message(message: &Value) -> Vec<ClaudeToolCall> {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut calls = Vec::new();
    for block in blocks {
        if let Some(tool_call) = extract_tool_call_from_block(block) {
            calls.push(tool_call);
        }
    }
    calls
}

fn extract_tool_call_from_block(block: &Value) -> Option<ClaudeToolCall> {
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return None;
    }
    let id = block
        .get("id")
        .and_then(Value::as_str)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())?;
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "tool".to_string());
    let arguments = block.get("input").cloned().unwrap_or(Value::Null);

    Some(ClaudeToolCall {
        id,
        name,
        arguments,
    })
}

fn extract_tool_result_content(block: &Value) -> String {
    let Some(content) = block.get("content") else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(parts) = content.as_array() {
        let mut out = String::new();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
                continue;
            }
            if let Some(text) = part.as_str() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    serde_json::to_string(content).unwrap_or_default()
}

fn first_line_trimmed(text: &str, max_chars: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let line_chars = line.chars().count();
    if line_chars <= max_chars {
        line.to_string()
    } else {
        let keep = max_chars.saturating_sub(3);
        let mut out = String::new();
        for ch in line.chars().take(keep) {
            out.push(ch);
        }
        out.push_str("...");
        out
    }
}

fn parse_token_usage(raw: Option<&Value>) -> Option<Value> {
    let usage = raw?.as_object()?;

    let input_tokens = usage
        .get("input_tokens")
        .or_else(|| usage.get("inputTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .or_else(|| usage.get("outputTokens"))
        .or_else(|| usage.get("completionTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .or_else(|| usage.get("totalTokens"))
        .and_then(Value::as_u64)
        .unwrap_or(input_tokens.saturating_add(output_tokens));
    let context_window = usage
        .get("context_window")
        .or_else(|| usage.get("contextWindow"))
        .or_else(|| usage.get("max_input_tokens"))
        .or_else(|| usage.get("maxInputTokens"))
        .and_then(Value::as_u64);

    if input_tokens == 0 && output_tokens == 0 && total_tokens == 0 {
        return None;
    }

    Some(json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens,
        "cached_prompt_tokens": usage
            .get("cache_read_input_tokens")
            .or_else(|| usage.get("cached_prompt_tokens"))
            .or_else(|| usage.get("cacheReadInputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        "cache_creation_input_tokens": usage
            .get("cache_creation_input_tokens")
            .or_else(|| usage.get("cacheCreationInputTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        "reasoning_tokens": usage
            .get("reasoning_tokens")
            .or_else(|| usage.get("reasoningTokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        "context_window": context_window,
    }))
}

fn trace_claude_usage_observed(source: &str, usage: &Value, context_window: Option<u64>) {
    tracing::info!(
        source,
        input_tokens = usage_value_u64(usage, "input_tokens"),
        cached_prompt_tokens = usage_value_u64(usage, "cached_prompt_tokens"),
        cache_creation_input_tokens = usage_value_u64(usage, "cache_creation_input_tokens"),
        output_tokens = usage_value_u64(usage, "output_tokens"),
        context_window,
        "Claude usage observation"
    );
}

fn clear_stale_claude_context_window(summary: &mut ClaudeStdoutSummary, model: &str) {
    if summary
        .context_window_model
        .as_deref()
        .is_some_and(|known| !known.trim().eq_ignore_ascii_case(model.trim()))
    {
        summary.result_context_window = None;
        summary.context_window_model = None;
        summary.emitted_context_usage = None;
    }
}

fn emit_live_claude_context_usage(
    inner: &ClaudeInner,
    summary: &mut ClaudeStdoutSummary,
    raw_usage: &Value,
) {
    let Some(current) =
        claude_current_context_usage(Some(raw_usage), summary.result_context_window)
    else {
        return;
    };
    if summary.emitted_context_usage.as_ref() == Some(&current) {
        return;
    }
    let Some(request) = claude_token_usage(raw_usage.clone()) else {
        return;
    };
    trace_claude_usage_observed(
        "live_context_emission",
        raw_usage,
        summary.result_context_window,
    );
    inner
        .emitter
        .model_request_token_usage(&protocol::ModelRequestTokenUsage {
            request_id: protocol::ModelRequestId {
                turn_id: protocol::ModelTurnId(
                    summary
                        .turn_id
                        .map(|turn_id| turn_id.to_string())
                        .unwrap_or_else(|| "claude-live".to_owned()),
                ),
                sequence: summary.context_usage_sequence,
            },
            request: request.clone(),
            turn: request.clone(),
            cumulative: request,
            model_context_window: summary.result_context_window,
            current_context_usage: Some(current.clone()),
            estimated_context_breakdown: None,
        });
    summary.context_usage_sequence = summary.context_usage_sequence.saturating_add(1);
    summary.emitted_context_usage = Some(current);
}

fn normalize_model_key_for_context_lookup(model: &str) -> String {
    strip_context_window_suffix(model.trim()).to_ascii_lowercase()
}

fn strip_context_window_suffix(model: &str) -> &str {
    model.strip_suffix("[1m]").unwrap_or(model)
}

fn claude_model_family_hint(model: &str) -> Option<&'static str> {
    let normalized = normalize_model_key_for_context_lookup(model);
    if normalized.contains("opus") {
        return Some("opus");
    }
    if normalized.contains("sonnet") {
        return Some("sonnet");
    }
    if normalized.contains("haiku") {
        return Some("haiku");
    }
    None
}

fn extract_context_window_from_model_usage_entry(entry: &Value) -> Option<u64> {
    entry
        .get("contextWindow")
        .or_else(|| entry.get("context_window"))
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
}

fn extract_context_window_from_model_usage(
    model_usage: &serde_json::Map<String, Value>,
    preferred_model: Option<&str>,
) -> Option<u64> {
    let with_window = model_usage
        .iter()
        .filter_map(|(model, entry)| {
            extract_context_window_from_model_usage_entry(entry).map(|window| (model, window))
        })
        .collect::<Vec<_>>();

    if with_window.is_empty() {
        return None;
    }

    if let Some(model) = preferred_model {
        let preferred = normalize_model_key_for_context_lookup(model);
        if let Some((_, window)) = with_window
            .iter()
            .copied()
            .find(|(model_key, _)| normalize_model_key_for_context_lookup(model_key) == preferred)
        {
            return Some(window);
        }

        if let Some(family) = claude_model_family_hint(model)
            && let Some((_, window)) = with_window.iter().copied().find(|(model_key, _)| {
                normalize_model_key_for_context_lookup(model_key).contains(family)
            })
        {
            return Some(window);
        }
    }

    if with_window.len() == 1 {
        return Some(with_window[0].1);
    }

    with_window.first().map(|(_, window)| *window)
}

/// How full the context window is, measured -- and nothing about what fills it.
///
/// Claude reports the occupancy and never the attribution, so it declares
/// `ContextUsageReported` and not `ContextBreakdownReported`. Inventing
/// categories to fill a breakdown is what this replaces; publishing nothing at
/// all is what removed the context panel entirely.
///
/// The occupied figure is the whole prompt, cached prefix included -- the same
/// sum Codex publishes. Claude bills `input_tokens` as only the uncached
/// remainder, so a 160k-token prompt reports `input_tokens: 2` and would read
/// as an empty window if taken alone.
fn claude_current_context_usage(
    usage: Option<&Value>,
    context_window: Option<u64>,
) -> Option<CurrentContextUsage> {
    let usage = usage?;
    let context_window = context_window.filter(|window| *window > 0)?;
    let field = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let input_tokens = field("input_tokens")
        .saturating_add(field("cached_prompt_tokens"))
        .saturating_add(field("cache_creation_input_tokens"));
    if input_tokens == 0 {
        return None;
    }
    Some(CurrentContextUsage::Known {
        input_tokens,
        context_window,
    })
}

fn usage_value_u64(usage: &Value, key: &str) -> u64 {
    usage.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn replace_claude_request_usage(
    total: Option<&Value>,
    previous: Option<&Value>,
    updated: &Value,
) -> Option<Value> {
    let Some(previous) = previous else {
        return Some(add_token_usage(total, updated));
    };
    let mut remaining = total?.clone();
    for key in [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "cached_prompt_tokens",
        "cache_creation_input_tokens",
        "reasoning_tokens",
    ] {
        let value = remaining
            .get(key)
            .and_then(Value::as_u64)?
            .checked_sub(previous.get(key).and_then(Value::as_u64)?)?;
        remaining[key] = json!(value);
    }
    Some(add_token_usage(Some(&remaining), updated))
}

fn apply_claude_request_usage(
    summary: &mut ClaudeStdoutSummary,
    native_message_id: Option<&str>,
    inner: &ClaudeInner,
    updated: Value,
) {
    let closed = native_message_id.and_then(|id| {
        summary
            .closed_request_usage
            .iter()
            .position(|closed| closed.native_message_id == id)
    });
    let Some(index) = closed else {
        summary.usage = Some(updated);
        return;
    };
    let previous = summary.closed_request_usage[index].usage.request.clone();
    if previous.as_ref() == Some(&updated) {
        return;
    }
    let generation = summary.closed_request_usage[index].generation;
    let reconcile = || -> Option<_> {
        let recovered_request = usize::from(previous.is_none());
        let unmeasured_request_count = summary
            .unmeasured_request_count
            .checked_sub(recovered_request)?;
        let accumulated = replace_claude_request_usage(
            summary.accumulated_request_usage.as_ref(),
            previous.as_ref(),
            &updated,
        )?;
        let before_generation = summary
            .message_usage_generation
            .is_some_and(|current| generation < current);
        let (prefix, prefix_unmeasured_request_count) = if before_generation {
            (
                Some(replace_claude_request_usage(
                    summary.message_usage_prefix.as_ref(),
                    previous.as_ref(),
                    &updated,
                )?),
                summary
                    .message_usage_prefix_unmeasured_request_count
                    .checked_sub(recovered_request)?,
            )
        } else {
            (
                summary.message_usage_prefix.clone(),
                summary.message_usage_prefix_unmeasured_request_count,
            )
        };
        let mut revisions = Vec::new();
        for (position, closed) in summary.closed_request_usage.iter().enumerate().skip(index) {
            if closed.generation != generation {
                continue;
            }
            let mut usage = closed.usage.clone();
            if position == index {
                usage.request = Some(updated.clone());
            }
            // A native aggregate already includes late request measurements.
            if usage.turn.is_some() && !closed.turn_is_native_aggregate {
                usage.turn = Some(replace_claude_request_usage(
                    usage.turn.as_ref(),
                    previous.as_ref(),
                    &updated,
                )?);
            }
            revisions.push((position, usage));
        }
        Some((
            accumulated,
            unmeasured_request_count,
            prefix,
            prefix_unmeasured_request_count,
            revisions,
        ))
    };
    let Some((
        accumulated,
        unmeasured_request_count,
        prefix,
        prefix_unmeasured_request_count,
        revisions,
    )) = reconcile()
    else {
        tracing::error!("Claude late request usage cannot replace its closed measurement");
        inner.emit_error("Claude reported inconsistent usage for a closed provider request.");
        return;
    };
    summary.accumulated_request_usage = Some(accumulated);
    summary.unmeasured_request_count = unmeasured_request_count;
    summary.message_usage_prefix = prefix;
    summary.message_usage_prefix_unmeasured_request_count = prefix_unmeasured_request_count;
    inner.trace_usage_diagnostic("late_request_usage_reconciled", || {
        json!({
            "previous": claude_usage_diagnostic_fields(previous.as_ref()),
            "updated": claude_usage_diagnostic_fields(Some(&updated)),
            "original_generation": generation,
            "revised_responses": revisions.len(),
            "state": claude_usage_diagnostic_state(summary),
        })
    });
    for (position, usage) in revisions {
        let closed = &mut summary.closed_request_usage[position];
        closed.usage = usage.clone();
        inner
            .emitter
            .message_metadata_updated(protocol::MessageMetadataUpdateData {
                message_id: closed.message_id.clone(),
                model_info: None,
                token_usage: claude_message_token_usage(usage),
                context_breakdown: None,
            });
    }
}

fn claude_usage_diagnostic_fields(usage: Option<&Value>) -> Value {
    let Some(usage) = usage else {
        return Value::Null;
    };
    let mut fields = serde_json::Map::new();
    for path in [
        "/input_tokens",
        "/output_tokens",
        "/total_tokens",
        "/cached_prompt_tokens",
        "/cache_read_input_tokens",
        "/cache_creation_input_tokens",
        "/reasoning_tokens",
        "/context_window",
        "/output_tokens_details/thinking_tokens",
        "/cache_creation/ephemeral_1h_input_tokens",
        "/cache_creation/ephemeral_5m_input_tokens",
    ] {
        if let Some(value) = usage.pointer(path) {
            fields.insert(path[1..].to_owned(), json!(value.as_u64()));
        }
    }
    Value::Object(fields)
}

fn claude_usage_diagnostic_state(summary: &ClaudeStdoutSummary) -> Value {
    let carry = match summary.message_usage_carry.as_ref() {
        Some(TokenUsageScope::Known { usage }) => json!({"known": usage}),
        Some(TokenUsageScope::Unavailable { .. }) => json!({"unavailable": true}),
        None => Value::Null,
    };
    json!({
        "invocation_ordinal": summary.turn_id,
        "request_ordinal": summary.usage_diagnostic_current_request,
        "phase_ordinal": summary.emitted_phase_count,
        "captured_generation": summary.message_usage_generation,
        "request": claude_usage_diagnostic_fields(summary.usage.as_ref()),
        "accumulated_requests": claude_usage_diagnostic_fields(summary.accumulated_request_usage.as_ref()),
        "unmeasured_requests": summary.unmeasured_request_count,
        "prefix": claude_usage_diagnostic_fields(summary.message_usage_prefix.as_ref()),
        "prefix_unmeasured_requests": summary.message_usage_prefix_unmeasured_request_count,
        "carry": carry,
        "native_result": claude_usage_diagnostic_fields(summary.result_turn_usage.as_ref()),
    })
}

fn observe_claude_usage_diagnostic(
    summary: &mut ClaudeStdoutSummary,
    segment: &SegmentState,
    inner: &ClaudeInner,
    phase: &'static str,
    native_message_id: Option<&str>,
    raw: Option<&Value>,
) -> Option<usize> {
    if !tracing::enabled!(target: "tyde_claude_usage_diagnostic", tracing::Level::INFO) {
        return None;
    }
    let ordinal = native_message_id.and_then(|id| {
        if let Some(ordinal) = summary.usage_diagnostic_requests.get(id) {
            Some(*ordinal)
        } else if summary.usage_diagnostic_requests.len() < 32 {
            let ordinal = summary.usage_diagnostic_requests.len();
            summary
                .usage_diagnostic_requests
                .insert(id.to_owned(), ordinal);
            Some(ordinal)
        } else {
            None
        }
    });
    inner.trace_usage_diagnostic(phase, || {
        json!({
            "state": claude_usage_diagnostic_state(summary),
            "observed_request_ordinal": ordinal,
            "request_ordinal_limit_reached": summary.usage_diagnostic_requests.len() == 32,
            "matches_current_request": native_message_id.is_some()
                && native_message_id == segment.current_claude_message_id.as_deref(),
            "already_closed_request": ordinal.is_some_and(|ordinal| {
                summary.usage_diagnostic_closed_requests.contains(&ordinal)
            }),
            "raw": claude_usage_diagnostic_fields(raw),
            "parsed": claude_usage_diagnostic_fields(parse_token_usage(raw).as_ref()),
        })
    });
    ordinal
}

fn trace_claude_usage_reader_frame(inner: &ClaudeInner, value: &Value) {
    let frame = match value.get("type").and_then(Value::as_str) {
        Some("assistant") => Some(("assistant", value.pointer("/message/usage"))),
        Some("result") => Some(("result", value.get("usage"))),
        Some("control_request") => Some(("control_request", None)),
        Some("stream_event") => match value.pointer("/event/type").and_then(Value::as_str) {
            Some("message_start") => Some(("message_start", value.pointer("/event/message/usage"))),
            Some("message_delta") => Some(("message_delta", value.pointer("/event/usage"))),
            Some("message_stop") => Some(("message_stop", None)),
            _ => None,
        },
        _ => None,
    };
    if let Some((kind, raw)) = frame {
        inner.trace_usage_diagnostic("reader_frame", || {
            json!({
                "kind": kind,
                "child": extract_parent_tool_use_id(value).is_some(),
                "raw": claude_usage_diagnostic_fields(raw),
            })
        });
    }
}

fn align_claude_message_usage_generation(summary: &mut ClaudeStdoutSummary, inner: &ClaudeInner) {
    let generation = inner
        .message_usage_generation
        .load(std::sync::atomic::Ordering::Relaxed);
    if summary.message_usage_generation == Some(generation) {
        return;
    }
    let previous_generation = summary.message_usage_generation;
    if summary.message_usage_generation.is_some() {
        summary.message_usage_prefix = summary.accumulated_request_usage.clone();
        summary.message_usage_prefix_unmeasured_request_count = summary.unmeasured_request_count;
        summary.message_usage_carry = None;
        if summary.emitted_phase_count <= 8 {
            eprintln!(
                "Claude usage diagnostic: phase=working_generation_changed prior_requests_measured={}",
                summary.message_usage_prefix.is_some()
            );
        }
    }
    summary.message_usage_generation = Some(generation);
    inner.trace_usage_diagnostic("generation_prefix_captured", || {
        json!({
            "previous_generation": previous_generation,
            "state": claude_usage_diagnostic_state(summary),
        })
    });
}

fn scope_claude_message_turn_usage(
    summary: &ClaudeStdoutSummary,
    total: Option<Value>,
    inner: &ClaudeInner,
) -> Option<Value> {
    inner.trace_usage_diagnostic("scope_operands", || {
        json!({
            "state": claude_usage_diagnostic_state(summary),
            "total_argument": claude_usage_diagnostic_fields(total.as_ref()),
        })
    });
    if summary.message_usage_prefix_unmeasured_request_count != 0 {
        return None;
    }
    let mut total = total?;
    // The native result covers the whole invocation. Only its own measured
    // requests before this emitted working generation have already been paid
    // to earlier generations; preserve the full native result everywhere else.
    if let Some(prefix) = summary.message_usage_prefix.as_ref() {
        for key in [
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "cached_prompt_tokens",
            "cache_creation_input_tokens",
            "reasoning_tokens",
        ] {
            let remaining = total
                .get(key)
                .and_then(Value::as_u64)
                .zip(prefix.get(key).and_then(Value::as_u64))
                .and_then(|(total, prefix)| total.checked_sub(prefix));
            let Some(remaining) = remaining else {
                tracing::error!(key, "Claude message usage cannot partition its native turn");
                inner.emit_error("Claude reported inconsistent usage across working generations.");
                return None;
            };
            total[key] = json!(remaining);
        }
    }
    let scoped = match summary.message_usage_carry.as_ref() {
        Some(TokenUsageScope::Known { usage }) => {
            Some(add_token_usage(Some(&json!(usage)), &total))
        }
        Some(TokenUsageScope::Unavailable { .. }) => None,
        None => Some(total),
    };
    inner.trace_usage_diagnostic(
        "scope_output",
        || json!({"scoped": claude_usage_diagnostic_fields(scoped.as_ref())}),
    );
    scoped
}

fn add_token_usage(accumulated: Option<&Value>, usage: &Value) -> Value {
    let context_window = usage
        .get("context_window")
        .and_then(Value::as_u64)
        .or_else(|| {
            accumulated.and_then(|value| value.get("context_window").and_then(Value::as_u64))
        });
    let summed = |key| {
        accumulated
            .map(|value| usage_value_u64(value, key))
            .unwrap_or(0)
            .saturating_add(usage_value_u64(usage, key))
    };

    json!({
        "input_tokens": summed("input_tokens"),
        "output_tokens": summed("output_tokens"),
        "total_tokens": summed("total_tokens"),
        "cached_prompt_tokens": summed("cached_prompt_tokens"),
        "cache_creation_input_tokens": summed("cache_creation_input_tokens"),
        "reasoning_tokens": summed("reasoning_tokens"),
        "context_window": context_window,
    })
}

fn extract_result_error(value: &Value) -> Option<String> {
    if let Some(error) = value.get("error") {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            let trimmed = message.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        if let Some(message) = error.as_str() {
            let trimmed = message.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        let mut joined = Vec::new();
        for err in errors {
            if let Some(message) = err.get("message").and_then(Value::as_str) {
                let trimmed = message.trim();
                if !trimmed.is_empty() {
                    joined.push(trimmed.to_string());
                }
            } else if let Some(message) = err.as_str() {
                let trimmed = message.trim();
                if !trimmed.is_empty() {
                    joined.push(trimmed.to_string());
                }
            }
        }
        if !joined.is_empty() {
            return Some(joined.join("; "));
        }
    }

    None
}

fn normalize_nonempty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalize_optional_string(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    value.as_str().and_then(normalize_nonempty)
}

fn parse_claude_effort_setting(value: &Value) -> Result<Option<ClaudeEffort>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let text = value
        .as_str()
        .ok_or_else(|| format!("Claude effort must be a string or null, got {value}"))?;
    normalize_nonempty(text)
        .map(|text| ClaudeEffort::parse(&text))
        .transpose()
}

fn normalize_claude_permission_mode(value: &Value) -> Option<String> {
    let normalized = normalize_optional_string(value)?.to_ascii_lowercase();
    match normalized.as_str() {
        "acceptedits" => Some("acceptEdits".to_string()),
        "bypasspermissions" => Some("bypassPermissions".to_string()),
        // Tyde currently runs Claude without permission gating; treat legacy/default
        // values as bypass to avoid approval prompts for existing sessions.
        "default" => Some("bypassPermissions".to_string()),
        "delegate" => Some("delegate".to_string()),
        "dontask" => Some("dontAsk".to_string()),
        "plan" => Some("plan".to_string()),
        _ => None,
    }
}

// Conformance pins adapter scheduling, not provider data. Release builds have
// no gate; debug sessions without the explicit test socket take the normal path.
#[cfg(all(debug_assertions, feature = "test-support", unix))]
async fn claude_conformance_prompt_boundary() -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(path) = std::env::var_os("TYDE_CLAUDE_PROMPT_GATE") else {
        return Ok(());
    };
    let mut gate = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|error| format!("Claude conformance admission gate unavailable: {error}"))?;
    gate.write_all(b"P")
        .await
        .map_err(|error| format!("Claude conformance admission receipt failed: {error}"))?;
    let released = gate
        .read_u8()
        .await
        .map_err(|error| format!("Claude conformance admission release failed: {error}"))?;
    if released != b'R' {
        return Err("Claude conformance admission release is invalid".to_owned());
    }
    Ok(())
}

fn build_stream_json_user_message(prompt: &str, images: &[ImageAttachment]) -> Value {
    let mut content_blocks = Vec::new();
    if !prompt.trim().is_empty() {
        content_blocks.push(json!({
            "type": "text",
            "text": prompt,
        }));
    }

    for image in images {
        let media_type =
            normalize_nonempty(&image.media_type).unwrap_or_else(|| "image/png".to_string());
        if image.data.trim().is_empty() {
            continue;
        }
        content_blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": image.data,
            }
        }));
    }

    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content_blocks,
        }
    })
}

fn normalize_tool_name(tool_name: &str) -> String {
    tool_name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

fn claude_is_modify_tool_name(tool_name: &str) -> bool {
    matches!(
        normalize_tool_name(tool_name).as_str(),
        "edit" | "multiedit" | "write" | "notebookedit" | "applypatch"
    )
}

fn claude_is_run_command_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "bash"
}

fn claude_is_read_tool_name(tool_name: &str) -> bool {
    matches!(
        normalize_tool_name(tool_name).as_str(),
        "read" | "notebookread"
    )
}

fn claude_is_todo_write_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "todowrite"
}

fn claude_is_task_create_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "taskcreate"
}

fn claude_is_task_update_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "taskupdate"
}

#[derive(Default)]
struct ClaudeTaskTracker {
    tasks: BTreeMap<u64, protocol::Task>,
    provider_ids: HashMap<u64, u64>,
    pending: HashMap<String, ClaudePendingTaskCall>,
    next_local_id: u64,
}

enum ClaudePendingTaskCall {
    Create { local_id: Option<u64> },
    Update { provider_id: u64, arguments: Value },
}

impl ClaudeTaskTracker {
    fn observe_request(&mut self, tool_call: &ClaudeToolCall) -> Option<protocol::TaskList> {
        if claude_is_todo_write_tool_name(&tool_call.name) {
            let tasks = claude_task_update_from_todo_write(&tool_call.arguments)?;
            self.tasks = tasks
                .tasks
                .iter()
                .cloned()
                .map(|task| (task.id, task))
                .collect();
            self.provider_ids.clear();
            self.pending.clear();
            self.next_local_id = self
                .tasks
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            return Some(tasks);
        }

        if claude_is_task_create_tool_name(&tool_call.name) {
            let local_id = task_description(&tool_call.arguments).map(|description| {
                let local_id = self.next_local_id.max(1);
                self.next_local_id = local_id.saturating_add(1);
                self.tasks.insert(
                    local_id,
                    protocol::Task {
                        id: local_id,
                        description,
                        status: protocol::TaskStatus::Pending,
                    },
                );
                local_id
            });
            self.pending.insert(
                tool_call.id.clone(),
                ClaudePendingTaskCall::Create { local_id },
            );
            return local_id.map(|_| self.snapshot());
        }

        if claude_is_task_update_tool_name(&tool_call.name) {
            let provider_id = task_id_from_value(&tool_call.arguments)?;
            self.pending.insert(
                tool_call.id.clone(),
                ClaudePendingTaskCall::Update {
                    provider_id,
                    arguments: tool_call.arguments.clone(),
                },
            );
        }
        None
    }

    fn observe_completion(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        result: &Value,
    ) -> Option<protocol::TaskList> {
        let pending = self.pending.remove(tool_call_id)?;
        let before = serde_json::to_value(self.snapshot()).ok()?;
        match pending {
            ClaudePendingTaskCall::Create { local_id }
                if claude_is_task_create_tool_name(tool_name) =>
            {
                let local_id = match local_id {
                    Some(local_id) => local_id,
                    None => {
                        let description = task_description_from_result(result)?;
                        let local_id = self.next_local_id.max(1);
                        self.next_local_id = local_id.saturating_add(1);
                        self.tasks.insert(
                            local_id,
                            protocol::Task {
                                id: local_id,
                                description,
                                status: protocol::TaskStatus::Pending,
                            },
                        );
                        local_id
                    }
                };
                if let Some(provider_id) = task_id_from_value(result) {
                    self.provider_ids.insert(provider_id, local_id);
                }
            }
            ClaudePendingTaskCall::Update {
                provider_id,
                arguments,
            } if claude_is_task_update_tool_name(tool_name) => {
                let local_id = self
                    .provider_ids
                    .get(&provider_id)
                    .copied()
                    .or_else(|| self.tasks.contains_key(&provider_id).then_some(provider_id))?;
                let task = self.tasks.get_mut(&local_id)?;
                if let Some(description) = task_description(&arguments) {
                    task.description = description;
                }
                if let Some(status) = arguments
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(task_status)
                {
                    task.status = status;
                }
            }
            _ => return None,
        }
        let snapshot = self.snapshot();
        (serde_json::to_value(&snapshot).ok()? != before).then_some(snapshot)
    }

    fn snapshot(&self) -> protocol::TaskList {
        protocol::TaskList {
            title: String::new(),
            tasks: self.tasks.values().cloned().collect(),
        }
    }
}

fn task_description(value: &Value) -> Option<String> {
    ["subject", "description", "content", "activeForm"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn task_description_from_result(value: &Value) -> Option<String> {
    if let Some(description) = task_description(value) {
        return Some(description);
    }
    let text = value.as_str()?.trim();
    text.split_once(':')
        .map(|(_, description)| description.trim())
        .filter(|description| !description.is_empty())
        .map(str::to_string)
}

fn task_id_from_value(value: &Value) -> Option<u64> {
    for key in ["taskId", "task_id", "id"] {
        if let Some(id) = value.get(key).and_then(value_as_u64) {
            return Some(id);
        }
    }
    if let Some(text) = value.as_str() {
        if let Some(after_hash) = text.split('#').nth(1) {
            let digits = after_hash
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect::<String>();
            if let Ok(id) = digits.parse() {
                return Some(id);
            }
        }
        return text.trim().parse().ok();
    }
    value
        .as_object()
        .and_then(|object| object.values().find_map(task_id_from_value))
}

fn value_as_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn task_status(value: &str) -> Option<protocol::TaskStatus> {
    match value.trim().to_ascii_lowercase().as_str() {
        "pending" => Some(protocol::TaskStatus::Pending),
        "in_progress" | "inprogress" | "active" => Some(protocol::TaskStatus::InProgress),
        "completed" | "complete" | "done" => Some(protocol::TaskStatus::Completed),
        "failed" | "cancelled" | "canceled" | "deleted" => Some(protocol::TaskStatus::Failed),
        _ => None,
    }
}

fn claude_is_ask_user_question_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "askuserquestion"
}

fn claude_is_exit_plan_mode_tool_name(tool_name: &str) -> bool {
    normalize_tool_name(tool_name) == "exitplanmode"
}

/// Convert a TodoWrite tool call's arguments into a TaskUpdate event value.
///
/// Claude Code's TodoWrite sends `{ "todos": [{ "content": "...", "status": "...", "activeForm": "..." }, ...] }`.
/// We map this to our protocol's `TaskUpdate` → `TaskList { title, tasks: [Task { id, description, status }] }`.
/// For in-progress tasks the `activeForm` field is used as the description (present-tense),
/// otherwise `content` (imperative form).
/// Build a `TaskList` payload from a Claude `TodoWrite` tool call's
/// `arguments`. Returns `None` when the call does not carry a todos
/// array. Emission goes through `emitter.task_update`; callers must
/// deserialize into `protocol::TaskList` before passing on.
fn claude_task_update_from_todo_write(arguments: &Value) -> Option<protocol::TaskList> {
    let todos = arguments.get("todos")?.as_array()?;
    let mut tasks = Vec::with_capacity(todos.len());
    for (i, todo) in todos.iter().enumerate() {
        let status = todo
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending");
        let description = if status == "in_progress" {
            todo.get("activeForm")
                .and_then(Value::as_str)
                .or_else(|| todo.get("content").and_then(Value::as_str))
        } else {
            todo.get("content")
                .and_then(Value::as_str)
                .or_else(|| todo.get("activeForm").and_then(Value::as_str))
        }
        .unwrap_or("");
        tasks.push(json!({
            "id": i,
            "description": description,
            "status": status,
        }));
    }
    let value = json!({
        "title": "",
        "tasks": tasks,
    });
    serde_json::from_value::<protocol::TaskList>(value).ok()
}

#[derive(Debug, Clone)]
struct ClaudeRunCommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

impl ClaudeRunCommandResult {
    fn as_tool_result(&self) -> Value {
        json!({
            "kind": "RunCommand",
            "exit_code": self.exit_code,
            "stdout": self.stdout,
            "stderr": self.stderr,
        })
    }
}

fn claude_run_command_result_from_tool_block(
    block: &Value,
    result_text: &str,
    default_exit_code: i32,
    treat_text_as_stderr: bool,
) -> ClaudeRunCommandResult {
    let mut parsed = block
        .get("result")
        .and_then(|value| parse_run_command_result_from_value(value, default_exit_code))
        .or_else(|| {
            block
                .get("content")
                .and_then(|value| parse_run_command_result_from_value(value, default_exit_code))
        })
        .or_else(|| {
            serde_json::from_str::<Value>(result_text)
                .ok()
                .and_then(|value| parse_run_command_result_from_value(&value, default_exit_code))
        })
        .unwrap_or(ClaudeRunCommandResult {
            exit_code: default_exit_code,
            stdout: String::new(),
            stderr: String::new(),
        });

    if let Some(code) = parse_exit_code_from_text(result_text) {
        parsed.exit_code = code;
    }

    if parsed.stdout.trim().is_empty() && parsed.stderr.trim().is_empty() {
        if let Some((stdout, stderr)) = parse_command_output_sections(result_text) {
            parsed.stdout = stdout;
            parsed.stderr = stderr;
        } else if treat_text_as_stderr {
            parsed.stderr = result_text.to_string();
        } else {
            parsed.stdout = result_text.to_string();
        }
    }

    parsed
}

fn parse_run_command_result_from_value(
    value: &Value,
    default_exit_code: i32,
) -> Option<ClaudeRunCommandResult> {
    match value {
        Value::Object(map) => {
            let exit_code = [
                "exit_code",
                "exitCode",
                "code",
                "return_code",
                "returnCode",
                "status",
            ]
            .iter()
            .find_map(|key| value_to_i32(map.get(*key)))
            .unwrap_or(default_exit_code);
            let stdout = map
                .get("stdout")
                .or_else(|| map.get("output"))
                .or_else(|| map.get("std_out"))
                .map(value_to_string)
                .unwrap_or_default();
            let stderr = map
                .get("stderr")
                .or_else(|| map.get("error"))
                .or_else(|| map.get("std_err"))
                .map(value_to_string)
                .unwrap_or_default();

            if stdout.is_empty() && stderr.is_empty() && exit_code == default_exit_code {
                return None;
            }

            Some(ClaudeRunCommandResult {
                exit_code,
                stdout,
                stderr,
            })
        }
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|parsed| parse_run_command_result_from_value(&parsed, default_exit_code)),
        _ => None,
    }
}

fn value_to_i32(value: Option<&Value>) -> Option<i32> {
    let raw = value?;
    if let Some(number) = raw.as_i64() {
        return i32::try_from(number).ok();
    }
    raw.as_str()
        .and_then(|text| text.trim().parse::<i32>().ok())
}

fn value_to_string(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    serde_json::to_string(value).unwrap_or_default()
}

fn parse_command_output_sections(text: &str) -> Option<(String, String)> {
    let mut stdout_lines: Vec<String> = Vec::new();
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut section: Option<&str> = None;
    let mut saw_marker = false;

    for raw_line in text.lines() {
        let trimmed_start = raw_line.trim_start();
        let lower = trimmed_start.to_ascii_lowercase();
        if lower.starts_with("stdout:") {
            saw_marker = true;
            section = Some("stdout");
            let (_, rest) = trimmed_start.split_at("stdout:".len());
            let rest = rest.trim_start();
            if !rest.is_empty() {
                stdout_lines.push(rest.to_string());
            }
            continue;
        }
        if lower.starts_with("stderr:") {
            saw_marker = true;
            section = Some("stderr");
            let (_, rest) = trimmed_start.split_at("stderr:".len());
            let rest = rest.trim_start();
            if !rest.is_empty() {
                stderr_lines.push(rest.to_string());
            }
            continue;
        }

        match section {
            Some("stdout") => stdout_lines.push(raw_line.to_string()),
            Some("stderr") => stderr_lines.push(raw_line.to_string()),
            _ => {}
        }
    }

    if !saw_marker {
        return None;
    }

    Some((
        stdout_lines.join("\n").trim().to_string(),
        stderr_lines.join("\n").trim().to_string(),
    ))
}

fn parse_exit_code_from_text(text: &str) -> Option<i32> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("exit") {
            continue;
        }
        if let Some(value) = extract_first_i32(line) {
            return Some(value);
        }
    }
    None
}

fn extract_first_i32(text: &str) -> Option<i32> {
    let mut token = String::new();
    for ch in text.chars() {
        if ch == '-' && token.is_empty() {
            token.push(ch);
            continue;
        }
        if ch.is_ascii_digit() {
            token.push(ch);
            continue;
        }
        if !token.is_empty()
            && token != "-"
            && let Ok(parsed) = token.parse::<i32>()
        {
            return Some(parsed);
        }
        token.clear();
    }

    if !token.is_empty() && token != "-" {
        return token.parse::<i32>().ok();
    }

    None
}

fn run_command_failure_summary(result: &ClaudeRunCommandResult, fallback: &str) -> String {
    if !result.stderr.trim().is_empty() {
        return first_line_trimmed(&result.stderr, 140);
    }
    if !fallback.trim().is_empty() {
        return first_line_trimmed(fallback, 140);
    }
    format!("Command failed with exit code {}", result.exit_code)
}

fn claude_argument_string(arguments: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = arguments.get(*key).and_then(Value::as_str)
            && let Some(normalized) = normalize_nonempty(value)
        {
            return Some(normalized);
        }
    }
    None
}

fn claude_argument_file_path(arguments: &Value) -> Option<String> {
    claude_argument_string(
        arguments,
        &[
            "file_path",
            "path",
            "filename",
            "notebook_path",
            "target_file",
        ],
    )
}

fn claude_argument_file_paths(arguments: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(path) = claude_argument_file_path(arguments) {
        paths.push(path);
    }

    for key in ["file_paths", "paths"] {
        let Some(values) = arguments.get(key).and_then(Value::as_array) else {
            continue;
        };
        for value in values {
            if let Some(path) = value.as_str().and_then(normalize_nonempty)
                && !paths.iter().any(|existing| existing == &path)
            {
                paths.push(path);
            }
        }
    }

    paths
}

#[derive(Clone, Default)]
struct ExitPlanModePlanInfo {
    plan: Option<String>,
    plan_path: Option<String>,
}

fn exit_plan_mode_plan_info_from_arguments(arguments: &Value) -> ExitPlanModePlanInfo {
    ExitPlanModePlanInfo {
        plan: claude_argument_string(
            arguments,
            &["plan", "plan_content", "planContent", "content"],
        ),
        plan_path: claude_argument_string(
            arguments,
            &[
                "plan_path",
                "planPath",
                "planFilePath",
                "file_path",
                "filePath",
                "path",
            ],
        ),
    }
}

fn exit_plan_mode_plan_info_from_tool_calls<'a>(
    tool_calls: impl IntoIterator<Item = &'a ClaudeToolCall>,
) -> Option<ExitPlanModePlanInfo> {
    tool_calls.into_iter().find_map(|tool_call| {
        if normalize_tool_name(&tool_call.name) != "write" {
            return None;
        }
        let plan_path = claude_argument_file_path(&tool_call.arguments)?;
        if !plan_path.contains(".claude/plans/") {
            return None;
        }
        let plan =
            claude_argument_string(&tool_call.arguments, &["content", "text", "new_content"])?;
        Some(ExitPlanModePlanInfo {
            plan: Some(plan),
            plan_path: Some(plan_path),
        })
    })
}

fn enrich_exit_plan_mode_arguments(
    arguments: Value,
    fallback: Option<ExitPlanModePlanInfo>,
) -> Value {
    let mut object = arguments.as_object().cloned().unwrap_or_default();
    let existing = exit_plan_mode_plan_info_from_arguments(&Value::Object(object.clone()));
    if existing.plan.is_none()
        && let Some(plan) = fallback.as_ref().and_then(|info| info.plan.clone())
    {
        object.insert("plan".to_string(), Value::String(plan));
    }
    if existing.plan_path.is_none()
        && let Some(plan_path) = fallback.as_ref().and_then(|info| info.plan_path.clone())
    {
        object.insert("planFilePath".to_string(), Value::String(plan_path));
    }
    Value::Object(object)
}

fn enrich_exit_plan_mode_tool_calls(summary: &mut ClaudeStdoutSummary) {
    let Some(plan_info) = exit_plan_mode_plan_info_from_tool_calls(summary.tool_calls.iter())
        .or_else(|| exit_plan_mode_plan_info_from_tool_calls(summary.tool_call_by_id.values()))
    else {
        return;
    };

    let mut changed = Vec::new();
    for tool_call in &mut summary.tool_calls {
        if !claude_is_exit_plan_mode_tool_name(&tool_call.name) {
            continue;
        }
        let enriched =
            enrich_exit_plan_mode_arguments(tool_call.arguments.clone(), Some(plan_info.clone()));
        if enriched != tool_call.arguments {
            tool_call.arguments = enriched;
            changed.push(tool_call.clone());
        }
    }
    for tool_call in changed {
        summary
            .tool_call_by_id
            .insert(tool_call.id.clone(), tool_call);
    }
}

fn parse_edit_pair(arguments: &Value) -> Option<(String, String)> {
    let before = claude_argument_string(arguments, &["old_string", "old_text", "oldText", "old"])
        .unwrap_or_default();
    let after = claude_argument_string(arguments, &["new_string", "new_text", "newText", "new"])
        .unwrap_or_default();
    if before.is_empty() && after.is_empty() {
        None
    } else {
        Some((before, after))
    }
}

fn parse_multiedit_preview(arguments: &Value) -> Option<(String, String)> {
    let Some(edits) = arguments.get("edits").and_then(Value::as_array) else {
        return parse_edit_pair(arguments);
    };

    let mut before_chunks = Vec::new();
    let mut after_chunks = Vec::new();
    for edit in edits {
        let Some((before, after)) = parse_edit_pair(edit) else {
            continue;
        };
        before_chunks.push(before);
        after_chunks.push(after);
    }

    if before_chunks.is_empty() && after_chunks.is_empty() {
        return None;
    }

    Some((before_chunks.join("\n"), after_chunks.join("\n")))
}

fn claude_modify_preview(tool_name: &str, arguments: &Value) -> Option<ClaudeModifyPreview> {
    if !claude_is_modify_tool_name(tool_name) {
        return None;
    }
    let file_path = claude_argument_file_path(arguments)?;
    let normalized_tool = normalize_tool_name(tool_name);

    let (before, after) = match normalized_tool.as_str() {
        "write" => {
            let after = claude_argument_string(arguments, &["content", "text", "new_content"])
                .unwrap_or_default();
            let path = tyde_process_env::launch::WorkspacePath::execution(&file_path).ok()?;
            let before = match std::fs::read_to_string(path.on_host()) {
                Ok(before) => before,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(_) => return None,
            };
            (before, after)
        }
        "multiedit" => parse_multiedit_preview(arguments)?,
        "edit" | "notebookedit" => parse_edit_pair(arguments).or_else(|| {
            claude_argument_string(arguments, &["content", "text", "new_content"])
                .map(|after| (String::new(), after))
        })?,
        "applypatch" => {
            // Without explicit before/after snapshots we cannot render a reliable diff preview.
            return None;
        }
        _ => return None,
    };

    let (lines_added, lines_removed) = crate::backend::estimate_line_delta(&before, &after);
    Some(ClaudeModifyPreview {
        file_path,
        before,
        after,
        lines_added,
        lines_removed,
    })
}

fn claude_ask_user_questions(arguments: &Value) -> Vec<protocol::AskUserQuestion> {
    if let Some(questions) = arguments.get("questions").and_then(Value::as_array) {
        return questions
            .iter()
            .map(claude_ask_user_question_from_value)
            .collect();
    }

    if arguments
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        return vec![claude_ask_user_question_from_value(arguments)];
    }

    Vec::new()
}

fn claude_ask_user_question_from_value(value: &Value) -> protocol::AskUserQuestion {
    protocol::AskUserQuestion {
        id: claude_argument_string(value, &["id"]).map(protocol::UserQuestionId),
        question: claude_argument_string(value, &["question", "prompt"]).unwrap_or_default(),
        header: claude_argument_string(value, &["header", "title"]),
        options: claude_ask_user_question_options(value),
        answer_schema: None,
        multi_select: claude_argument_bool(value, &["multiSelect", "multi_select"])
            .unwrap_or(false),
    }
}

fn claude_ask_user_question_options(value: &Value) -> Vec<protocol::AskUserQuestionOption> {
    let Some(options) = value.get("options").and_then(Value::as_array) else {
        return Vec::new();
    };

    let parsed = options
        .iter()
        .map(|option| {
            if let Some(label) = option.as_str().and_then(normalize_nonempty) {
                return protocol::AskUserQuestionOption {
                    label,
                    description: None,
                };
            }

            protocol::AskUserQuestionOption {
                label: claude_argument_string(option, &["label", "value"]).unwrap_or_default(),
                description: claude_argument_string(option, &["description"]),
            }
        })
        .collect::<Vec<_>>();
    if parsed.len() == 2
        && parsed[0].label == CLAUDE_FREE_TEXT_SENTINEL
        && parsed[1].label == CLAUDE_FREE_TEXT_OTHER
    {
        Vec::new()
    } else {
        parsed
    }
}

fn claude_argument_bool(arguments: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(value) = arguments.get(*key).and_then(Value::as_bool) {
            return Some(value);
        }
    }
    None
}

/// `preview` is the snapshot `register_tool_call` took when the tool call was
/// first seen. It is the authoritative one and must be preferred wherever it
/// exists: a `Write` preview's `before` is the file as it stood *before* the
/// tool ran, and the only way to learn that is to read the file, so recomputing
/// it here reads whatever is on disk at emission time instead.
///
/// Emission is not ordered against execution. When a `tool_result` arrives
/// while the response is still streaming, the request is emitted from
/// `consume_user_tool_result` — after the CLI has already written the file — and
/// a recomputed `before` comes back equal to `after`. Measured on ~30% of
/// creations: the card renders an edit with no lines in it, because the UI
/// diffs those two strings verbatim.
fn claude_tool_request_type(
    tool_name: &str,
    arguments: &Value,
    preview: Option<&ClaudeModifyPreview>,
) -> Value {
    if is_subagent_tool_name(tool_name) {
        let prompt = claude_argument_string(arguments, &["prompt"])
            .or_else(|| claude_argument_string(arguments, &["description"]));
        let name = claude_argument_string(arguments, &["name"])
            .or_else(|| claude_argument_string(arguments, &["description"]));
        let execution_mode = match claude_subagent_execution(claude_argument_bool(
            arguments,
            &["run_in_background"],
        )) {
            SubAgentExecution::Background => protocol::AgentExecutionMode::Background,
            SubAgentExecution::Foreground => protocol::AgentExecutionMode::Foreground,
            SubAgentExecution::Unknown => unreachable!("Claude Agent execution is classified"),
        };
        return serde_json::to_value(protocol::ToolRequestType::AgentSpawn {
            prompt,
            name,
            execution_mode,
        })
        .expect("serialize Claude agent spawn request");
    }

    // Recomputed only for the callers that have no snapshot: the replay builder,
    // and the two permission-flow sites that rewrite a tool call's arguments
    // after it was registered and so cannot reuse a snapshot taken from the old
    // ones. Neither runs a `Write` against a file the CLI has already touched.
    let recomputed;
    let preview = match preview {
        Some(preview) => Some(preview),
        None => {
            recomputed = claude_modify_preview(tool_name, arguments);
            recomputed.as_ref()
        }
    };
    if let Some(preview) = preview {
        return json!({
            "kind": "ModifyFile",
            "file_path": preview.file_path,
            "before": preview.before,
            "after": preview.after,
        });
    }

    if claude_is_run_command_tool_name(tool_name) {
        let command = arguments
            .get("command")
            .and_then(Value::as_str)
            .or_else(|| arguments.get("cmd").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let working_directory = arguments
            .get("cwd")
            .or_else(|| arguments.get("working_directory"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return json!({
            "kind": "RunCommand",
            "command": command,
            "working_directory": working_directory,
        });
    }

    if claude_is_read_tool_name(tool_name) {
        let file_paths = claude_argument_file_paths(arguments);
        if !file_paths.is_empty() {
            return json!({
                "kind": "ReadFiles",
                "file_paths": file_paths,
            });
        }
    }

    if claude_is_ask_user_question_tool_name(tool_name) {
        return json!({
            "kind": "AskUserQuestion",
            "questions": claude_ask_user_questions(arguments),
        });
    }

    if claude_is_exit_plan_mode_tool_name(tool_name) {
        let plan_info = exit_plan_mode_plan_info_from_arguments(arguments);
        return json!({
            "kind": "ExitPlanMode",
            "plan": plan_info.plan,
            "plan_path": plan_info.plan_path,
        });
    }

    json!({
        "kind": "Other",
        "args": arguments,
    })
}

fn claude_public_tool_result(tool_name: &str, success: bool, tool_result: Value) -> Value {
    if !is_subagent_tool_name(tool_name) {
        return tool_result;
    }

    serde_json::to_value(protocol::ToolExecutionResult::Other {
        result: json!({
            "status": if success { "completed" } else { "failed" },
        }),
    })
    .expect("serialize Claude agent result")
}

fn normalize_claude_mcp_call_tool_result(block: &Value) -> super::NormalizedMcpToolResult {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type")]
    enum NativeImageSource {
        #[serde(rename = "base64")]
        Base64 { media_type: String, data: String },
    }
    let mut block = block.clone();
    if let Some(content) = block.get_mut("content").and_then(Value::as_array_mut) {
        for part in content {
            if part.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let Some(source) = part.get("source") else {
                continue;
            };
            tracing::warn!(
                source_type_present = source.get("type").is_some(),
                media_type_present = source.get("media_type").is_some(),
                data_present = source.get("data").is_some(),
                "Claude MCP image diagnostic: native image source requires canonical projection"
            );
            let NativeImageSource::Base64 { media_type, data } = match serde_json::from_value(
                source.clone(),
            ) {
                Ok(source) => source,
                Err(_) => {
                    return super::NormalizedMcpToolResult {
                        success: false,
                        error: Some("Claude MCP image source is invalid or unsupported".to_owned()),
                        tool_result: json!({"kind":"Error", "short_message":"Claude MCP image source is invalid or unsupported", "detailed_message":"The native image result could not be projected onto the MCP contract"}),
                    };
                }
            };
            // The CLI's transcript uses Anthropic image blocks, not MCP image
            // blocks. Preserve the native pixels while restoring the MCP shape.
            *part = serde_json::to_value(rmcp::model::Content::image(data, media_type))
                .expect("serialize typed MCP image content");
        }
    }
    normalize_mcp_call_tool_result(&block)
}

fn claude_tool_execution_outcome(
    success: bool,
    tool_result: Value,
    error: Option<String>,
) -> ToolExecutionOutcome {
    if success {
        let result = serde_json::from_value::<ToolExecutionResult>(tool_result.clone()).unwrap_or(
            ToolExecutionResult::Other {
                result: tool_result,
            },
        );
        return ToolExecutionOutcome::Succeeded { result };
    }
    if tool_result.get("kind").and_then(Value::as_str) == Some("Cancelled") {
        return ToolExecutionOutcome::Cancelled {
            message: tool_result
                .get("message")
                .and_then(Value::as_str)
                .and_then(normalize_nonempty)
                .unwrap_or_else(|| "Tool execution was cancelled".to_owned()),
        };
    }
    let details = tool_result
        .get("detailed_message")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
        .or_else(|| (!tool_result.is_null()).then(|| tool_result.to_string()));
    ToolExecutionOutcome::Failed {
        message: error
            .and_then(|message| normalize_nonempty(&message))
            .or_else(|| {
                tool_result
                    .get("short_message")
                    .and_then(Value::as_str)
                    .and_then(normalize_nonempty)
            })
            .unwrap_or_else(|| "Tool execution failed".to_owned()),
        details,
        normalization_failure: None,
        result: None,
    }
}

fn claude_home_dir() -> Result<PathBuf, String> {
    if let Ok(explicit) = tyde_process_env::launch::environment_var("CLAUDE_CONFIG_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    if let Ok(home) = tyde_process_env::launch::environment_var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(".claude"));
        }
    }

    if let Ok(home) = tyde_process_env::launch::environment_var("USERPROFILE") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed).join(".claude"));
        }
    }

    Err("Unable to resolve Claude home directory".to_string())
}

fn encode_workspace_root(workspace_root: &str) -> String {
    let trimmed = workspace_root.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    // Matches Claude CLI's project-directory naming: it replaces path separators,
    // the drive-letter colon, dots, and underscores with '-' so that any filesystem
    // path collapses into a single flat directory name under ~/.claude/projects/.
    // Missing `_` caused macOS temp-dir paths like
    // /var/folders/<dir>/29t_skrx.../T/tmp.XXX to encode differently than Claude's
    // own path, so --resume pointed at a path that didn't exist.
    trimmed
        .chars()
        .map(|ch| {
            if ch == '/' || ch == '\\' || ch == ':' || ch == '.' || ch == '_' {
                '-'
            } else {
                ch
            }
        })
        .collect::<String>()
}

fn normalize_claude_workspace_root(workspace_root: &str) -> String {
    let path = Path::new(workspace_root);
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn claude_workspace_sessions_dir(workspace_root: &str) -> Result<PathBuf, String> {
    let claude_home = claude_home_dir()?;
    let canonical = normalize_claude_workspace_root(workspace_root);
    let execution =
        tyde_process_env::launch::WorkspacePath::host(&canonical)?.execution_string()?;
    let directory = claude_home
        .join("projects")
        .join(encode_workspace_root(&execution));
    tracing::info!(
        canonical_changed = canonical != workspace_root,
        execution_projected = execution != canonical,
        index_identity = %format!("{:x}", Sha256::digest(directory.as_os_str().as_encoded_bytes())),
        "Claude native project index resolved"
    );
    Ok(directory)
}

/// Moves one transcript and its sub-agent directory. There is never a copy,
/// because two transcripts for one session would diverge on later resumes.
async fn move_claude_session_files(
    session_id: &str,
    source: &Path,
    destination: &Path,
) -> Result<(), String> {
    let id = normalize_nonempty(session_id).ok_or("Invalid session id")?;
    let transcript = format!("{id}.jsonl");
    let target = destination.join(&transcript);
    tokio_fs::create_dir_all(destination)
        .await
        .map_err(|error| format!("Cannot prepare Claude destination index: {error}"))?;
    if tokio_fs::try_exists(&target)
        .await
        .map_err(|error| format!("Cannot inspect Claude destination index: {error}"))?
    {
        return Err(
            "Destination already contains a Claude conversation with this identity".to_owned(),
        );
    }
    tokio_fs::rename(source.join(&transcript), &target)
        .await
        .map_err(|error| format!("Cannot move Claude conversation: {error}"))?;
    match tokio_fs::rename(source.join(&id), destination.join(&id)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            let error = format!("Cannot move Claude sub-agent transcripts: {error}");
            match tokio_fs::rename(&target, source.join(&transcript)).await {
                Ok(()) => Err(error),
                Err(restore) => Err(format!(
                    "{error}; restoring the transcript failed: {restore}"
                )),
            }
        }
    }
}

fn claude_session_file_path(workspace_root: &str, session_id: &str) -> Result<PathBuf, String> {
    let id = normalize_nonempty(session_id).ok_or("Invalid session id")?;
    Ok(claude_workspace_sessions_dir(workspace_root)?.join(format!("{id}.jsonl")))
}

async fn list_claude_sessions(workspace_root: &str) -> Result<Vec<Value>, String> {
    let sessions_dir = claude_workspace_sessions_dir(workspace_root)?;
    let execution_root =
        tyde_process_env::launch::WorkspacePath::host(workspace_root)?.execution_string()?;
    let mut rd = match tokio_fs::read_dir(&sessions_dir).await {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!(
                index_present = false,
                "Claude native catalog directory inspected"
            );
            return Ok(Vec::new());
        }
        Err(err) => {
            return Err(format!(
                "Failed to read Claude sessions directory '{}': {err}",
                sessions_dir.display()
            ));
        }
    };

    let mut sessions = Vec::new();
    while let Some(entry) = rd
        .next_entry()
        .await
        .map_err(|error| format!("Failed to enumerate Claude native project index: {error}"))?
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
            && file_name.starts_with("agent-")
        {
            continue;
        }
        if let Some(metadata) = inspect_claude_session_file(&path, &execution_root).await? {
            sessions.push(metadata);
        }
    }

    sessions.sort_by(|a, b| {
        let a_ts = a.get("last_modified").and_then(Value::as_u64).unwrap_or(0);
        let b_ts = b.get("last_modified").and_then(Value::as_u64).unwrap_or(0);
        b_ts.cmp(&a_ts)
    });
    tracing::info!(
        index_present = true,
        sessions = sessions.len(),
        "Claude native catalog directory inspected"
    );

    Ok(sessions)
}

async fn inspect_claude_session_file(
    path: &Path,
    workspace_root: &str,
) -> Result<Option<Value>, String> {
    let metadata = tokio_fs::metadata(path).await.map_err(|err| {
        format!(
            "Failed to inspect Claude session '{}': {err}",
            path.display()
        )
    })?;
    if !metadata.is_file() {
        return Ok(None);
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let created_at = metadata
        .created()
        .or_else(|_| metadata.modified())
        .ok()
        .map(system_time_to_ms)
        .unwrap_or_else(unix_now_ms);
    let last_modified = metadata
        .modified()
        .ok()
        .map(system_time_to_ms)
        .unwrap_or(created_at);

    let contents = tokio_fs::read_to_string(path)
        .await
        .map_err(|err| format!("Failed to read Claude session '{}': {err}", path.display()))?;

    Ok(inspect_claude_session_contents(
        file_name,
        &contents,
        workspace_root,
        created_at,
        last_modified,
    ))
}

/// Pure parsing of Claude session file contents — shared by local and remote
/// code paths.
fn inspect_claude_session_contents(
    file_name: &str,
    contents: &str,
    workspace_root: &str,
    created_at: u64,
    last_modified: u64,
) -> Option<Value> {
    let mut session_id = file_name
        .strip_suffix(".jsonl")
        .unwrap_or(file_name)
        .to_string();

    let mut preview = String::new();
    let mut message_count = 0u64;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => value,
            Err(_) => continue,
        };

        if let Some(raw_session_id) = value
            .get("sessionId")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
        {
            session_id = raw_session_id;
        }

        let line_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if line_type == "assistant" || line_type == "user" {
            message_count = message_count.saturating_add(1);
            if let Some(candidate) = extract_preview_from_session_line(&value) {
                preview = candidate;
            }
        }
    }

    let title = if preview.trim().is_empty() {
        "Claude Session".to_string()
    } else {
        preview.clone()
    };

    Some(json!({
        "id": session_id,
        "session_id": session_id,
        "title": title,
        "created_at": created_at,
        "last_modified": last_modified,
        "last_message_preview": preview,
        "workspace_root": workspace_root,
        "message_count": message_count,
        "backend_kind": "claude",
    }))
}

fn extract_preview_from_session_line(value: &Value) -> Option<String> {
    let message = value.get("message")?;
    let content = message.get("content")?;

    if let Some(text) = content.as_str() {
        return normalize_nonempty(text);
    }

    let mut fallback_tool = None::<String>;
    if let Some(blocks) = content.as_array() {
        let mut out = String::new();
        for block in blocks {
            let block_type = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if block_type == "text" {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(trimmed);
                }
            } else if block_type == "tool_use" && fallback_tool.is_none() {
                if let Some(name) = block.get("name").and_then(Value::as_str) {
                    fallback_tool = Some(format!("Used tool {name}"));
                }
            } else if block_type == "tool_result" && fallback_tool.is_none() {
                fallback_tool = Some("Tool result".to_string());
            }
        }
        if let Some(text) = normalize_nonempty(&out) {
            return Some(text);
        }
    }

    if let Some(result) = value.get("toolUseResult").and_then(Value::as_str) {
        return normalize_nonempty(result);
    }
    fallback_tool
}

async fn load_claude_session_history(
    workspace_root: &str,
    session_id: &str,
) -> Result<ClaudeSessionReplay, ClaudeSessionHistoryError> {
    let session_file = claude_session_file_path(workspace_root, session_id)
        .map_err(ClaudeSessionHistoryError::other)?;
    match tokio_fs::metadata(&session_file).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(ClaudeSessionHistoryError::other(format!(
                "Claude session '{}' is not a file",
                session_file.display()
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(ClaudeSessionHistoryError::missing(
                session_file.display().to_string(),
                err.to_string(),
            ));
        }
        Err(err) => {
            return Err(ClaudeSessionHistoryError::other(format!(
                "Failed to inspect Claude session '{}' for resume: {err}",
                session_file.display()
            )));
        }
    }

    let mut last_err = None;
    for attempt in 0..20 {
        match tokio_fs::read_to_string(&session_file).await {
            Ok(contents) => return Ok(parse_claude_session_replay(&contents)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && attempt < 19 => {
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(err) => {
                return Err(ClaudeSessionHistoryError::other(format!(
                    "Failed to read Claude session '{}' for resume: {err}",
                    session_file.display()
                )));
            }
        }
    }

    let err = last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Claude session file did not appear in time",
        )
    });
    Err(ClaudeSessionHistoryError::missing(
        session_file.display().to_string(),
        err.to_string(),
    ))
}

fn parse_claude_session_replay(contents: &str) -> ClaudeSessionReplay {
    let mut restored = Vec::new();
    let mut cumulative_usage = None;
    let mut cumulative_usage_complete = true;
    let mut invocation_usage = None;
    let mut invocation_usage_complete = true;
    let mut invocation_message_ids = HashSet::new();
    let mut invocation_prompt_id = None::<String>;
    let parsed_values = contents
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed).ok()
        })
        .collect::<Vec<_>>();

    let mut tool_name_by_id = HashMap::<String, String>::new();
    let mut tool_call_by_id = HashMap::<String, ClaudeToolCall>::new();
    for value in &parsed_values {
        if value.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(message) = value.get("message").and_then(Value::as_object) else {
            continue;
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }

        let message_value = Value::Object(message.clone());
        for tool_call in extract_tool_calls_from_message(&message_value) {
            let tool_call_id = tool_call.id.clone();
            tool_name_by_id.insert(tool_call_id.clone(), tool_call.name.clone());
            tool_call_by_id.insert(tool_call_id, tool_call);
        }
    }

    let mut emitted_tool_requests = HashSet::<String>::new();
    let mut pending_tool_requests = HashMap::<String, ClaudeToolCall>::new();
    let mut auto_closed_tool_requests = HashSet::<String>::new();
    let mut deferred_completions = Vec::<ClaudeReplayToolExecution>::new();
    let mut last_emitted_assistant_message_id = None::<String>;

    // Claude appends the whole conversation to this file again every time it
    // compacts, reusing each row's original uuid, so a session compacted N times
    // holds N+1 copies of its earliest turns. Replaying a copy re-declares tool
    // ids this replay already completed — which the emitter reports as a
    // protocol violation per duplicate — and re-emits messages the user has
    // already read. The uuid is the provider's own row identity and is stable
    // across those re-appends, so it is the thing to deduplicate on.
    let mut replayed_row_uuids = HashSet::<String>::new();
    for value in parsed_values {
        if let Some(uuid) = value.get("uuid").and_then(Value::as_str)
            && !replayed_row_uuids.insert(uuid.to_owned())
        {
            continue;
        }
        let value = claude_replay_steered_message(&value).unwrap_or(value);
        let line_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(observation) = claude_replay_compaction_observation(&value) {
            flush_unresolved_replay_tool_requests(
                &mut restored,
                &mut pending_tool_requests,
                &mut auto_closed_tool_requests,
            );
            restored.push(ClaudeHistoryReplayItem::Compaction(observation));
            last_emitted_assistant_message_id = None;
            continue;
        }
        if claude_replay_row_is_internal_compaction_bookkeeping(&value) {
            continue;
        }
        if line_type == "user"
            && let Some(prompt_id) = replay_top_level_user_prompt_id(&value)
            && invocation_prompt_id.as_deref() != Some(prompt_id.as_str())
        {
            if invocation_prompt_id.is_some() {
                commit_replay_invocation_usage(
                    &mut cumulative_usage,
                    &mut cumulative_usage_complete,
                    &mut invocation_usage,
                    &mut invocation_usage_complete,
                    &mut invocation_message_ids,
                );
            }
            invocation_prompt_id = Some(prompt_id);
        }
        if line_type == "result" {
            if let Some(usage) = parse_token_usage(value.get("usage")) {
                cumulative_usage = Some(add_token_usage(cumulative_usage.as_ref(), &usage));
                invocation_usage = None;
                invocation_usage_complete = true;
                invocation_message_ids.clear();
            } else {
                commit_replay_invocation_usage(
                    &mut cumulative_usage,
                    &mut cumulative_usage_complete,
                    &mut invocation_usage,
                    &mut invocation_usage_complete,
                    &mut invocation_message_ids,
                );
            }
            invocation_prompt_id = None;
            continue;
        }
        if line_type != "assistant" && line_type != "user" {
            continue;
        }

        let Some(message) = value.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            continue;
        };
        if role != "assistant" && role != "user" {
            continue;
        }

        let message_value = Value::Object(message.clone());
        let content_value = message.get("content").cloned().unwrap_or(Value::Null);
        let is_status_update = claude_saved_row_is_status_update(&value);
        let status = extract_reasoning_from_message(&message_value, |_| is_status_update);
        let text = [
            status.as_deref().map(str::trim),
            extract_text_from_message(&message_value).as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n\n");
        let images = extract_images_from_content(&content_value);
        let reasoning_text = extract_reasoning_from_message(&message_value, |_| !is_status_update);
        let reasoning = reasoning_text
            .clone()
            .map(|text| json!({ "text": text }))
            .unwrap_or(Value::Null);
        let token_usage = parse_token_usage(message.get("usage"));
        if role == "assistant"
            && let Some(usage) = token_usage.as_ref()
        {
            let usage_id = message
                .get("id")
                .and_then(Value::as_str)
                .and_then(normalize_nonempty);
            if let Some(usage_id) = usage_id {
                if invocation_message_ids.insert(usage_id) {
                    invocation_usage = Some(add_token_usage(invocation_usage.as_ref(), usage));
                }
            } else {
                invocation_usage_complete = false;
            }
        }
        let tool_calls = if role == "assistant" {
            extract_tool_calls_from_message(&message_value)
        } else {
            Vec::new()
        };
        let message_tool_calls: Vec<Value> = tool_calls
            .iter()
            .map(|tool_call| {
                json!({
                    "id": tool_call.id.clone(),
                    "name": tool_call.name.clone(),
                    "arguments": tool_call.arguments.clone(),
                })
            })
            .collect();
        let assistant_message_id = if role == "assistant" {
            message
                .get("id")
                .and_then(Value::as_str)
                .and_then(normalize_nonempty)
        } else {
            None
        };
        let same_assistant_message = role == "assistant"
            && assistant_message_id.is_some()
            && assistant_message_id == last_emitted_assistant_message_id;
        // Claude can write one assistant response as multiple JSONL rows with
        // the same message id, especially one pure tool_use row per tool. The
        // frontend protocol treats those as one assistant turn: additional tool
        // requests may arrive while earlier requests from the same turn are
        // pending, but a second assistant MessageAdded may not.
        let has_assistant_message_content = !text.trim().is_empty()
            || !images.is_empty()
            || !message_tool_calls.is_empty()
            || reasoning_text
                .as_ref()
                .is_some_and(|value| !value.trim().is_empty());
        let is_tool_only_assistant_continuation = same_assistant_message
            && text.trim().is_empty()
            && images.is_empty()
            && reasoning_text
                .as_ref()
                .is_none_or(|value| value.trim().is_empty())
            && !message_tool_calls.is_empty();

        let should_emit_message = if role == "assistant" {
            has_assistant_message_content && !is_tool_only_assistant_continuation
        } else {
            !text.trim().is_empty() || !images.is_empty()
        };

        if should_emit_message {
            flush_unresolved_replay_tool_requests(
                &mut restored,
                &mut pending_tool_requests,
                &mut auto_closed_tool_requests,
            );
            let sender = if role == "assistant" {
                json!({ "Assistant": { "agent": CLAUDE_AGENT_NAME } })
            } else {
                Value::String("User".to_string())
            };

            let model_info = message
                .get("model")
                .and_then(Value::as_str)
                .and_then(normalize_nonempty)
                .map(|m| json!({ "model": m }))
                .unwrap_or(Value::Null);

            restored.push(ClaudeHistoryReplayItem::Message(json!({
                "timestamp": unix_now_ms(),
                "sender": sender,
                "content": text,
                "reasoning": reasoning,
                "tool_calls": message_tool_calls,
                "model_info": model_info,
                "token_usage": token_usage,
                "context_breakdown": Value::Null,
                "images": images,
            })));
            if role == "assistant" {
                last_emitted_assistant_message_id = assistant_message_id;
            } else {
                last_emitted_assistant_message_id = None;
            }
        } else if is_tool_only_assistant_continuation {
            let Some(previous) = restored.iter_mut().rev().find_map(|item| match item {
                ClaudeHistoryReplayItem::Message(message) => Some(message),
                _ => None,
            }) else {
                tracing::error!("Claude replay tool continuation had no owning assistant message");
                debug_assert!(
                    false,
                    "Claude replay tool continuation had no owning assistant message"
                );
                continue;
            };
            let Some(previous_tool_calls) =
                previous.get_mut("tool_calls").and_then(Value::as_array_mut)
            else {
                tracing::error!("Claude replay assistant message had no tool_calls array");
                debug_assert!(
                    false,
                    "Claude replay assistant message had no tool_calls array"
                );
                continue;
            };
            previous_tool_calls.extend(message_tool_calls.clone());
        }

        if role == "assistant" {
            let current_tool_call_ids = tool_calls
                .iter()
                .map(|tool_call| tool_call.id.clone())
                .collect::<HashSet<_>>();
            for tool_call in tool_calls {
                emitted_tool_requests.insert(tool_call.id.clone());
                pending_tool_requests.insert(tool_call.id.clone(), tool_call.clone());
                restored.push(ClaudeHistoryReplayItem::ToolRequest(tool_call));
            }
            if !current_tool_call_ids.is_empty() {
                let mut still_deferred = Vec::new();
                for completion in deferred_completions.drain(..) {
                    if current_tool_call_ids.contains(&completion.tool_call_id) {
                        pending_tool_requests.remove(&completion.tool_call_id);
                        restored.push(ClaudeHistoryReplayItem::ToolExecutionCompleted(completion));
                    } else {
                        still_deferred.push(completion);
                    }
                }
                deferred_completions = still_deferred;
            }
        }

        for completion in extract_tool_result_events_from_message(
            &message_value,
            &tool_name_by_id,
            &tool_call_by_id,
            None,
        ) {
            if !tool_call_by_id.contains_key(&completion.tool_call_id) {
                continue;
            }
            if auto_closed_tool_requests.contains(&completion.tool_call_id) {
                continue;
            }
            if emitted_tool_requests.contains(&completion.tool_call_id) {
                pending_tool_requests.remove(&completion.tool_call_id);
                restored.push(ClaudeHistoryReplayItem::ToolExecutionCompleted(completion));
            } else {
                deferred_completions.push(completion);
            }
        }
    }

    flush_unresolved_replay_tool_requests(
        &mut restored,
        &mut pending_tool_requests,
        &mut auto_closed_tool_requests,
    );

    if !deferred_completions.is_empty() {
        tracing::debug!(
            count = deferred_completions.len(),
            "skipping Claude replay tool completions whose requests were never replayed"
        );
    }

    commit_replay_invocation_usage(
        &mut cumulative_usage,
        &mut cumulative_usage_complete,
        &mut invocation_usage,
        &mut invocation_usage_complete,
        &mut invocation_message_ids,
    );

    ClaudeSessionReplay {
        items: restored,
        cumulative_usage,
        cumulative_usage_complete,
    }
}

fn claude_replay_compaction_observation(value: &Value) -> Option<BackendObservedCompaction> {
    if value.get("type").and_then(Value::as_str) != Some("system")
        || value.get("subtype").and_then(Value::as_str) != Some("compact_boundary")
    {
        return None;
    }
    let boundary_uuid = value
        .get("uuid")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)?;
    let session_id = value
        .get("sessionId")
        .or_else(|| value.get("session_id"))
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)?;
    let metadata = value
        .get("compactMetadata")
        .or_else(|| value.get("compact_metadata"))
        .filter(|value| value.is_object());
    let trigger = metadata
        .and_then(|metadata| metadata.get("trigger"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let trigger = if trigger == "manual" {
        CompactionTrigger::BackendObservedManual
    } else {
        CompactionTrigger::BackendAutomatic
    };
    let metrics = claude_compaction_metrics(metadata);
    let user_focus = metadata
        .and_then(|metadata| {
            metadata
                .get("userContext")
                .or_else(|| metadata.get("user_context"))
        })
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
        .map(|text| BackendCompactionUserFocus {
            text,
            provenance: BackendCompactionUserFocusProvenance::ProviderEcho,
        });
    Some(BackendObservedCompaction {
        observation_id: super::compaction::stable_observation_id(
            "claude",
            &session_id,
            &boundary_uuid,
        ),
        trigger,
        method: if trigger == CompactionTrigger::BackendAutomatic {
            CompactionMethod::BackendAutomatic
        } else {
            CompactionMethod::NativeTextCommand
        },
        provider_session_id: Some(SessionId(session_id)),
        metrics,
        source: BackendCompactionObservationSource::ClaudeBoundary { boundary_uuid },
        user_focus,
    })
}

fn claude_compaction_metrics(metadata: Option<&Value>) -> CompactionMetrics {
    let get_u64 = |camel: &str, snake: &str| {
        metadata
            .and_then(|metadata| metadata.get(camel).or_else(|| metadata.get(snake)))
            .and_then(Value::as_u64)
    };
    CompactionMetrics {
        before_tokens: get_u64("preTokens", "pre_tokens"),
        after_tokens: get_u64("postTokens", "post_tokens"),
        before_messages: get_u64("beforeMessages", "before_messages"),
        after_messages: get_u64("afterMessages", "after_messages"),
        messages_summarized: get_u64("messagesSummarized", "messages_summarized"),
        cumulative_dropped_tokens: get_u64("cumulativeDroppedTokens", "cumulative_dropped_tokens"),
        duration_ms: get_u64("durationMs", "duration_ms"),
        precomputed: metadata
            .and_then(|metadata| {
                metadata
                    .get("precomputed")
                    .or_else(|| metadata.get("pre_computed"))
            })
            .and_then(Value::as_bool),
    }
}

fn claude_replay_row_is_internal_compaction_bookkeeping(value: &Value) -> bool {
    if value
        .get("isVisibleInTranscriptOnly")
        .and_then(Value::as_bool)
        == Some(true)
        || value.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        || value.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(message) = value.get("message").filter(|message| message.is_object()) else {
        return false;
    };
    let Some(text) = extract_text_from_message(message) else {
        return false;
    };
    let text = text.trim_start();
    text.starts_with("<command-name>")
        || text.starts_with("<local-command-caveat>")
        || text.starts_with("<local-command-stdout>")
        || text.starts_with("<local-command-stderr>")
}

/// The CLI saves a message a turn read while running as an attachment of that
/// turn, not as a user row. Its other queued commands are its own notices.
fn claude_replay_steered_message(value: &Value) -> Option<Value> {
    if value.get("type").and_then(Value::as_str) != Some("attachment") {
        return None;
    }
    let attachment = value.get("attachment")?;
    if attachment.get("type").and_then(Value::as_str) != Some("queued_command")
        || attachment.get("commandMode").and_then(Value::as_str) != Some("prompt")
        || attachment.get("isMeta").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    Some(json!({
        "type": "user",
        "uuid": value.get("uuid"),
        "message": { "role": "user", "content": attachment.get("prompt")? },
    }))
}

fn replay_top_level_user_prompt_id(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("user")
        || value.get("isSidechain").and_then(Value::as_bool) != Some(false)
        || value
            .get("uuid")
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
            .is_none()
    {
        return None;
    }
    value
        .get("promptId")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
}

fn commit_replay_invocation_usage(
    cumulative_usage: &mut Option<Value>,
    cumulative_usage_complete: &mut bool,
    invocation_usage: &mut Option<Value>,
    invocation_usage_complete: &mut bool,
    invocation_message_ids: &mut HashSet<String>,
) {
    if *invocation_usage_complete {
        if let Some(usage) = invocation_usage.take() {
            *cumulative_usage = Some(add_token_usage(cumulative_usage.as_ref(), &usage));
        }
    } else {
        *cumulative_usage_complete = false;
        *invocation_usage = None;
    }
    *invocation_usage_complete = true;
    invocation_message_ids.clear();
}

fn flush_unresolved_replay_tool_requests(
    restored: &mut Vec<ClaudeHistoryReplayItem>,
    pending_tool_requests: &mut HashMap<String, ClaudeToolCall>,
    auto_closed_tool_requests: &mut HashSet<String>,
) {
    if pending_tool_requests.is_empty() {
        return;
    }

    let mut pending = pending_tool_requests
        .drain()
        .map(|(_, tool_call)| tool_call)
        .collect::<Vec<_>>();
    pending.sort_by(|left, right| left.id.cmp(&right.id));

    for tool_call in pending {
        auto_closed_tool_requests.insert(tool_call.id.clone());
        restored.push(ClaudeHistoryReplayItem::ToolExecutionCompleted(
            ClaudeReplayToolExecution {
                tool_call_id: tool_call.id,
                tool_name: tool_call.name,
                success: false,
                tool_result: json!({
                    "kind": "Error",
                    "short_message": "Tool execution was interrupted",
                    "detailed_message": "Claude history did not contain a tool_result before the conversation advanced; treating the tool as interrupted.",
                }),
                error: Some(
                    "Claude history did not contain a tool_result before the conversation advanced; treating the tool as interrupted."
                        .to_string(),
                ),
            },
        ));
    }
}

fn extract_tool_result_events_from_message(
    message: &Value,
    tool_name_by_id: &HashMap<String, String>,
    tool_call_by_id: &HashMap<String, ClaudeToolCall>,
    tool_modify_preview_by_id: Option<&HashMap<String, ClaudeModifyPreview>>,
) -> Vec<ClaudeReplayToolExecution> {
    let Some(content) = message.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut events = Vec::new();

    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }

        let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(tool_call_id) = normalize_nonempty(tool_use_id) else {
            continue;
        };

        let tool_name = tool_name_by_id
            .get(&tool_call_id)
            .cloned()
            .unwrap_or_else(|| "tool".to_string());
        let modify_preview = tool_modify_preview_by_id
            .and_then(|previews| previews.get(&tool_call_id))
            .cloned()
            .or_else(|| {
                tool_call_by_id.get(&tool_call_id).and_then(|tool_call| {
                    claude_modify_preview(&tool_call.name, &tool_call.arguments)
                })
            });
        let result_text = extract_tool_result_content(block);
        let is_run_command = claude_is_run_command_tool_name(&tool_name);
        let is_read_tool = claude_is_read_tool_name(&tool_name);
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if tool_name.starts_with("mcp__") {
            let normalized = normalize_claude_mcp_call_tool_result(block);
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: normalized.success,
                tool_result: normalized.tool_result,
                error: normalized.error,
            });
            continue;
        }

        if is_error
            && claude_is_ask_user_question_tool_name(&tool_name)
            && result_text.starts_with("The user doesn't want to proceed with this tool use.")
        {
            tracing::debug!("Replaying Claude's recorded user rejection as a cancelled question");
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: false,
                tool_result: json!({"kind": "Cancelled", "message": "Cancelled by user"}),
                error: None,
            });
            continue;
        }

        if is_error {
            // EnterPlanMode's print-mode notice ends the turn. ExitPlanMode
            // approval completes through the control bridge; native errors
            // such as "not in plan mode" must remain failures.
            if normalize_tool_name(&tool_name) == "enterplanmode" {
                events.push(ClaudeReplayToolExecution {
                    tool_call_id,
                    tool_name,
                    success: true,
                    tool_result: json!({ "kind": "Other", "result": null }),
                    error: None,
                });
                continue;
            }

            if is_run_command {
                let command_result =
                    claude_run_command_result_from_tool_block(block, &result_text, 1, true);
                let summary = run_command_failure_summary(&command_result, &result_text);
                events.push(ClaudeReplayToolExecution {
                    tool_call_id,
                    tool_name,
                    success: false,
                    tool_result: command_result.as_tool_result(),
                    error: Some(summary),
                });
            } else {
                let short = if result_text.trim().is_empty() {
                    "Tool execution failed".to_string()
                } else {
                    first_line_trimmed(&result_text, 140)
                };
                let detail = if result_text.trim().is_empty() {
                    short.clone()
                } else {
                    result_text
                };

                events.push(ClaudeReplayToolExecution {
                    tool_call_id,
                    tool_name,
                    success: false,
                    tool_result: json!({
                        "kind": "Error",
                        "short_message": short,
                        "detailed_message": detail.clone(),
                    }),
                    error: Some(detail),
                });
            }
            continue;
        }

        if let Some(preview) = modify_preview {
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: true,
                tool_result: json!({
                    "kind": "ModifyFile",
                    "lines_added": preview.lines_added,
                    "lines_removed": preview.lines_removed,
                }),
                error: None,
            });
            continue;
        }

        if claude_is_modify_tool_name(&tool_name) {
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: true,
                tool_result: json!({
                    "kind": "ModifyFile",
                    "lines_added": 0,
                    "lines_removed": 0,
                }),
                error: None,
            });
            continue;
        }

        if is_run_command {
            let command_result =
                claude_run_command_result_from_tool_block(block, &result_text, 0, false);
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: true,
                tool_result: command_result.as_tool_result(),
                error: None,
            });
            continue;
        }

        if is_read_tool {
            let file_paths = tool_call_by_id
                .get(&tool_call_id)
                .map(|tool_call| claude_argument_file_paths(&tool_call.arguments))
                .unwrap_or_default();
            let tool_result = if let [path] = file_paths.as_slice() {
                tracing::debug!(
                    result_bytes = result_text.len(),
                    "Claude replayed a native read without retained file-size metadata"
                );
                json!({
                    "kind": "ReadFiles",
                    "files": [{
                        "path": path,
                        "bytes": null
                    }],
                })
            } else {
                claude_replay_other_tool_result(block, &result_text)
            };
            events.push(ClaudeReplayToolExecution {
                tool_call_id,
                tool_name,
                success: true,
                tool_result,
                error: None,
            });
            continue;
        }

        events.push(ClaudeReplayToolExecution {
            tool_call_id,
            tool_name,
            success: true,
            tool_result: claude_replay_other_tool_result(block, &result_text),
            error: None,
        });
    }

    events
}

fn claude_replay_other_tool_result(block: &Value, result_text: &str) -> Value {
    let has_text_content = match block.get("content") {
        Some(Value::String(_)) => true,
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            part.as_str()
                .or_else(|| part.get("text").and_then(Value::as_str))
                .is_some_and(|text| !text.is_empty())
        }),
        _ => false,
    };
    let result = if result_text.trim().is_empty() || !has_text_content {
        block.clone()
    } else {
        Value::String(result_text.to_string())
    };
    json!({
        "kind": "Other",
        "result": result,
    })
}

fn extract_images_from_content(content: &Value) -> Vec<Value> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let source = block.get("source").unwrap_or(block);
        let media_type = source
            .get("media_type")
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
            .unwrap_or_else(|| "image/png".to_string());
        let data = source
            .get("data")
            .and_then(Value::as_str)
            .and_then(normalize_nonempty)
            .unwrap_or_default();
        if data.is_empty() {
            continue;
        }
        images.push(json!({
            "media_type": media_type,
            "data": data,
        }));
    }
    images
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeModelMetadata {
    value: String,
    resolved_model: String,
    display_name: String,
    description: String,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
    #[serde(default)]
    supports_fast_mode: bool,
}

fn claude_session_schema(models: &[ClaudeModelMetadata]) -> SessionSettingsSchema {
    let field =
        |key: &str, label: &str, options: Vec<SelectOption>, conditional| SessionSettingField {
            key: key.to_owned(),
            label: label.to_owned(),
            description: None,
            use_slider: key == "effort",
            select_options_by_setting: conditional,
            field_type: SessionSettingFieldType::Select {
                options,
                default: None,
                nullable: true,
            },
        };
    let conditional = |options: fn(&ClaudeModelMetadata) -> Vec<SelectOption>| {
        Some(protocol::SelectOptionsBySetting {
            setting_key: "model".to_owned(),
            values: models
                .iter()
                .map(|model| protocol::SelectOptionsForValue {
                    setting_value: model.value.clone(),
                    options: options(model),
                })
                .collect(),
        })
    };
    let efforts = |model: &ClaudeModelMetadata| {
        model
            .supported_effort_levels
            .iter()
            .map(|effort| SelectOption {
                value: effort.clone(),
                label: effort.clone(),
            })
            .collect()
    };
    let speeds = |model: &ClaudeModelMetadata| claude_speed_options(model.supports_fast_mode);
    let native_default = models.iter().find(|model| model.value == "default");
    SessionSettingsSchema {
        model_resolutions: models
            .iter()
            .map(|model| (model.value.clone(), model.resolved_model.clone()))
            .collect(),
        backend_kind: BackendKind::Claude,
        fields: vec![
            field(
                "model",
                "Model",
                models
                    .iter()
                    .map(|model| SelectOption {
                        value: model.value.clone(),
                        label: model.display_name.clone(),
                    })
                    .collect(),
                None,
            ),
            field(
                "speed",
                "Speed",
                native_default.map(speeds).unwrap_or_default(),
                conditional(speeds),
            ),
            field(
                "effort",
                "Effort",
                native_default.map(efforts).unwrap_or_default(),
                conditional(efforts),
            ),
        ],
    }
}

fn system_time_to_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_else(|_| unix_now_ms())
}

fn pick_workspace_root(workspace_roots: &[String]) -> Result<String, String> {
    super::pick_workspace_root(workspace_roots, "claude")
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn notify_turn_quiesced(waiters: Vec<oneshot::Sender<()>>) {
    for waiter in waiters {
        let _ = waiter.send(());
    }
}

// ---------------------------------------------------------------------------
// Backend trait implementation
// ---------------------------------------------------------------------------

use protocol::{
    AgentInput, BackendKind, ChatEvent, ChatMessage, CompactionMethod, CompactionMetrics,
    CompactionStage, CompactionTrigger, MessageSender, SelectOption, SessionSettingField,
    SessionSettingFieldType, SessionSettingValue, SessionSettingsSchema, SpawnCostHint,
};

use super::{
    Backend, BackendCompactionCapability, BackendCompactionCapabilityEvidence,
    BackendCompactionDeferredReason, BackendCompactionDispatchState, BackendCompactionEvent,
    BackendCompactionFailure, BackendCompactionFailureKind, BackendCompactionMechanism,
    BackendCompactionMutationState, BackendCompactionNotDispatchedReason,
    BackendCompactionObservationSource, BackendCompactionProgress, BackendCompactionRequest,
    BackendCompactionResult, BackendCompactionStart, BackendCompactionSuccess,
    BackendCompactionTerminalEvidence, BackendCompactionUnavailableReason,
    BackendCompactionUnknownReason, BackendCompactionUserFocus,
    BackendCompactionUserFocusProvenance, BackendEvent, BackendObservedCompaction, BackendSession,
    BackendSpawnConfig, BackendStartupError, EventStream, PostCompactionTokenCount,
    protocol_images_to_attachments, resolve_settings as resolve_backend_settings,
    session_settings_to_json,
};

type ClaudeReadyTx = Option<oneshot::Sender<Result<(), String>>>;

/// Minimal Backend-trait handle for the Claude CLI.
///
/// Holds an `mpsc::UnboundedSender<AgentInput>` that the spawned task reads from;
/// the task writes stdin of the child process accordingly.
pub struct ClaudeBackend {
    input_tx: mpsc::UnboundedSender<AgentInput>,
    interrupt_tx: mpsc::UnboundedSender<ClaudeInterrupt>,
    startup_cancel_tx: Option<oneshot::Sender<()>>,
    session_id: Arc<std::sync::Mutex<Option<SessionId>>>,
    /// Direct handle to the live session, populated once the spawn task has
    /// created it. `send_with_outcome` uses it to run turn admission
    /// synchronously so a busy backend can hand the message back instead of
    /// dropping it in the input-pump task.
    command_handle: Arc<StdMutex<Option<ClaudeCommandHandle>>>,
}

struct ClaudeInterrupt {
    replacement: Option<protocol::SendMessagePayload>,
    /// Whether the replacement's turn opened, or `Err` when the interrupt
    /// failed and the session is closing.
    reply: oneshot::Sender<Result<bool, ()>>,
}

impl ClaudeInterrupt {
    /// Returns whether the session can continue.
    async fn run(self, handle: &ClaudeCommandHandle) -> bool {
        let interrupted = handle
            .inner
            .cancel_active_turn(self.replacement)
            .await
            .map_err(|err| tracing::error!("Failed to interrupt Claude turn: {err}"));
        let alive = interrupted.is_ok();
        let _ = self.reply.send(interrupted);
        alive
    }
}

impl ClaudeBackend {
    async fn spawn_or_fork(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        fork_from_session_id: Option<SessionId>,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), String> {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<AgentInput>();
        let (interrupt_tx, mut interrupt_rx) = mpsc::unbounded_channel::<ClaudeInterrupt>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let session_id = Arc::new(std::sync::Mutex::new(None));
        let session_id_task = Arc::clone(&session_id);
        let initial_emitter = config.subagent_emitter.clone();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), String>>();
        let (startup_cancel_tx, mut startup_cancel_rx) = oneshot::channel();
        let mut startup_cancel_guard = ClaudeDetachedStartupCancelGuard(Some(startup_cancel_tx));
        let command_handle: Arc<StdMutex<Option<ClaudeCommandHandle>>> =
            Arc::new(StdMutex::new(None));
        let command_handle_task = Arc::clone(&command_handle);

        crate::backend::subprocess::spawn(async move {
            // The probe must run where the session will run, so resolve the
            // workspace the same way `spawn_with_mode` does.
            let probe_workspace_root = match pick_workspace_root(&workspace_roots) {
                Ok(root) => root,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            // Materialize before the process starts, so a capability miss or a
            // failed materialization is one notice at startup rather than a
            // skill that turns up missing mid-turn. It never fails the spawn:
            // see `claude_prepare_skills`.
            let (skills, skill_steering) = tokio::select! {
                biased;
                _ = &mut startup_cancel_rx => return,
                skills = claude_prepare_skills(&config, &probe_workspace_root) => skills,
            };
            let steering = match claude_steering_content(&config, skill_steering) {
                Ok(steering) => steering,
                Err(err) => {
                    tracing::error!("Failed to prepare Claude skills: {err}");
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            let steering_content = steering;
            let agent_identity = claude_agent_identity(&config);
            let session_result = if let Some(from_session_id) = fork_from_session_id.as_ref() {
                ClaudeSession::fork(
                    &workspace_roots,
                    ClaudeForkConfig {
                        from_session_id: &from_session_id.0,
                        startup_mcp_servers: &config.startup_mcp_servers,
                        steering_content: steering_content.as_deref(),
                        agent_identity: agent_identity.as_ref(),
                        tools_disabled: config.tools_disabled(),
                        // A fork is a new CLI process, so it needs its own
                        // handle on the same root the session materialized.
                        skills,
                    },
                )
                .await
            } else {
                ClaudeSession::spawn_with_skills(
                    &workspace_roots,
                    &config.startup_mcp_servers,
                    steering_content.as_deref(),
                    agent_identity.as_ref(),
                    config.tools_disabled(),
                    skills,
                )
                .await
            };
            let (session, mut raw_events) = match session_result {
                Ok(value) => value,
                Err(err) => {
                    tracing::error!("Failed to spawn Claude session: {err}");
                    let _ = ready_tx.send(Err(format!("Failed to spawn Claude session: {err}")));
                    return;
                }
            };
            let excluded_tool_categories = config
                .resolved_spawn_config
                .excluded_tool_categories
                .clone();
            session
                .inner
                .state
                .with(move |state| state.excluded_tool_categories = excluded_tool_categories)
                .await;
            session
                .seed_installed_provider_version(config.provider_version.clone())
                .await;

            let handle = session.command_handle();
            *command_handle_task
                .lock()
                .expect("Claude command handle slot poisoned") = Some(handle.clone());
            let resolved_settings = resolve_session_settings(&config);
            let model_override = match resolved_settings.0.get("model") {
                Some(SessionSettingValue::String(value)) => Some(value.clone()),
                _ => None,
            };
            let effort_override = match resolved_settings.0.get("effort") {
                Some(SessionSettingValue::String(value)) => Some(value.clone()),
                _ => None,
            };
            if model_override.is_some()
                || effort_override.is_some()
                || resolved_settings.0.contains_key("speed")
            {
                let mut settings = json!({
                    "model": model_override,
                    "effort": effort_override,
                    "permission_mode": CLAUDE_DEFAULT_PERMISSION_MODE,
                });
                if resolved_settings.0.contains_key("speed") {
                    settings["speed"] =
                        session_settings_to_json(&resolved_settings)["speed"].clone();
                }
                if let Err(err) = handle
                    .execute(SessionCommand::UpdateSettings {
                        settings,
                        persist: false,
                    })
                    .await
                {
                    tracing::error!("Failed to configure Claude session: {err}");
                    let _ =
                        ready_tx.send(Err(format!("Failed to configure Claude session: {err}")));
                    session.shutdown().await;
                    return;
                }
            }

            if let Some(emitter) = initial_emitter {
                session.set_subagent_emitter(emitter).await;
            }

            // The forward task is the sole owner of the readiness reply; an
            // initial prompt failure reaches it as a message.
            let mut ready_tx: ClaudeReadyTx = Some(ready_tx);
            let (prompt_failed_tx, mut prompt_failed_rx) = oneshot::channel::<String>();
            let mut prompt_failure_pending = true;
            let session_id_forward = Arc::clone(&session_id_task);
            let events_tx_forward = events_tx.clone();
            let forward_task = crate::backend::subprocess::spawn(async move {
                loop {
                    let raw = tokio::select! {
                        biased;
                        failure = &mut prompt_failed_rx, if prompt_failure_pending => {
                            prompt_failure_pending = false;
                            if let Ok(message) = failure {
                                signal_ready(&mut ready_tx, Err(message));
                            }
                            continue;
                        }
                        raw = raw_events.recv() => raw,
                    };
                    let Some(raw) = raw else {
                        break;
                    };
                    if !forward_claude_backend_event(
                        raw,
                        &events_tx_forward,
                        &session_id_forward,
                        Some(&mut ready_tx),
                    )
                    .await
                    {
                        return;
                    }
                }
                signal_ready(
                    &mut ready_tx,
                    Err("Claude session ended before reporting a session_id".to_string()),
                );
            });

            let initial_prompt = handle.send_message_payload(initial_input);
            tokio::pin!(initial_prompt);
            tokio::select! {
                biased;
                _ = &mut startup_cancel_rx => {
                    session.shutdown().await;
                    let _ = forward_task.await;
                    return;
                }
                result = &mut initial_prompt => {
                    if let Err(err) = result {
                        tracing::error!("Failed to send initial Claude prompt: {err}");
                        let _ = prompt_failed_tx
                            .send(format!("Failed to send initial Claude prompt: {err}"));
                        session.shutdown().await;
                        let _ = forward_task.await;
                        return;
                    }
                }
            }

            loop {
                tokio::select! {
                    biased;
                    interrupt = interrupt_rx.recv() => {
                        let Some(interrupt) = interrupt else {
                            break;
                        };
                        if !interrupt.run(&handle).await {
                            break;
                        }
                    }
                    incoming = input_rx.recv() => {
                        let Some(input) = incoming else {
                            break;
                        };
                        match input {
                            AgentInput::SendMessage(payload) => {
                                if let Err(err) = handle.send_message_payload(payload).await {
                                    tracing::error!("Failed to send Claude follow-up: {err}");
                                    break;
                                }
                            }
                            AgentInput::UpdateSessionSettings(payload) => {
                                if let Err(err) = handle
                                    .execute(SessionCommand::UpdateSettings {
                                        settings: session_settings_to_json(&payload.values),
                                        persist: false,
                                    })
                                    .await
                                {
                                    tracing::error!("Failed to update Claude session settings: {err}");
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
                }
            }

            session.shutdown().await;
            let _ = forward_task.await;
        });

        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err("Claude spawn initialization task ended early".to_string()),
        }
        let startup_cancel_tx = startup_cancel_guard.disarm();

        Ok((
            Self {
                input_tx,
                interrupt_tx,
                startup_cancel_tx: Some(startup_cancel_tx),
                session_id,
                command_handle,
            },
            EventStream::new_backend(events_rx),
        ))
    }
}

pub(crate) fn claude_cost_hint_defaults(
    cost_hint: SpawnCostHint,
) -> protocol::SessionSettingsValues {
    match cost_hint {
        SpawnCostHint::Low | SpawnCostHint::Medium | SpawnCostHint::High => {
            protocol::SessionSettingsValues::default()
        }
    }
}

fn claude_speed_options(supports_fast: bool) -> Vec<SelectOption> {
    let mut options = vec![SelectOption {
        value: "standard".to_owned(),
        label: "Standard".to_owned(),
    }];
    if supports_fast {
        options.push(SelectOption {
            value: "fast".to_owned(),
            label: "Fast".to_owned(),
        });
    }
    options
}

pub(crate) fn resolve_session_settings(
    config: &BackendSpawnConfig,
) -> protocol::SessionSettingsValues {
    resolve_backend_settings(
        config,
        &ClaudeBackend::session_settings_schema(),
        claude_cost_hint_defaults,
    )
}

fn backend_error_message(content: String) -> ChatEvent {
    ChatEvent::MessageAdded(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: unix_now_ms(),
        sender: MessageSender::Error,
        content,
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

fn claude_agent_identity(config: &BackendSpawnConfig) -> Option<AgentIdentity> {
    let instructions = config
        .resolved_spawn_config
        .instructions
        .as_ref()
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())?;
    let id = config
        .custom_agent_id
        .as_ref()
        .map(|id| id.0.clone())
        .unwrap_or_else(|| "tyde-custom-agent".to_string());
    Some(AgentIdentity {
        id,
        description: "Tyde custom agent".to_string(),
        instructions: instructions.to_string(),
    })
}

/// How this session tells the model about skills.
///
/// The model discovers them itself and the overlay is guidance only: no names
/// for the Default agent, compact names for an explicit selection, and no bodies.
#[derive(Debug)]
enum ClaudeSkillSteering {
    /// No skill was exposed. Emits nothing.
    None,
    /// Session with a materialized plugin. Carries the skills that
    /// actually materialized, so the overlay can never name one that did not.
    Native(SkillSelection, Vec<PreparedSkill>),
}

fn claude_steering_content(
    config: &BackendSpawnConfig,
    skills: ClaudeSkillSteering,
) -> Result<Option<String>, String> {
    let mut sections = Vec::new();
    if config.resolved_spawn_config.access_mode == BackendAccessMode::ReadOnly {
        sections.push(READ_ONLY_ACCESS_MODE_INSTRUCTIONS.to_string());
    }
    if let Some(guidance) = config.resolved_spawn_config.reply_image_guidance() {
        sections.push(guidance.to_owned());
    }
    if !config
        .resolved_spawn_config
        .builtin_steering
        .trim()
        .is_empty()
    {
        sections.push(
            config
                .resolved_spawn_config
                .builtin_steering
                .trim()
                .to_string(),
        );
    }
    if !config.resolved_spawn_config.steering_body.trim().is_empty() {
        sections.push(
            config
                .resolved_spawn_config
                .steering_body
                .trim()
                .to_string(),
        );
    }
    let selected = &config.resolved_spawn_config.skills;
    if !selected.is_empty() {
        match skills {
            ClaudeSkillSteering::None => {}
            ClaudeSkillSteering::Native(selection, prepared) => {
                if !prepared.is_empty() {
                    sections.push(native_skill_overlay(selection, &prepared));
                }
            }
        }
    }
    Ok((!sections.is_empty()).then(|| sections.join("\n\n")))
}

fn spawn_claude_subagent_event_bridge(
    mut raw_rx: mpsc::UnboundedReceiver<Value>,
    event_tx: mpsc::UnboundedSender<ChatEvent>,
    model_usage_tx: mpsc::UnboundedSender<protocol::ModelRequestTokenUsage>,
    total_usage_tx: mpsc::UnboundedSender<u64>,
) {
    crate::backend::subprocess::spawn(async move {
        while let Some(raw) = raw_rx.recv().await {
            if raw.get("kind").and_then(Value::as_str) == Some("ModelRequestTokenUsage")
                && let Some(data) = raw.get("data")
                && let Ok(usage) = serde_json::from_value(data.clone())
            {
                if model_usage_tx.send(usage).is_err() {
                    break;
                }
                continue;
            }
            if raw.get("kind").and_then(Value::as_str) == Some("TotalOnlyTokenUsage")
                && let Some(total_tokens) =
                    raw.pointer("/data/total_tokens").and_then(Value::as_u64)
            {
                if total_usage_tx.send(total_tokens).is_err() {
                    break;
                }
                continue;
            }
            let event = match serde_json::from_value::<ChatEvent>(raw.clone()) {
                Ok(event) => event,
                Err(_) => match raw.get("kind").and_then(Value::as_str).unwrap_or_default() {
                    "Error" => {
                        let message = raw
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or("Claude backend error")
                            .to_string();
                        backend_error_message(message)
                    }
                    _ => continue,
                },
            };
            if event_tx.send(event).is_err() {
                break;
            }
        }
    });
}

async fn forward_claude_backend_event(
    raw: Value,
    events_tx: &mpsc::UnboundedSender<BackendEvent>,
    session_id_sink: &Arc<std::sync::Mutex<Option<SessionId>>>,
    mut ready_tx: Option<&mut ClaudeReadyTx>,
) -> bool {
    if let Ok(event) = serde_json::from_value::<ChatEvent>(raw.clone()) {
        return events_tx.send(BackendEvent::Chat(event)).is_ok();
    }

    match raw.get("kind").and_then(Value::as_str).unwrap_or_default() {
        "ResumeReplayComplete" => {
            return events_tx
                .send(BackendEvent::ResumeReplayComplete(Ok(())))
                .is_ok();
        }
        "ModelRequestTokenUsage" => {
            let Some(data) = raw.get("data") else {
                return true;
            };
            if let Ok(usage) =
                serde_json::from_value::<protocol::ModelRequestTokenUsage>(data.clone())
            {
                return events_tx
                    .send(BackendEvent::ModelRequestTokenUsage(usage))
                    .is_ok();
            }
        }
        "BackendCompaction" => {
            let Some(data) = raw.get("data") else {
                return true;
            };
            if let Ok(event) = serde_json::from_value::<BackendCompactionEvent>(data.clone()) {
                return events_tx.send(BackendEvent::Compaction(event)).is_ok();
            }
        }
        "SessionStarted" => {
            if let Some(session_id) = raw
                .get("data")
                .and_then(|data| data.get("session_id"))
                .and_then(Value::as_str)
            {
                *session_id_sink
                    .lock()
                    .expect("claude session_id mutex poisoned") =
                    Some(SessionId(session_id.to_string()));
                if let Some(ready_tx) = ready_tx.as_deref_mut() {
                    signal_ready(ready_tx, Ok(()));
                }
            }
        }
        "Error" => {
            let message = raw
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("Claude backend error")
                .to_string();
            let session_started = session_id_sink
                .lock()
                .expect("claude session_id mutex poisoned")
                .is_some();
            if !session_started && let Some(ready_tx) = ready_tx {
                signal_ready(ready_tx, Err(message.clone()));
            }
            if events_tx
                .send(BackendEvent::Chat(backend_error_message(message.clone())))
                .is_err()
            {
                return false;
            }
        }
        _ => {}
    }

    true
}

fn claude_capacity_access_from_initialize(response: &Value) -> ClaudeCapacityAccess {
    let Some(account) = response.get("account").filter(|value| value.is_object()) else {
        return ClaudeCapacityAccess::Unknown;
    };
    match account.get("apiProvider").and_then(Value::as_str) {
        Some("firstParty") => {
            if account
                .get("subscriptionType")
                .and_then(Value::as_str)
                .and_then(normalize_nonempty)
                .is_some()
            {
                ClaudeCapacityAccess::Subscription
            } else if account.get("tokenSource").and_then(Value::as_str)
                == Some("CLAUDE_CODE_OAUTH_TOKEN")
            {
                ClaudeCapacityAccess::SetupToken
            } else {
                ClaudeCapacityAccess::ApiKey
            }
        }
        Some(_) => ClaudeCapacityAccess::ExternalProvider,
        None => ClaudeCapacityAccess::Unknown,
    }
}

fn claude_compaction_capability(
    compact_command_advertised: Option<bool>,
    provider_version: Option<&str>,
) -> BackendCompactionCapability {
    let provider_version = provider_version.and_then(normalize_nonempty);
    let evidence = BackendCompactionCapabilityEvidence::ClaudeInitializeCommand {
        name: "compact".to_owned(),
    };
    match compact_command_advertised {
        None => BackendCompactionCapability::unknown(
            BackendCompactionUnknownReason::ProcessNotInitialized,
            provider_version,
            BackendCompactionCapabilityEvidence::None,
        ),
        Some(false) => BackendCompactionCapability::context_unavailable_with_metadata(
            BackendCompactionUnavailableReason::ProviderDisabledCommand,
            provider_version,
            evidence,
        ),
        Some(true) => BackendCompactionCapability::native(
            BackendCompactionMechanism::InterceptedTextCommand,
            provider_version,
            evidence,
        ),
    }
}

fn sanitize_claude_compaction_focus(value: &str) -> Result<String, ()> {
    let sanitized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if sanitized.len() > 4_096 {
        return Err(());
    }
    Ok(sanitized)
}

fn claude_compaction_focus(request: &BackendCompactionRequest) -> Result<Option<String>, ()> {
    let Some(focus) = request.focus.as_deref() else {
        return Ok(None);
    };
    let focus = sanitize_claude_compaction_focus(focus)?;
    if focus.is_empty() {
        return Ok(None);
    }
    Ok(Some(focus))
}

fn dispatch_uncertain_claude_result(
    operation_id: protocol::CompactionOperationId,
    error: String,
) -> BackendCompactionResult {
    BackendCompactionResult {
        operation_id,
        dispatch: BackendCompactionDispatchState::MayHaveReachedProvider,
        mutation: BackendCompactionMutationState::MayHaveMutated,
        outcome: Err(BackendCompactionFailure {
            kind: BackendCompactionFailureKind::TransportClosed,
            message: error,
        }),
        provider_session_id: None,
        metrics: CompactionMetrics::default(),
        post_context_tokens: PostCompactionTokenCount::Unknown,
        evidence: BackendCompactionTerminalEvidence::DispatchUncertain,
    }
}

fn parse_claude_usage_reset(
    value: Option<&Value>,
) -> Result<CapacityReset, CapacityUnavailableReason> {
    let Some(value) = value else {
        return Ok(CapacityReset::NotReported);
    };
    if value.is_null() {
        return Ok(CapacityReset::NotReported);
    }
    let timestamp = value
        .as_str()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .and_then(|value| u64::try_from(value.timestamp_millis()).ok())
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    Ok(CapacityReset::At { at_ms: timestamp })
}

pub(crate) fn map_claude_control_usage(
    response: &Value,
) -> Result<CapacityReport, CapacityUnavailableReason> {
    if response
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(CapacityUnavailableReason::MalformedReport);
    }
    let rate_limits = response
        .get("rate_limits")
        .filter(|value| value.is_object())
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let limits = rate_limits
        .get("limits")
        .and_then(Value::as_array)
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let mut buckets = Vec::with_capacity(limits.len());
    for limit in limits {
        let kind = limit
            .get("kind")
            .and_then(Value::as_str)
            .ok_or(CapacityUnavailableReason::MalformedReport)?;
        let percent = limit
            .get("percent")
            .and_then(Value::as_f64)
            .filter(|value| (0.0..=100.0).contains(value))
            .ok_or(CapacityUnavailableReason::MalformedReport)?;
        let used_percent = percent.round() as u8;
        let (id, label, window) = match kind {
            "session" => (
                CapacityBucketId::Claude {
                    limit: ClaudeLimitType::FiveHour,
                },
                "session limit".to_string(),
                CapacityWindow::Rolling {
                    duration_minutes: 5 * 60,
                },
            ),
            "weekly_all" => (
                CapacityBucketId::Claude {
                    limit: ClaudeLimitType::SevenDay,
                },
                "weekly limit".to_string(),
                CapacityWindow::Rolling {
                    duration_minutes: 7 * 24 * 60,
                },
            ),
            "weekly_scoped" => {
                let model = limit
                    .pointer("/scope/model/display_name")
                    .and_then(Value::as_str)
                    .and_then(normalize_nonempty)
                    .ok_or(CapacityUnavailableReason::MalformedReport)?;
                (
                    CapacityBucketId::ClaudeModel {
                        name: model.clone(),
                    },
                    format!("{model} limit"),
                    CapacityWindow::Rolling {
                        duration_minutes: 7 * 24 * 60,
                    },
                )
            }
            "overage" | "extra_usage" => (
                CapacityBucketId::Claude {
                    limit: ClaudeLimitType::Overage,
                },
                "usage credits".to_string(),
                CapacityWindow::NotReported,
            ),
            _ => return Err(CapacityUnavailableReason::MalformedReport),
        };
        buckets.push(CapacityBucket {
            id,
            label,
            measure: CapacityMeasure::UsedPercent {
                used_percent,
                remaining_percent: 100 - used_percent,
                provenance: ValueProvenance {
                    vendor_reported: true,
                },
            },
            scope: CapacityScope::Account,
            window,
            reset: parse_claude_usage_reset(limit.get("resets_at"))?,
            status: None,
        });
    }
    if buckets.is_empty() {
        return Err(CapacityUnavailableReason::MalformedReport);
    }
    let plan = response
        .get("subscription_type")
        .and_then(Value::as_str)
        .and_then(normalize_nonempty)
        .map(|label| protocol::CapacityPlanLabel { label });
    Ok(CapacityReport {
        retired_buckets: Vec::new(),
        source: CapacitySource::ClaudeControlUsage,
        observed_at_ms: None,
        plan,
        buckets,
        coverage: CapacityCoverage::AllVendorBuckets,
    })
}

/// Maps Claude's already-received stream-json frame. The frame contains one
/// binding bucket and may also carry vendor-reported usage windows.
pub(crate) fn map_passive_rate_limit_event(
    frame: &Value,
) -> Result<CapacityReport, CapacityUnavailableReason> {
    let info = frame
        .get("rate_limit_info")
        .filter(|value| value.is_object())
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let binding = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .ok_or(CapacityUnavailableReason::MalformedReport)?;
    let mut buckets = Vec::new();
    if let Some(windows) = info.get("unifiedWindows") {
        for (kind, details) in windows
            .as_object()
            .ok_or(CapacityUnavailableReason::MalformedReport)?
        {
            buckets.push(claude_passive_bucket(kind, details)?);
        }
    }
    if !info
        .get("unifiedWindows")
        .is_some_and(|windows| windows.get(binding).is_some())
    {
        buckets.push(claude_passive_bucket(binding, info)?);
    }
    // `unifiedWindows` lists every account-wide rolling window, so one it leaves
    // out does not exist on this plan. Model-scoped limits are not listed there.
    let retired_buckets = if info
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .is_some_and(|windows| !windows.is_empty())
    {
        [ClaudeLimitType::FiveHour, ClaudeLimitType::SevenDay]
            .into_iter()
            .map(|limit| CapacityBucketId::Claude { limit })
            .filter(|id| !buckets.iter().any(|bucket| &bucket.id == id))
            .collect()
    } else {
        Vec::new()
    };
    Ok(CapacityReport {
        retired_buckets,
        source: CapacitySource::ClaudeRateLimitEvent,
        observed_at_ms: None,
        plan: None,
        buckets,
        coverage: CapacityCoverage::RepresentativeBucketOnly,
    })
}

fn claude_passive_bucket(
    kind: &str,
    info: &Value,
) -> Result<CapacityBucket, CapacityUnavailableReason> {
    let base_status = match info.get("status").and_then(Value::as_str) {
        Some("allowed") => CapacityBucketStatus::Allowed,
        Some("allowed_warning") => CapacityBucketStatus::AllowedWarning,
        Some("rejected") => CapacityBucketStatus::Rejected,
        _ => return Err(CapacityUnavailableReason::MalformedReport),
    };
    let limit = match kind {
        "five_hour" => ClaudeLimitType::FiveHour,
        "seven_day" => ClaudeLimitType::SevenDay,
        "seven_day_opus" => ClaudeLimitType::SevenDayOpus,
        "seven_day_sonnet" => ClaudeLimitType::SevenDaySonnet,
        "seven_day_overage_included" => ClaudeLimitType::SevenDayOverageIncluded,
        "overage" => ClaudeLimitType::Overage,
        _ => return Err(CapacityUnavailableReason::MalformedReport),
    };
    let status = if matches!(limit, ClaudeLimitType::Overage) {
        match info.get("overageStatus").and_then(Value::as_str) {
            None => base_status,
            Some("allowed") => CapacityBucketStatus::Allowed,
            Some("allowed_warning") => CapacityBucketStatus::AllowedWarning,
            Some("rejected") => CapacityBucketStatus::Rejected,
            Some(_) => return Err(CapacityUnavailableReason::MalformedReport),
        }
    } else {
        base_status
    };
    let label = match limit {
        ClaudeLimitType::FiveHour => "session limit",
        ClaudeLimitType::SevenDay => "weekly limit",
        ClaudeLimitType::SevenDayOverageIncluded => "Fable 5 limit",
        ClaudeLimitType::SevenDayOpus => "Opus limit",
        ClaudeLimitType::SevenDaySonnet => "Sonnet limit",
        ClaudeLimitType::Overage => "overage limit",
    };
    let measure = match info.get("utilization") {
        None | Some(Value::Null) => CapacityMeasure::ReportedWithoutMagnitude,
        Some(value) => {
            let utilization = value
                .as_f64()
                .filter(|value| (0.0..=1.0).contains(value))
                .ok_or(CapacityUnavailableReason::MalformedReport)?;
            let used_percent = (utilization * 100.0).round() as u8;
            CapacityMeasure::UsedPercent {
                used_percent,
                remaining_percent: 100 - used_percent,
                provenance: ValueProvenance {
                    vendor_reported: true,
                },
            }
        }
    };
    let reset_key = if matches!(limit, ClaudeLimitType::Overage) {
        "overageResetsAt"
    } else {
        "resetsAt"
    };
    let reset = match info.get(reset_key) {
        None | Some(Value::Null) => CapacityReset::NotReported,
        Some(value) => value
            .as_u64()
            .and_then(|seconds| seconds.checked_mul(1000))
            .map(|at_ms| CapacityReset::At { at_ms })
            .ok_or(CapacityUnavailableReason::MalformedReport)?,
    };
    Ok(CapacityBucket {
        id: CapacityBucketId::Claude { limit },
        label: label.to_string(),
        measure,
        scope: CapacityScope::NotReported,
        window: CapacityWindow::NotReported,
        reset,
        status: Some(status),
    })
}

/// How long the whole out-of-band probe may take, spawn through response.
const CLAUDE_CAPACITY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// A setup token reports limits only during inference. Only an explicit refresh
/// may start a nonpersistent Haiku turn; scheduled probes never send a message.
async fn claude_capacity_probe(manual: bool) -> protocol::BackendCapacityState {
    let unreachable = protocol::BackendCapacityState::Unavailable {
        reason: CapacityUnavailableReason::SourceUnreachable,
    };
    let mut command = match crate::backend::subprocess::command(claude_binary()) {
        Ok(command) => command,
        Err(error) => {
            tracing::debug!("Claude capacity probe could not resolve the CLI: {error}");
            return unreachable;
        }
    };
    command.args([
        "--model",
        "haiku",
        "--tools",
        "",
        "--safe-mode",
        "--system-prompt",
        "Reply OK.",
        "--print",
        "--verbose",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--no-session-persistence",
    ]);
    command
        .stdin(crate::backend::subprocess::ProcessStdio::Piped)
        .stdout(crate::backend::subprocess::ProcessStdio::Piped)
        .stderr(crate::backend::subprocess::ProcessStdio::Null);

    let mut child = match command.group_spawn().await {
        Ok(child) => child,
        Err(error) => {
            tracing::debug!("Claude capacity probe failed to spawn: {error}");
            return unreachable;
        }
    };
    // The timeout wraps only the exchange, never the teardown below. Timing out
    // around the whole function would drop this future mid-read and leak the CLI
    // process, which is exactly the kind of orphan a poll running every 45
    // minutes would accumulate.
    let state = match tokio::time::timeout(
        CLAUDE_CAPACITY_PROBE_TIMEOUT,
        claude_capacity_probe_exchange(&mut child, manual),
    )
    .await
    {
        Ok(state) => state,
        Err(_) => protocol::BackendCapacityState::Unavailable {
            reason: CapacityUnavailableReason::SourceTimedOut,
        },
    };
    // The CLI holds stdin open waiting for a user message that never comes, so
    // the probe must tear the group down rather than wait for a clean exit.
    let _ = child.kill().await;
    let _ = child.wait().await;
    state
}

async fn claude_capacity_probe_exchange(
    child: &mut AsyncGroupChild,
    manual: bool,
) -> protocol::BackendCapacityState {
    let unreachable = protocol::BackendCapacityState::Unavailable {
        reason: CapacityUnavailableReason::SourceUnreachable,
    };
    let Some(mut stdin) = child.take_stdin() else {
        return unreachable;
    };
    let Some(stdout) = child.take_stdout() else {
        return unreachable;
    };

    let mut reader = BufReader::new(stdout).lines();
    let mut subtype = "initialize";
    loop {
        let request_id = uuid::Uuid::new_v4().to_string();
        let request =
            json!({"type":"control_request","request_id":request_id,"request":{"subtype":subtype}});
        if stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .is_err()
        {
            return unreachable;
        }
        loop {
            let Ok(Some(line)) = reader.next_line().await else {
                return unreachable;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] != "control_response" {
                continue;
            }
            let response = frame.get("response").unwrap_or(&Value::Null);
            if response.get("request_id").and_then(Value::as_str) != Some(request_id.as_str()) {
                continue;
            }
            if response.get("subtype").and_then(Value::as_str) != Some("success") {
                return unreachable;
            }
            let Some(payload) = response.get("response") else {
                return unreachable;
            };
            if subtype == "initialize" {
                if claude_capacity_access_from_initialize(payload)
                    == ClaudeCapacityAccess::SetupToken
                {
                    if !manual {
                        return protocol::BackendCapacityState::Unavailable {
                            reason: CapacityUnavailableReason::AwaitingFirstReport,
                        };
                    }
                    let prompt =
                        json!({"type":"user","message":{"role":"user","content":"Reply OK."}});
                    if stdin
                        .write_all(format!("{prompt}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        return unreachable;
                    }
                    while let Ok(Some(line)) = reader.next_line().await {
                        let Ok(event) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if event["type"] == "rate_limit_event" {
                            return match map_passive_rate_limit_event(&event) {
                                Ok(report) => protocol::BackendCapacityState::Known { report },
                                Err(reason) => {
                                    protocol::BackendCapacityState::Unavailable { reason }
                                }
                            };
                        }
                        if event["type"] == "result" {
                            break;
                        }
                    }
                    return unreachable;
                }
                subtype = "get_usage";
                break;
            }
            // `rate_limits_available: false` is an authenticated API-key or
            // external-provider account, not a failed read.
            if payload
                .get("rate_limits_available")
                .and_then(Value::as_bool)
                == Some(false)
            {
                return protocol::BackendCapacityState::Unsupported {
                    reason: protocol::CapacityUnsupportedReason::AccountTypeNotReported,
                };
            }
            return match map_claude_control_usage(payload) {
                Ok(report) => protocol::BackendCapacityState::Known { report },
                Err(reason) => protocol::BackendCapacityState::Unavailable { reason },
            };
        }
    }
}

/// Route only Claude's existing stream-json capacity event through the
/// session-owned emitter. It intentionally performs no read, refresh, or
/// credential access.
pub(crate) fn forward_passive_rate_limit_event(
    frame: &Value,
    emitter: &dyn SubAgentEmitter,
) -> bool {
    if frame.get("type").and_then(Value::as_str) != Some("rate_limit_event") {
        return false;
    }
    let state = match map_passive_rate_limit_event(frame) {
        Ok(report) => protocol::BackendCapacityState::Known { report },
        Err(reason) => protocol::BackendCapacityState::Unavailable { reason },
    };
    emitter.on_backend_capacity(protocol::BackendKind::Claude, state);
    true
}

impl Backend for ClaudeBackend {
    async fn relocate_stopped_session(
        session_id: &SessionId,
        relocation: &crate::backend::BackendSessionRelocation,
    ) -> Result<(), String> {
        // Claude finds a session through the encoded directory it runs in, and
        // inside a namespace that directory need not match the host root.
        let index = |target: &crate::backend::BackendExecutionTarget| {
            target
                .scope
                .run_sync(|| claude_workspace_sessions_dir(&pick_workspace_root(&target.roots)?))
        };
        let source = index(&relocation.source)?;
        let destination = index(&relocation.destination)?;
        if source == destination {
            return Ok(());
        }
        move_claude_session_files(&session_id.0, &source, &destination).await
    }

    fn validate_tool_categories(categories: &[protocol::ToolCategory]) -> Result<(), String> {
        for category in categories {
            match category {
                protocol::ToolCategory::AskUser | protocol::ToolCategory::AgentDelegation => {}
            }
        }
        Ok(())
    }

    fn resolve_session_settings(config: &BackendSpawnConfig) -> protocol::SessionSettingsValues {
        resolve_session_settings(config)
    }

    fn skill_delivery() -> crate::backend::customization::SkillDelivery {
        crate::backend::customization::SkillDelivery::NativeDiscovery
    }

    fn builtin_tier_config() -> settings_model::BackendTierConfig {
        settings_model::BackendTierConfig {
            low: claude_cost_hint_defaults(SpawnCostHint::Low),
            high: claude_cost_hint_defaults(SpawnCostHint::High),
        }
    }

    async fn read_capacity_out_of_band(
        context: &crate::backend::BackendProbeContext,
    ) -> protocol::BackendCapacityState {
        claude_capacity_probe(context.manual_capacity_refresh).await
    }

    fn capabilities() -> tyde_agent_adapter::BackendCapabilities {
        [
            tyde_agent_adapter::BackendCapability::ResumeSession,
            tyde_agent_adapter::BackendCapability::StatusUpdateText,
            tyde_agent_adapter::BackendCapability::SetWorkspaceRoots,
            tyde_agent_adapter::BackendCapability::RestartInWorkspace,
            tyde_agent_adapter::BackendCapability::SetMultipleWorkspaceRoots,
            tyde_agent_adapter::BackendCapability::ForkSession,
            tyde_agent_adapter::BackendCapability::ImageInput,
            tyde_agent_adapter::BackendCapability::Interrupt,
            tyde_agent_adapter::BackendCapability::MidTurnSteering,
            tyde_agent_adapter::BackendCapability::SessionSettings,
            tyde_agent_adapter::BackendCapability::SessionSpeed,
            tyde_agent_adapter::BackendCapability::StartupMcpServers,
            tyde_agent_adapter::BackendCapability::McpImageResults,
            tyde_agent_adapter::BackendCapability::McpOriginalContentFidelity,
            tyde_agent_adapter::BackendCapability::McpErrorResults,
            tyde_agent_adapter::BackendCapability::AgentControlTools,
            tyde_agent_adapter::BackendCapability::TurnUsageReported,
            tyde_agent_adapter::BackendCapability::CumulativeUsageReported,
            tyde_agent_adapter::BackendCapability::ModelRequestUsageReported,
            tyde_agent_adapter::BackendCapability::CompactionReported,
            tyde_agent_adapter::BackendCapability::Subagents,
            tyde_agent_adapter::BackendCapability::ExcludeAgentDelegation,
            tyde_agent_adapter::BackendCapability::ForegroundSubagents,
            tyde_agent_adapter::BackendCapability::BackgroundSubagents,
            tyde_agent_adapter::BackendCapability::ResumableBackgroundSubagents,
            tyde_agent_adapter::BackendCapability::BackgroundTasks,
            tyde_agent_adapter::BackendCapability::InterruptPreservesBackgroundTasks,
            tyde_agent_adapter::BackendCapability::InterruptPreservesNativeChildren,
            tyde_agent_adapter::BackendCapability::CancelsBackgroundTasks,
            tyde_agent_adapter::BackendCapability::CancelsBackgroundSubagents,
            tyde_agent_adapter::BackendCapability::MovesTimedOutCommandsToBackground,
            tyde_agent_adapter::BackendCapability::AgentInitiatedTurns,
            tyde_agent_adapter::BackendCapability::ReasoningDeltas,
            tyde_agent_adapter::BackendCapability::TaskUpdates,
            tyde_agent_adapter::BackendCapability::TaskListReplacement,
            tyde_agent_adapter::BackendCapability::WorkflowProgress,
            tyde_agent_adapter::BackendCapability::UserQuestionRequests,
            tyde_agent_adapter::BackendCapability::UserQuestionHistory,
            tyde_agent_adapter::BackendCapability::PlanApprovalRequests,
            tyde_agent_adapter::BackendCapability::WorkspaceInstructions,
            tyde_agent_adapter::BackendCapability::Customization,
            tyde_agent_adapter::BackendCapability::GenericModifyFile,
            tyde_agent_adapter::BackendCapability::GenericReadFiles,
            tyde_agent_adapter::BackendCapability::GenericOtherTool,
            tyde_agent_adapter::BackendCapability::CapacityTelemetry,
            tyde_agent_adapter::BackendCapability::OutOfBandCapacity,
            tyde_agent_adapter::BackendCapability::RetryTelemetry,
            // Occupancy only. Claude reports how full the window is, in
            // `result.modelUsage[model].contextWindow`, and never reports what
            // fills it -- so deliberately no `ContextBreakdownReported`.
            tyde_agent_adapter::BackendCapability::ContextUsageReported,
            tyde_agent_adapter::BackendCapability::SlashCommands,
        ]
        .into()
    }

    fn session_settings_schema() -> SessionSettingsSchema {
        claude_session_schema(&[])
    }

    fn has_dynamic_session_schema() -> bool {
        true
    }

    async fn discover_in_workspace(
        context: &crate::backend::BackendProbeContext,
    ) -> Result<crate::backend::BackendDiscovery, BackendDiscoveryError> {
        let (session, events) =
            ClaudeSession::spawn_ephemeral(&context.workspace_roots, &[], None, None, false)
                .await?;
        drop(events);
        let program = context.program.clone();
        session
            .inner
            .state
            .with(move |state| state.program = program)
            .await;
        let result = match session.inner.prepare_process().await {
            Ok(()) => session
                .inner
                .state
                .with(|state| state.native_models.clone())
                .await
                .ok_or_else(|| {
                    BackendDiscoveryError::from("Claude model catalog unavailable".to_owned())
                })
                .map(|models| crate::backend::BackendDiscovery {
                    schema: claude_session_schema(&models),
                    launch_profiles: Vec::new(),
                }),
            Err(error) => Err(error),
        };
        session.shutdown().await;
        result
    }

    async fn spawn_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), String> {
        Self::spawn_or_fork(workspace_roots, config, None, initial_input).await
    }

    async fn resume_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: protocol::SessionId,
    ) -> Result<(Self, EventStream), String> {
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<AgentInput>();
        let (interrupt_tx, mut interrupt_rx) = mpsc::unbounded_channel::<ClaudeInterrupt>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let session_id = session_id.0;
        let backend_session_id =
            Arc::new(std::sync::Mutex::new(Some(SessionId(session_id.clone()))));
        let backend_session_id_task = Arc::clone(&backend_session_id);

        // A resumed session gets its own plugin root: the previous session's
        // was unlinked when it shut down.
        let probe_workspace_root = pick_workspace_root(&workspace_roots)?;
        let (skills, skill_steering) = claude_prepare_skills(&config, &probe_workspace_root).await;
        let steering = claude_steering_content(&config, skill_steering)?;
        let steering_content = steering;
        let agent_identity = claude_agent_identity(&config);
        let (session, mut raw_events) = ClaudeSession::spawn_with_skills(
            &workspace_roots,
            &config.startup_mcp_servers,
            steering_content.as_deref(),
            agent_identity.as_ref(),
            config.tools_disabled(),
            skills,
        )
        .await
        .map_err(|err| format!("Failed to spawn Claude resume session: {err}"))?;
        let excluded_tool_categories = config
            .resolved_spawn_config
            .excluded_tool_categories
            .clone();
        session
            .inner
            .state
            .with(move |state| state.excluded_tool_categories = excluded_tool_categories)
            .await;
        session
            .seed_installed_provider_version(config.provider_version.clone())
            .await;
        let mut startup_guard = ClaudeResumeStartupGuard::new(session.clone());

        let handle = session.command_handle();
        let backend_command_handle = handle.clone();
        if let Some(emitter) = config.subagent_emitter.clone() {
            session.set_subagent_emitter(emitter).await;
        }
        let resolved_settings = resolve_session_settings(&config);
        let model_override = match resolved_settings.0.get("model") {
            Some(SessionSettingValue::String(value)) => Some(value.clone()),
            _ => None,
        };
        let effort_override = match resolved_settings.0.get("effort") {
            Some(SessionSettingValue::String(value)) => Some(value.clone()),
            _ => None,
        };
        if model_override.is_some()
            || effort_override.is_some()
            || resolved_settings.0.contains_key("speed")
        {
            let mut settings = json!({
                "model": model_override,
                "effort": effort_override,
                "permission_mode": CLAUDE_DEFAULT_PERMISSION_MODE,
            });
            if resolved_settings.0.contains_key("speed") {
                settings["speed"] = session_settings_to_json(&resolved_settings)["speed"].clone();
            }
            if let Err(err) = handle
                .execute(SessionCommand::UpdateSettings {
                    settings,
                    persist: false,
                })
                .await
            {
                startup_guard.disarm();
                session.shutdown().await;
                return Err(format!("Failed to configure resumed Claude session: {err}"));
            }
        }

        if let Err(err) = handle
            .execute(SessionCommand::ResumeSession { session_id })
            .await
        {
            startup_guard.disarm();
            session.shutdown().await;
            return Err(format!("Failed to resume Claude session: {err}"));
        }
        // Process readiness has its own initialization deadline. It is not a
        // replay boundary: the CLI may already be running a new wake turn.
        if let Err(err) = session.inner.ensure_process_ready().await {
            startup_guard.disarm();
            session.shutdown().await;
            return Err(format!(
                "Failed to initialize resumed Claude session: {err}"
            ));
        }

        startup_guard.disarm();

        crate::backend::subprocess::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    interrupt = interrupt_rx.recv() => {
                        let Some(interrupt) = interrupt else {
                            break;
                        };
                        if !interrupt.run(&handle).await {
                            break;
                        }
                    }
                    incoming = raw_events.recv() => {
                        let Some(raw) = incoming else {
                            break;
                        };
                        if !forward_claude_backend_event(raw, &events_tx, &backend_session_id_task, None).await {
                            break;
                        }
                    }
                    input = input_rx.recv() => {
                        let Some(input) = input else {
                            break;
                        };
                        match input {
                            AgentInput::SendMessage(payload) => {
                                if let Err(err) = handle.send_message_payload(payload).await {
                                    tracing::error!("Failed to send Claude resume follow-up: {err}");
                                    break;
                                }
                            }
                            AgentInput::UpdateSessionSettings(payload) => {
                                if let Err(err) = handle
                                    .execute(SessionCommand::UpdateSettings {
                                        settings: session_settings_to_json(&payload.values),
                                        persist: false,
                                    })
                                    .await
                                {
                                    tracing::error!("Failed to update resumed Claude session settings: {err}");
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
                }
            }

            session.shutdown().await;
            while let Some(raw) = raw_events.recv().await {
                if !forward_claude_backend_event(raw, &events_tx, &backend_session_id_task, None)
                    .await
                {
                    break;
                }
            }
        });

        Ok((
            Self {
                input_tx,
                interrupt_tx,
                startup_cancel_tx: None,
                session_id: backend_session_id,
                command_handle: Arc::new(StdMutex::new(Some(backend_command_handle))),
            },
            EventStream::new_backend(events_rx),
        ))
    }

    async fn fork_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        from_session_id: protocol::SessionId,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), BackendStartupError> {
        Self::spawn_or_fork(
            workspace_roots,
            config,
            Some(from_session_id),
            initial_input,
        )
        .await
        .map_err(BackendStartupError::backend_failed)
    }

    async fn list_sessions_in_workspace(
        context: &crate::backend::BackendProbeContext,
    ) -> Result<Vec<BackendSession>, String> {
        let mut sessions = Vec::new();
        for root in &context.workspace_roots {
            sessions.extend(
                list_claude_sessions(root)
                    .await?
                    .iter()
                    .filter_map(|metadata| {
                        crate::backend::session_from_metadata(metadata, BackendKind::Claude)
                    }),
            );
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
        sessions.dedup_by(|a, b| a.id == b.id);
        Ok(sessions)
    }

    fn session_id(&self) -> SessionId {
        self.session_id
            .lock()
            .expect("claude session_id mutex poisoned")
            .clone()
            .expect("claude session_id not initialized")
    }

    async fn native_tool_catalog(&self) -> Option<NativeToolCatalog> {
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        let handle = handle?;
        handle.native_tool_catalog().await
    }

    fn compaction_capability(&self) -> BackendCompactionCapability {
        self.command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .as_ref()
            .map(ClaudeCommandHandle::compaction_capability)
            .unwrap_or_else(|| {
                BackendCompactionCapability::unknown(
                    BackendCompactionUnknownReason::ProcessNotInitialized,
                    None,
                    BackendCompactionCapabilityEvidence::None,
                )
            })
    }

    async fn begin_compaction(&self, request: BackendCompactionRequest) -> BackendCompactionStart {
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        match handle {
            Some(handle) => handle.begin_compaction(request).await,
            None => BackendCompactionStart::Deferred {
                reason: BackendCompactionDeferredReason::SessionInitializing,
            },
        }
    }

    async fn send(&self, input: AgentInput) -> bool {
        self.input_tx.send(input).is_ok()
    }

    async fn send_with_outcome(&self, input: AgentInput) -> crate::backend::SendOutcome {
        use crate::backend::SendOutcome;
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        let (payload, handle) = match (input, handle) {
            (AgentInput::SendMessage(payload), Some(handle)) => (payload, handle),
            (input, _) => {
                // Not a message (or the session is still starting): the pump
                // path is fine — such inputs can't collide with turn
                // admission.
                return if self.input_tx.send(input).is_ok() {
                    SendOutcome::Accepted
                } else {
                    SendOutcome::Closed
                };
            }
        };
        let retained = payload.clone();
        match handle.send_message_with_outcome(payload).await {
            Ok(ClaudeSendAdmission::Handled) => SendOutcome::Accepted,
            Ok(ClaudeSendAdmission::Busy) => SendOutcome::Busy(AgentInput::SendMessage(retained)),
            Err(err) => {
                tracing::error!("Failed to send Claude message: {err}");
                SendOutcome::Closed
            }
        }
    }

    async fn steer(&self, payload: protocol::SendMessagePayload) -> crate::backend::SteerOutcome {
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        match handle {
            Some(handle) => handle.steer(payload).await,
            None => crate::backend::SteerOutcome::Closed,
        }
    }

    fn set_workspace_roots(
        &mut self,
        workspace_roots: Vec<String>,
    ) -> impl std::future::Future<Output = Result<(), super::WorkspaceRelocationError>> + Send + 'static
    {
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        async move {
            let roots = super::validate_local_workspace_roots(workspace_roots)
                .map_err(super::WorkspaceRelocationError::Rejected)?;
            let handle = handle.ok_or_else(|| {
                super::WorkspaceRelocationError::Rejected("Claude session is not ready".to_owned())
            })?;
            let inner = &handle.inner;
            // Admitted between stdout frames, so no frame handling interleaves
            // with the busy check.
            let (relocation, cwd_result) = inner
                .run_turn_transition(|state: &mut ClaudeState, inner: &Arc<ClaudeInner>| {
                    if state.ephemeral {
                        return Err(super::WorkspaceRelocationError::Rejected(
                            "Claude workspace relocation requires a persistent session".to_owned(),
                        ));
                    }
                    // The CLI wake latch permits late output; it is not outstanding work.
                    if state.closing
                        || state.workspace_relocation_in_flight
                        || state.active_turn.is_some()
                        || state.pending_compaction.is_some()
                        || inner
                            .typing_active
                            .load(std::sync::atomic::Ordering::Acquire)
                        || inner
                            .background_work_active
                            .load(std::sync::atomic::Ordering::Acquire)
                        || !inner
                            .native_subagent_tasks
                            .lock()
                            .expect("Claude native task mutex poisoned")
                            .is_empty()
                    {
                        tracing::info!(
                            closing = state.closing,
                            relocating = state.workspace_relocation_in_flight,
                            active_turn = state.active_turn.is_some(),
                            pending_outcome = state
                                .active_turn
                                .as_ref()
                                .is_some_and(|turn| turn.outcome_tx.is_some()),
                            compaction = state.pending_compaction.is_some(),
                            typing = inner
                                .typing_active
                                .load(std::sync::atomic::Ordering::Acquire),
                            background = inner
                                .background_work_active
                                .load(std::sync::atomic::Ordering::Acquire),
                            cli_wake = inner
                                .pending_cli_wake
                                .load(std::sync::atomic::Ordering::Acquire),
                            native_tasks = inner
                                .native_subagent_tasks
                                .lock()
                                .expect("Claude native task mutex poisoned")
                                .len(),
                            "Deferring Claude workspace relocation until native work settles"
                        );
                        return Err(super::WorkspaceRelocationError::Busy);
                    }
                    // Admitted: from here the CLI exchange belongs to its
                    // owner task, so dropping this caller cannot strand a
                    // half-applied `set_cwd`.
                    state.workspace_relocation_in_flight = true;
                    let (finished, completion) = oneshot::channel();
                    state.workspace_cwd_result = Some(finished);
                    Ok((
                        ClaudeWorkspaceRelocation {
                            state: inner.state.clone(),
                        },
                        completion,
                    ))
                })
                .await?;
            let inner = Arc::clone(inner);
            let (outcome_tx, outcome_rx) = oneshot::channel();
            crate::backend::subprocess::spawn(async move {
                let outcome = relocate_claude_workspace(&inner, &roots, cwd_result).await;
                // Released before the caller wakes, so its immediate rollback of an
                // unknown outcome is admitted rather than refused as busy.
                drop(relocation);
                if let Err(Err(error)) = outcome_tx.send(outcome) {
                    tracing::warn!(
                        outcome = error.kind(),
                        "Claude workspace relocation failed with no caller waiting"
                    );
                    inner.emit_error(&format!(
                    "Claude could not finish changing workspace roots ({}) after the request was \
                     abandoned; reopen the saved conversation before continuing.",
                    error.kind()
                ));
                }
            });
            outcome_rx.await.map_err(|_| {
                super::WorkspaceRelocationError::OutcomeUnknown(
                    "Claude workspace relocation task ended without an outcome".to_owned(),
                )
            })?
        }
    }

    async fn read_session_settings(&self) -> Result<protocol::SessionSettingsValues, String> {
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone()
            .ok_or_else(|| "Claude session has closed".to_owned())?;
        let (model, effort, fast_mode) = handle
            .inner
            .state
            .with(|state| (state.model.clone(), state.effort, state.fast_mode))
            .await;
        crate::backend::session_settings_from_json(json!({
            "model": model,
            "reasoning_effort": effort.map(ClaudeEffort::as_str),
            "speed": fast_mode.map(|fast| if fast { "fast" } else { "standard" }),
        }))
    }

    async fn update_session_settings(
        &mut self,
        payload: protocol::SetSessionSettingsPayload,
    ) -> Result<(), String> {
        // Routed through the same direct handle as `send_with_outcome` so a
        // settings update can never be overtaken by a later message that
        // bypassed the input pump.
        let handle = self
            .command_handle
            .lock()
            .expect("Claude command handle slot poisoned")
            .clone();
        match handle {
            Some(handle) => {
                handle
                    .execute(SessionCommand::UpdateSettings {
                        settings: session_settings_to_json(&payload.values),
                        persist: false,
                    })
                    .await
            }
            None => self
                .send(AgentInput::UpdateSessionSettings(payload))
                .await
                .then_some(())
                .ok_or_else(|| "backend terminated before applying session settings".to_owned()),
        }
    }

    async fn cancel_background_task(&self, tool_call_id: &str) -> CancelBackgroundTaskOutcome {
        let handle = {
            let handle = self
                .command_handle
                .lock()
                .expect("Claude command handle mutex poisoned");
            handle.clone()
        };
        let Some(handle) = handle else {
            return CancelBackgroundTaskOutcome::NotTracked;
        };
        handle.cancel_background_task(tool_call_id).await
    }

    async fn interrupt(&self) -> bool {
        let (reply, done) = oneshot::channel();
        let interrupt = ClaudeInterrupt {
            replacement: None,
            reply,
        };
        if self.interrupt_tx.send(interrupt).is_err() {
            return false;
        }
        // Claude intentionally provides stronger semantics than the Backend
        // trait baseline: for the deferred-cancel race,
        // ClaudeBackend::interrupt().await is a quiescence barrier.
        matches!(done.await, Ok(Ok(_)))
    }

    fn opens_replacement_turns(&self) -> bool {
        true
    }

    async fn interrupt_and_send(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> crate::backend::InterruptAndSendOutcome {
        use crate::backend::InterruptAndSendOutcome;

        let (reply, done) = oneshot::channel();
        let interrupt = ClaudeInterrupt {
            replacement: Some(payload.clone()),
            reply,
        };
        if self.interrupt_tx.send(interrupt).is_err() {
            return InterruptAndSendOutcome::Closed;
        }
        match done.await {
            Ok(Ok(true)) => InterruptAndSendOutcome::Started,
            Ok(Ok(false)) => InterruptAndSendOutcome::Interrupted(payload),
            Ok(Err(())) | Err(_) => InterruptAndSendOutcome::Closed,
        }
    }

    async fn shutdown(mut self) {
        if let Some(cancel) = self.startup_cancel_tx.take() {
            let _ = cancel.send(());
        }
    }
}

/// Write a user message to the claude CLI stdin in stream-json format.
fn signal_ready(ready_tx: &mut ClaudeReadyTx, result: Result<(), String>) {
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(result);
    }
}
