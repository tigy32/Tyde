use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use protocol::{
    AgentActivity, AgentActivityStats, AgentActivityStatsPayload, AgentActivitySummary,
    AgentBootstrapEvent, AgentBootstrapPayload, AgentControlLatestOutput, AgentControlOutput,
    AgentErrorCode, AgentErrorPayload, AgentId, AgentInput, AgentOrigin, AgentRenamedPayload,
    AgentStartPayload, BackendKind, ChatEvent, ChatMessage, CompactionMethod, CompactionMetrics,
    CompactionMutation, CompactionObservationId, CompactionOperationId, CompactionStage,
    CompactionTrigger, ContextBreakdown, ContextCompactionCapabilityPayload,
    ContextCompactionNotifyPayload, ContextCompactionStatus, ContextCompactionTimelineEvent,
    ContextCompactionTimelineStatus, Envelope, FrameKind, MessageMetadataUpdateData, MessageOrigin,
    MessageSender, MessageTokenUsage, ModelRequestTokenUsage, QueuedMessageEntry, QueuedMessageId,
    QueuedMessagesPayload, ReviewErrorContext, SUPERVISOR_MESSAGE_PREFIX, SendMessagePayload,
    SessionId, SessionSettingsPayload, SessionSettingsValues, SessionSummaryCountUpdatedPayload,
    SpawnCostHint, StreamStartData, StreamTextDeltaData, TaskTokenUsageAmount, TaskTokenUsageScope,
    TaskTokenUsageUnavailableReason, TokenUsage, TokenUsageScope, TokenUsageUnavailableReason,
    ToolExecutionCompletedData, ToolExecutionMode, ToolExecutionOutcome, ToolExecutionResult,
    ToolRequestType,
};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use crate::backend::mock::MockBackend;
use crate::backend::{
    Backend, BackendEvent, BackendExecutionMode, BackendExecutionTarget, BackendRestartCancel,
    BackendRestartCommit, BackendRestartDrain, BackendRestartOutcome, BackendRestartRequest,
    BackendRestartSourceEvent, BackendSession, BackendSessionRelocation, BackendSpawnConfig,
    BackendStartupError, EventStream, RunningBackend, SendOutcome, SteerOutcome,
    apply_session_settings_update, resolve_backend_session_settings, restart_agent_backend,
    validate_runtime_session_settings_update, validate_session_settings_values,
    validate_startup_mcp_configuration, with_backend_type,
};
use crate::host::{
    HostCapacityTx, HostSessionSummaryCountEvent, HostSessionSummaryCountTx,
    HostSessionSummaryCountUpdate, HostSubAgentEmitter,
};
use crate::review::ReviewRegistryHandle;
use crate::store::session::{
    CommitCompactedBinding, CompactionOperationRecord, FinishCompactionOperation,
    SessionCheckpoint, SessionRestoreState, SessionStore, SessionStoreHandle,
    StoredCompactionState,
};
use crate::store::transcript::{SessionJournal, TranscriptStore};
use crate::stream::Stream;
use crate::sub_agent::HostSubAgentSpawnTx;
use tyde_process_env::launch::ExecutionScope;

pub(crate) mod customization;
mod inline_images;
pub(crate) mod registry;
pub(crate) mod supervisor;
mod timing;

use self::registry::{
    AgentStartupFailure, InitialAgentAlias, InitialAgentAliasPersistence, ResolvedSpawnRequest,
};

#[cfg(feature = "test-support")]
fn duplicate_tool_completion_counts() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    static COUNTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    COUNTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
fn record_duplicate_tool_completion(agent_id: &AgentId) {
    let mut counts = duplicate_tool_completion_counts()
        .lock()
        .expect("duplicate tool completion counter mutex poisoned");
    let count = counts.entry(agent_id.0.clone()).or_default();
    *count = count.saturating_add(1);
}

#[cfg(feature = "test-support")]
pub fn take_duplicate_tool_completion_count(agent_id: &AgentId) -> u64 {
    duplicate_tool_completion_counts()
        .lock()
        .expect("duplicate tool completion counter mutex poisoned")
        .remove(&agent_id.0)
        .unwrap_or_default()
}

const IMAGE_ONLY_AGENT_NAME: &str = "Image Review Task";
/// How long a close waits for an interrupted turn to reach idle before it
/// tears the actor down anyway.
///
/// Closing a busy agent interrupts its turn, and a healthy backend reports
/// idle well inside this window. The deadline exists for the backends that
/// never answer: without it a close waits on an idle transition that may never
/// arrive, which parks the actor in [`ActorLifecycle::Closing`] forever and
/// leaves an agent the user cannot cancel, close, or message.
const CLOSE_TURN_GRACE: Duration = Duration::from_secs(10);
const INITIAL_HISTORY_TAIL_LIMIT: usize = 15;
pub(crate) const HISTORY_PAGE_BYTES: usize = protocol::framing::MAX_LOGICAL_HEADER / 2;

// These offsets index the canonical log, not a second transcript. Opening a
// chat must not deserialize old message bodies just to discard them.
#[derive(Default)]
struct AgentEventLog {
    final_usage_tx: Option<watch::Sender<Option<AgentUsageSnapshot>>>,
    accounting_actor: u64,
    timing_context: Option<(Arc<SessionStoreHandle>, SessionId)>,
    live_archive_start: Option<watch::Receiver<AgentStartPayload>>,
    message_accounting: bool,
    accounting_history_incomplete: bool,
    accounting_storage_failed: bool,
    timing: timing::TimingTracker,
    response_sampler: Option<crate::response_metrics::ResponseSampler>,
    own_usage: Option<(TaskTokenUsageScope, Option<String>)>,
    native_usage: Option<ModelRequestTokenUsage>,
    accounting: protocol::TaskUsageAccounting,
    parent_session_id: Option<SessionId>,
    entries: Vec<Envelope>,
    message_starts: Vec<usize>,
    message_terminals: Vec<usize>,
    stream_start: Option<usize>,
}

impl Deref for AgentEventLog {
    type Target = [Envelope];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl AgentEventLog {
    fn push(&mut self, envelope: Envelope) {
        if envelope.kind == FrameKind::ChatEvent {
            let event = <ChatEvent as serde::Deserialize>::deserialize(&envelope.payload)
                .expect("typed replay log must contain ChatEvent");
            self.index_chat_event(&event);
        }
        self.entries.push(envelope);
    }

    fn push_chat_event(&mut self, envelope: Envelope, event: &ChatEvent) {
        debug_assert_eq!(envelope.kind, FrameKind::ChatEvent);
        self.index_chat_event(event);
        self.entries.push(envelope);
    }

    fn index_chat_event(&mut self, event: &ChatEvent) {
        let index = self.entries.len();
        match event {
            ChatEvent::StreamStart(_) => self.stream_start = Some(index),
            ChatEvent::MessageAdded(_) => {
                self.message_starts.push(index);
                self.message_terminals.push(index);
                self.stream_start = None;
            }
            ChatEvent::StreamEnd(_) => {
                self.message_starts
                    .push(self.stream_start.take().unwrap_or(index));
                self.message_terminals.push(index);
            }
            _ => {}
        }
    }

    fn clear_chat_events(&mut self) {
        self.entries
            .retain(|event| event.kind != FrameKind::ChatEvent);
        self.message_starts.clear();
        self.message_terminals.clear();
        self.stream_start = None;
    }

    fn initial_history_log(&self) -> &[Envelope] {
        let start = if self.message_starts.len() > INITIAL_HISTORY_TAIL_LIMIT {
            self.message_starts[self.message_starts.len() - INITIAL_HISTORY_TAIL_LIMIT]
        } else {
            0
        };
        &self.entries[start..]
    }

    fn prior_message_count(&self, before_seq: u64) -> u32 {
        self.message_terminals
            .partition_point(|index| self.entries[*index].seq < before_seq)
            .min(u32::MAX as usize) as u32
    }
}

pub(crate) const DEFAULT_COMPACTION_SUMMARY_MAX_BYTES: usize = 32 * 1024;
pub(crate) const MAX_COMPACTION_SUMMARY_BYTES: usize = 128 * 1024;
const COMPACTION_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(100);
const COMPACTION_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

use crate::backend::handle::{BackendHandle, BackendSender};
type BackendSpawnResult = Result<(BackendHandle, EventStream, SessionId), String>;
type BackendForkResult = Result<(BackendHandle, EventStream, SessionId), BackendStartupError>;
type BackendResumeResult = Result<(BackendHandle, EventStream), String>;

#[derive(Clone)]
struct HostSubAgentEmitterContext {
    host_sub_agent_spawn_tx: HostSubAgentSpawnTx,
    capacity_tx: HostCapacityTx,
}

impl HostSubAgentEmitterContext {
    fn emitter(self, agent_id: AgentId) -> HostSubAgentEmitter {
        HostSubAgentEmitter::new(self.host_sub_agent_spawn_tx, self.capacity_tx, agent_id)
    }
}

impl From<BackendStartupError> for AgentStartupFailure {
    fn from(error: BackendStartupError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

struct TerminalFailureContext<'a> {
    accepting_input: &'a Arc<AtomicBool>,
    status_handle: &'a registry::AgentStatusHandle,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    replay_state: &'a mut AgentReplayState,
    subscribers: &'a mut Vec<Stream>,
    queue: &'a mut VecDeque<SequencedQueuedMessage>,
    compaction: Option<TerminalCompactionFailureContext<'a>>,
}

struct TerminalCompactionFailureContext<'a> {
    flight: &'a mut Option<CompactionFlight>,
    session_store: &'a Arc<SessionStoreHandle>,
    session_id: &'a SessionId,
    start: &'a AgentStartPayload,
    activity_stats: &'a mut AgentActivityStatsTracker,
}

struct InitialFollowUpContext<'a> {
    backend: &'a mut Option<BackendHandle>,
    in_turn: &'a mut bool,
    idle_transition_armed: &'a mut bool,
    session_store: &'a Arc<SessionStoreHandle>,
    transcript_store: &'a TranscriptStore,
    current_session_id: Option<&'a SessionId>,
    pending_alias: &'a mut Option<InitialAgentAlias>,
    current_start: &'a mut AgentStartPayload,
    start_tx: &'a watch::Sender<AgentStartPayload>,
    accepting_input: &'a Arc<AtomicBool>,
    status_handle: &'a registry::AgentStatusHandle,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    latest_output: &'a mut AgentControlLatestOutput,
    latest_slash_commands: Option<&'a protocol::SlashCommandCatalog>,
    pending_attaches: &'a mut Vec<PendingAgentAttach>,
    replay_state: &'a mut AgentReplayState,
    subscribers: &'a mut Vec<Stream>,
    queue: &'a mut VecDeque<SequencedQueuedMessage>,
    next_queue_sequence: &'a mut u64,
    pending_inputs: &'a mut VecDeque<AgentInput>,
    held_controls: &'a mut VecDeque<HeldControlDelivery>,
    rx: &'a mut mpsc::UnboundedReceiver<AgentCommand>,
    project_moves: &'a mut AgentProjectMoves,
    accepted_human_inputs: &'a HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
}

struct QueueDispatchTerminalContext<'a> {
    accepting_input: &'a Arc<AtomicBool>,
    status_handle: &'a registry::AgentStatusHandle,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    replay_state: &'a mut AgentReplayState,
    subscribers: &'a mut Vec<Stream>,
    queue: &'a mut VecDeque<SequencedQueuedMessage>,
    session_store: &'a Arc<SessionStoreHandle>,
    transcript_store: &'a TranscriptStore,
    context_compaction: &'a mut Option<CompactionFlight>,
    activity_stats: &'a mut AgentActivityStatsTracker,
    current_session_id: Option<&'a SessionId>,
    pending_alias: &'a mut Option<InitialAgentAlias>,
    current_start: &'a mut AgentStartPayload,
    start_tx: &'a watch::Sender<AgentStartPayload>,
    latest_output: &'a mut AgentControlLatestOutput,
    pending_inputs: &'a mut VecDeque<AgentInput>,
    held_controls: &'a mut VecDeque<HeldControlDelivery>,
    rx: &'a mut mpsc::UnboundedReceiver<AgentCommand>,
    project_moves: &'a mut AgentProjectMoves,
    open_tool_call_ids: &'a mut HashSet<String>,
    pending_tool_response_ids: &'a mut HashSet<String>,
    active_agent_await_ids: &'a mut HashSet<String>,
    accepted_human_inputs: &'a HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
}

struct AgentNameChangeContext<'a> {
    session_store: &'a Arc<SessionStoreHandle>,
    session_id: Option<&'a SessionId>,
    pending_alias: &'a mut Option<InitialAgentAlias>,
    current_start: &'a mut AgentStartPayload,
    start_tx: &'a watch::Sender<AgentStartPayload>,
    event_log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Default)]
pub(crate) struct SwarmStartupTestGates {
    pub reservation: Option<Arc<crate::host::SpawnOperationTestGateInner>>,
    pub session: Option<Arc<crate::host::SpawnOperationTestGateInner>>,
    pub stopped: tokio_util::sync::CancellationToken,
}

pub(crate) struct AgentActorRuntimeContext {
    pub(crate) resume_checkpoint: Option<Box<SessionCheckpoint>>,
    pub(crate) tychat: crate::tychat::TychatService,
    #[cfg(feature = "test-support")]
    pub swarm_startup_test_gates: SwarmStartupTestGates,
    pub(crate) startup_admission: Option<oneshot::Receiver<()>>,
    pub(crate) review_startup_admission: Option<oneshot::Receiver<()>>,
    pub(crate) session_store: Arc<SessionStoreHandle>,
    pub(crate) transcript_store: TranscriptStore,
    pub(crate) host_sub_agent_spawn_tx: HostSubAgentSpawnTx,
    pub(crate) capacity_tx: HostCapacityTx,
    pub(crate) session_summary_count_tx: HostSessionSummaryCountTx,
    pub(crate) review_registry: ReviewRegistryHandle,
    pub(crate) status_handle: registry::AgentStatusHandle,
    pub(crate) supervisor_settings_rx: watch::Receiver<crate::host::SupervisorSettingsSignal>,
    pub(crate) lane_keep_working_rx: watch::Receiver<crate::host::LaneKeepWorking>,
    pub(crate) usage_limits_rx: watch::Receiver<crate::host::UsageLimitSignal>,
    pub(crate) use_mock_backend: bool,
    pub(crate) supervisor_compaction_tx: crate::host::SupervisorCompactionTx,
    pub(crate) provider_version: Option<String>,
    pub(crate) backend_storage: crate::backend::BackendStorage,
    pub(crate) response_metrics: crate::response_metrics::ResponseMetrics,
}

pub(crate) struct AgentActorRuntimeResources {
    pub(crate) resume_checkpoint: Option<Box<SessionCheckpoint>>,
    pub(crate) tychat: crate::tychat::TychatService,
    #[cfg(feature = "test-support")]
    pub swarm_startup_test_gates: SwarmStartupTestGates,
    pub(crate) startup_admission: Option<oneshot::Receiver<()>>,
    pub(crate) review_startup_admission: Option<oneshot::Receiver<()>>,
    pub(crate) session_store: Arc<SessionStoreHandle>,
    pub(crate) transcript_store: TranscriptStore,
    pub(crate) host_sub_agent_spawn_tx: HostSubAgentSpawnTx,
    pub(crate) capacity_tx: HostCapacityTx,
    pub(crate) session_summary_count_tx: HostSessionSummaryCountTx,
    pub(crate) review_registry: ReviewRegistryHandle,
    /// The supervisor runs inside the actor, so it holds the settings watch for
    /// its whole life instead of being handed one per host command.
    pub(crate) supervisor_settings_rx: watch::Receiver<crate::host::SupervisorSettingsSignal>,
    pub(crate) lane_keep_working_rx: watch::Receiver<crate::host::LaneKeepWorking>,
    pub(crate) usage_limits_rx: watch::Receiver<crate::host::UsageLimitSignal>,
    pub(crate) use_mock_backend: bool,
    pub(crate) supervisor_compaction_tx: crate::host::SupervisorCompactionTx,
    pub(crate) provider_version: Option<String>,
    pub(crate) backend_storage: crate::backend::BackendStorage,
    pub(crate) response_metrics: crate::response_metrics::ResponseMetrics,
}

impl AgentActorRuntimeResources {
    pub(crate) fn with_status(
        self,
        status_handle: registry::AgentStatusHandle,
    ) -> AgentActorRuntimeContext {
        AgentActorRuntimeContext {
            resume_checkpoint: self.resume_checkpoint,
            tychat: self.tychat,
            #[cfg(feature = "test-support")]
            swarm_startup_test_gates: self.swarm_startup_test_gates,
            startup_admission: self.startup_admission,
            review_startup_admission: self.review_startup_admission,
            session_store: self.session_store,
            transcript_store: self.transcript_store,
            host_sub_agent_spawn_tx: self.host_sub_agent_spawn_tx,
            capacity_tx: self.capacity_tx,
            session_summary_count_tx: self.session_summary_count_tx,
            review_registry: self.review_registry,
            status_handle,
            supervisor_settings_rx: self.supervisor_settings_rx,
            lane_keep_working_rx: self.lane_keep_working_rx,
            usage_limits_rx: self.usage_limits_rx,
            use_mock_backend: self.use_mock_backend,
            supervisor_compaction_tx: self.supervisor_compaction_tx,
            provider_version: self.provider_version,
            backend_storage: self.backend_storage,
            response_metrics: self.response_metrics,
        }
    }
}

/// How a steer message treats the turn that is running when it arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunningTurnRedirect {
    IdleOnly,
    /// Join the turn natively; when the backend cannot take it mid-turn,
    /// interrupt the turn and refuse so the swarm redelivers once idle. A
    /// swarm wake never waits in the ordinary queue, which Pause cannot
    /// withdraw.
    SwarmWake,
    /// Join the turn natively; interrupt it and send next when the backend
    /// cannot take the message mid-turn. The chat input's Steer action.
    SteerElseInterrupt,
    /// Always interrupt the turn and send the message next.
    Interrupt,
    /// The actor has held this human input across the interrupted turn.
    ReplacementOnIdle,
}

/// When an agent-control redirect the actor could not deliver yet re-enters
/// delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeldControlRelease {
    /// As soon as the actor's dispatch gates open: steer or interrupt again.
    Redirect,
    /// After the redirected turn's idle, fenced by required continuations.
    NextTurn { idle_seen: bool },
}

/// A redirect that is neither steered nor sent yet.
/// It never enters the editable queue, and its caller is answered only when
/// the message is dispatched or explicitly refused.
struct HeldControlDelivery {
    payload: SendMessagePayload,
    redirect: RunningTurnRedirect,
    reply: oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    human: Option<HumanDelivery>,
    release: HeldControlRelease,
}

fn hold_agent_control(
    held: &mut VecDeque<HeldControlDelivery>,
    ack: DeliveryAcknowledgement<'_>,
    payload: SendMessagePayload,
    redirect: RunningTurnRedirect,
    release: HeldControlRelease,
) {
    held.push_back(HeldControlDelivery {
        payload,
        redirect,
        reply: ack.reply,
        human: None,
        release,
    });
    tracing::info!(target: "tyde_project_entry_diagnostic", ?redirect, ?release,
        held = held.len(), "actor holding agent-control delivery");
}

/// An agent-control follow-up that must steer or interrupt the running turn
/// rather than wait in the editable queue.
fn is_agent_control_redirect(
    input: &AgentInput,
    redirect: RunningTurnRedirect,
    human: &Option<HumanDelivery>,
) -> bool {
    human.is_none()
        && matches!(
            redirect,
            RunningTurnRedirect::SteerElseInterrupt | RunningTurnRedirect::Interrupt
        )
        && matches!(input, AgentInput::SteerMessage(payload) if payload.tool_response.is_none())
}

fn reject_held_agent_controls(held: &mut VecDeque<HeldControlDelivery>, reason: &str) {
    for control in held.drain(..) {
        let _ = control
            .reply
            .send(Err(AgentDeliveryFailure::Rejected(reason.to_owned())));
    }
}

struct UsageSnapshotReply {
    sender: oneshot::Sender<AgentUsageSnapshot>,
    #[cfg(feature = "test-support")]
    pending: PendingUsageReadForTest,
}

impl UsageSnapshotReply {
    fn send(self, snapshot: AgentUsageSnapshot) {
        let Self {
            sender,
            #[cfg(feature = "test-support")]
            pending,
        } = self;
        let _ = sender.send(snapshot);
        #[cfg(feature = "test-support")]
        drop(pending);
    }
}

#[cfg(feature = "test-support")]
struct PendingUsageReadForTest(watch::Sender<usize>);

#[cfg(feature = "test-support")]
impl PendingUsageReadForTest {
    fn new(pending: watch::Sender<usize>) -> Self {
        pending.send_modify(|count| *count += 1);
        Self(pending)
    }
}

#[cfg(feature = "test-support")]
impl Drop for PendingUsageReadForTest {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

pub(crate) struct AgentAttachment {
    pub completed: oneshot::Receiver<bool>,
    pub admitted: oneshot::Receiver<()>,
}

struct PendingAgentAttach {
    stream: Stream,
    reply: oneshot::Sender<bool>,
    admitted: Option<oneshot::Sender<()>>,
    actor: mpsc::UnboundedSender<AgentCommand>,
}

#[derive(Clone, Debug)]
pub(crate) struct AgentParent {
    pub(crate) agent_id: AgentId,
    pub(crate) session_id: SessionId,
}

enum AgentCommand {
    MarkAccountingSessionShared {
        reply: oneshot::Sender<Result<(), String>>,
    },
    RecordHandoff {
        handoff: protocol::AgentHandoff,
        reply: oneshot::Sender<Result<(), String>>,
    },
    RequestTydePermissions {
        request: protocol::AgentTydePermissionRequest,
        reply: oneshot::Sender<Result<(), String>>,
    },
    DenyTydePermissionRequest {
        id: uuid::Uuid,
        cancelled: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetTydePermissions {
        access: protocol::AgentTydePermissions,
        request_id: Option<uuid::Uuid>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetOwner {
        owner: Option<protocol::ProfileId>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    TychatDeliver {
        message: protocol::TychatOwnerMessage,
        after_interrupt: bool,
        reply: oneshot::Sender<Result<protocol::TychatDeliveryReceipt, String>>,
    },
    TychatSettings {
        values: SessionSettingsValues,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    TychatSend {
        text: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SendInput(AgentInput),
    /// Agent-control follow-up whose acceptance the actor acknowledges itself.
    /// See [`AgentHandle::deliver_message`] for the contract; the mailbox
    /// accepting this command is deliberately *not* the commit point.
    DeliverMessage {
        input: AgentInput,
        review_project: Option<protocol::ProjectId>,
        redirect: RunningTurnRedirect,
        human: Option<HumanDelivery>,
        reply: oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    },
    /// Whether this actor accepted a human input identity. Answered in mailbox
    /// order, after every earlier delivery has settled.
    HumanInputAccepted {
        id: protocol::HumanInputId,
        config: crate::self_improvement::ConfigHandle,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    Compact {
        summary_prompt: String,
        max_summary_bytes: usize,
        reply: oneshot::Sender<Result<CompactionSummary, String>>,
    },
    CompactIfInactive {
        expected_activity_counter: u64,
        expected_supervisor_settings_epoch: u64,
        supervisor_settings_rx: watch::Receiver<crate::host::SupervisorSettingsSignal>,
        summary_prompt: String,
        max_summary_bytes: usize,
        accepted: oneshot::Sender<Result<(), String>>,
        reply: oneshot::Sender<Result<CompactionSummary, String>>,
    },
    ReadCompactionCapability {
        reply: oneshot::Sender<crate::backend::BackendCompactionCapability>,
    },
    ReadRequestedCompactionRoute {
        trigger: CompactionTrigger,
        reply: oneshot::Sender<Result<protocol::RequestedCompactionRoute, String>>,
    },
    RequestContextCompaction {
        trigger: CompactionTrigger,
        focus: Option<String>,
        barrier_timeout: Duration,
        inactivity_gate: Option<(
            u64,
            u64,
            watch::Receiver<crate::host::SupervisorSettingsSignal>,
        )>,
        reply: oneshot::Sender<Result<CompactionOperationId, String>>,
    },
    ContextCompactionTerminal {
        operation_id: CompactionOperationId,
        result: Result<crate::backend::BackendCompactionResult, String>,
    },
    RetryContextCompaction {
        operation_id: CompactionOperationId,
    },
    ContextCompactionFallbackPrepared {
        operation_id: CompactionOperationId,
        result: Result<PreparedContextFallback, String>,
    },
    ContextCompactionBarrierExpired {
        operation_id: CompactionOperationId,
    },
    ReleaseCompaction {
        reply: oneshot::Sender<()>,
    },
    /// Stops the running turn and holds new messages in the queue. Answered
    /// once the turn has settled, so a replacement never works alongside this
    /// agent. `ReleaseCompaction` undoes it.
    BeginReplacement {
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Hands the held queue to the replacement that is about to take over.
    TakeReplacementQueue {
        reply: oneshot::Sender<Vec<protocol::QueuedMessageEntry>>,
    },
    SetParent {
        parent: AgentParent,
    },
    AwaitToolPublication {
        tool_id: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    NativeRegistrationSettled,
    ScheduleProjectMove {
        movement: ScheduledProjectMove,
        reply: oneshot::Sender<Result<(), String>>,
    },
    DetachProject {
        project_id: protocol::ProjectId,
        reply: oneshot::Sender<AgentStartPayload>,
    },
    MoveNativeProject {
        project_id: Option<protocol::ProjectId>,
        roots: Vec<String>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    MoveToProject {
        project_id: Option<protocol::ProjectId>,
        destination: Option<protocol::Project>,
        roots: Vec<String>,
        reply: oneshot::Sender<Result<AgentStartPayload, String>>,
    },
    SetName {
        name: String,
        persistence: InitialAgentAliasPersistence,
        reply: oneshot::Sender<bool>,
    },
    ApplyGeneratedName {
        result: Result<String, String>,
        reply: oneshot::Sender<bool>,
    },
    ReadOutput {
        after_seq: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<Vec<Envelope>>,
    },
    ReadLatestOutput {
        reply: oneshot::Sender<Result<AgentControlOutput, String>>,
    },
    FetchSessionHistory {
        before_seq: Option<u64>,
        limit: usize,
        reply: oneshot::Sender<SessionHistoryWindow>,
    },
    ReadActivityHistory {
        after_seq: Option<u64>,
        max_events: usize,
        max_bytes: usize,
        reply: oneshot::Sender<AgentActivityHistorySnapshot>,
    },
    ReadUsageSnapshot {
        reply: UsageSnapshotReply,
    },
    Interrupt {
        reply: oneshot::Sender<InterruptOutcome>,
    },
    CancelBackgroundTask {
        tool_call_id: String,
        reply: oneshot::Sender<crate::backend::CancelBackgroundTaskOutcome>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
    StopForRestart {
        reply: oneshot::Sender<()>,
    },
    #[cfg(feature = "test-support")]
    ForceBackendShutdownForConformance {
        reply: oneshot::Sender<bool>,
    },
    /// Test support: read the live mock backend's control handle, if this
    /// agent is running the scriptable mock. Answered from the actor's own
    /// `BackendHandle`, so control ownership never leaves the actor tree.
    #[cfg(feature = "test-support")]
    ReadMockControl {
        reply: oneshot::Sender<Option<crate::backend::mock::MockControl>>,
    },
    Attach(PendingAgentAttach),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionSummary {
    pub session_id: SessionId,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentActivityHistorySnapshot {
    pub rendered: String,
    pub from_seq: Option<u64>,
    pub through_seq: Option<u64>,
    pub event_count: usize,
    pub active_stream_included: bool,
}

pub(crate) use protocol::TaskAgentUsageSnapshot as AgentUsageSnapshot;

#[derive(Debug, Clone)]
pub(crate) struct SessionHistoryWindow {
    pub events: Vec<ChatEvent>,
    pub has_more_before: bool,
    pub oldest_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
struct SequencedQueuedMessage {
    sequence: u64,
    entry: QueuedMessageEntry,
}

impl Deref for SequencedQueuedMessage {
    type Target = QueuedMessageEntry;

    fn deref(&self) -> &Self::Target {
        &self.entry
    }
}

impl DerefMut for SequencedQueuedMessage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.entry
    }
}

impl SequencedQueuedMessage {
    fn into_send_payload(self) -> SendMessagePayload {
        queued_message_to_send_payload(self.entry)
    }
}

pub(crate) enum CompactionStart {
    Started(oneshot::Receiver<Result<CompactionSummary, String>>),
    Rejected(String),
    Closed,
}

struct ActiveCompaction {
    reply: oneshot::Sender<Result<CompactionSummary, String>>,
    summary: String,
    max_summary_bytes: usize,
    error: Option<String>,
}

struct CompactionFlight {
    operation_id: CompactionOperationId,
    route: protocol::RequestedCompactionRoute,
    trigger: CompactionTrigger,
    focus: Option<String>,
    queue_watermark: u64,
    state: StoredCompactionState,
    binding_generation_before: u64,
    fallback_transcript_high_water: Option<u64>,
    fallback_activity_counter: Option<u64>,
    fallback_settings: Option<SessionSettingsValues>,
    fallback_task: Option<tokio::task::JoinHandle<()>>,
    retry_armed: bool,
    retry_attempt: u8,
    method: Option<CompactionMethod>,
    provider_version: Option<String>,
    terminal_taken: bool,
}

impl CompactionFlight {
    fn admits_queue_sequence(&self, sequence: u64) -> bool {
        sequence <= self.queue_watermark
    }
}

fn context_compaction_dispatch_is_safe(
    flight: &CompactionFlight,
    queue: &VecDeque<SequencedQueuedMessage>,
    in_turn: bool,
    replay_pending: bool,
    open_tool_call_ids: &HashSet<String>,
    pending_tool_response_ids: &HashSet<String>,
    background_mutation_active: bool,
) -> bool {
    flight.state == StoredCompactionState::Deferred
        && !in_turn
        && !replay_pending
        && open_tool_call_ids.is_empty()
        && pending_tool_response_ids.is_empty()
        && !background_mutation_active
        && queue
            .front()
            .is_none_or(|queued| !flight.admits_queue_sequence(queued.sequence))
}

fn context_compaction_fallback_allowed(
    trigger: CompactionTrigger,
    capability: &crate::backend::BackendCompactionCapability,
) -> bool {
    !matches!(
        trigger,
        CompactionTrigger::SupervisorRequested | CompactionTrigger::UsageLimitRequested
    ) || !matches!(
        &capability.availability,
        crate::backend::BackendCompactionAvailability::AutomaticOnly { .. }
    )
}

fn mark_inline_context_fallback_preparing(
    flight: &mut CompactionFlight,
    transcript_high_water: u64,
    activity_counter: u64,
    settings: SessionSettingsValues,
) {
    flight.state = StoredCompactionState::FallbackPreparing;
    flight.method = Some(CompactionMethod::InlineFallback);
    flight.terminal_taken = false;
    flight.fallback_transcript_high_water = Some(transcript_high_water);
    flight.fallback_activity_counter = Some(activity_counter);
    flight.fallback_settings = Some(settings);
}

fn arm_context_compaction_retry(
    flight: &mut CompactionFlight,
    actor_tx: &mpsc::UnboundedSender<AgentCommand>,
) {
    if flight.retry_armed {
        return;
    }
    flight.retry_armed = true;
    let delay = context_compaction_retry_delay(flight.retry_attempt);
    flight.retry_attempt = flight.retry_attempt.saturating_add(1);
    let operation_id = flight.operation_id.clone();
    let tx = actor_tx.clone();
    crate::backend::subprocess::spawn(async move {
        tokio::time::sleep(delay).await;
        let _ = tx.send(AgentCommand::RetryContextCompaction { operation_id });
    });
}

fn context_compaction_retry_delay(attempt: u8) -> Duration {
    let multiplier = 1_u32 << u32::from(attempt).min(16);
    COMPACTION_RETRY_INITIAL_DELAY
        .saturating_mul(multiplier)
        .min(COMPACTION_RETRY_MAX_DELAY)
}

struct PreparedContextFallback {
    binding: crate::backend::PreparedBackendBinding,
    metrics: CompactionMetrics,
}

struct PendingPermissionDecision {
    request: protocol::AgentTydePermissionRequest,
    agent_id: AgentId,
    reply: oneshot::Sender<Result<(), String>>,
}

#[derive(Default)]
struct AgentReplayState {
    journal: Option<Arc<SessionJournal>>,
    /// The agent the journal belongs to, so a write failure can name it in the
    /// error that reaches the client.
    journal_agent_id: Option<AgentId>,
    /// A journal write failure already reported. Latched so a broken
    /// transcript reports once per outage rather than once per event, and
    /// cleared only by a write that actually lands.
    journal_failed: bool,
    /// History already reported as incomplete. Latched separately from
    /// `journal_failed`: losing history that was written is a different fact
    /// from failing to write more of it.
    journal_history_loss_reported: bool,
    active_stream: Option<ReplayActiveStream>,
    task_list: Option<protocol::TaskList>,
    typing: bool,
    operation_cancelled: bool,
    resume_history_settled_idle: bool,
    /// Position in the event_log of the single retained `ToolProgress`
    /// envelope per tool_call_id. Progress snapshots are coalesced
    /// latest-wins (replace in place, preserving seq) so long-running
    /// background tasks don't bloat the replay log. Safe because the
    /// event_log is append-only.
    progress_log_index: HashMap<String, usize>,
    active_tool_progress: HashMap<String, protocol::ToolProgressData>,
    active_background_progress: HashMap<String, protocol::ToolProgressData>,
    pending_user_questions: Vec<protocol::ToolRequest>,
    pending_permission_request: Option<PendingPermissionDecision>,
}

impl AgentReplayState {
    fn clear_active_stream(&mut self) {
        self.active_stream = None;
    }

    fn active_stream_events(&self) -> Vec<ChatEvent> {
        let mut events = Vec::new();
        if self.typing {
            events.push(ChatEvent::TypingStatusChanged(true));
        }

        let Some(active) = &self.active_stream else {
            return events;
        };

        events.push(ChatEvent::StreamStart(active.start.clone()));
        if !active.reasoning.is_empty() {
            events.push(ChatEvent::StreamReasoningDelta(StreamTextDeltaData {
                text: active.reasoning.clone(),
            }));
        }
        if !active.text.is_empty() {
            events.push(ChatEvent::StreamDelta(StreamTextDeltaData {
                text: active.text.clone(),
            }));
        }
        events.extend(active.tool_events.iter().cloned());
        events
    }
}

#[derive(Clone)]
struct ReplayActiveStream {
    start: StreamStartData,
    text: String,
    reasoning: String,
    tool_events: Vec<ChatEvent>,
}

pub(crate) fn accounting_diagnostic_run() -> &'static Uuid {
    static RUN: std::sync::OnceLock<Uuid> = std::sync::OnceLock::new();
    RUN.get_or_init(Uuid::new_v4)
}

#[derive(Debug)]
pub(crate) enum AccountingDiagnosticPhase {
    ActorCreated,
    ActorTerminated,
    StopRequested,
    StopDispatched,
    StopSettled,
    CancellationRequested,
    CheckpointMissing,
    CheckpointPublished,
    ShutdownStarted,
    AgentsCaptured,
    AgentsPrepared,
    AgentStopsSettled,
    ArchiveFailed,
    AccountingCommitted,
    ShutdownSettled,
}

// These process-local slots correlate diagnostics without retaining agent/session identifiers.
#[derive(Clone)]
struct ActorDiagnostics {
    slot: u64,
    termination: watch::Receiver<ActorTermination>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActorTermination {
    Running,
    Returned,
    Unwinding,
    Dropped,
}

struct ActorTerminationGuard {
    slot: u64,
    returned: bool,
    termination: watch::Sender<ActorTermination>,
    final_usage: watch::Receiver<Option<AgentUsageSnapshot>>,
}

impl ActorDiagnostics {
    fn new(
        final_usage: watch::Receiver<Option<AgentUsageSnapshot>>,
    ) -> (Self, ActorTerminationGuard) {
        static NEXT_SLOT: AtomicU64 = AtomicU64::new(1);
        let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
        let (sender, termination) = watch::channel(ActorTermination::Running);
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = slot, phase = ?AccountingDiagnosticPhase::ActorCreated);
        (
            Self { slot, termination },
            ActorTerminationGuard {
                slot,
                returned: false,
                termination: sender,
                final_usage,
            },
        )
    }
}

impl ActorTerminationGuard {
    fn returned(&mut self) {
        self.returned = true;
    }
}

impl Drop for ActorTerminationGuard {
    fn drop(&mut self) {
        let termination = if std::thread::panicking() {
            ActorTermination::Unwinding
        } else if self.returned {
            ActorTermination::Returned
        } else {
            // A dropped future proves neither an explicit abort nor runtime shutdown alone.
            ActorTermination::Dropped
        };
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(),
            accounting_actor = self.slot,
            phase = ?AccountingDiagnosticPhase::ActorTerminated,
            ?termination,
            checkpoint_present = self.final_usage.borrow().is_some(),
        );
        self.termination.send_replace(termination);
    }
}

#[derive(Clone)]
pub(crate) struct AgentHandle {
    processes: crate::backend::subprocess::ProcessOwner,
    actor_abort: tokio::task::AbortHandle,
    diagnostics: ActorDiagnostics,
    #[cfg(feature = "test-support")]
    close_return_test_gate: Arc<std::sync::OnceLock<Arc<crate::host::SpawnOperationTestGateInner>>>,
    actor_status: registry::AgentStatusHandle,
    startup_completion: watch::Receiver<Option<Result<SessionId, StartupFailure>>>,
    initial_usage_generation: u64,
    #[cfg(feature = "test-support")]
    resume_readiness_test_gate: Option<ResumeReadinessTestGate>,
    tx: mpsc::UnboundedSender<AgentCommand>,
    accepting_input: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    final_usage: watch::Receiver<Option<AgentUsageSnapshot>>,
    #[cfg(feature = "test-support")]
    pending_usage_reads: watch::Sender<usize>,
    close_preparing: Arc<AtomicBool>,
    moving_project: Arc<AtomicBool>,
    native_registration: NativeRegistrationState,
    /// Present only on native children, whose provider can outrun their publication.
    native_publication: Option<watch::Receiver<bool>>,
    /// Live view of the actor's `AgentStartPayload`. Populated synchronously at
    /// handle construction and updated by the actor on name changes. Owning a
    /// clone of the receiver here means callers can snapshot the start payload
    /// without a message round-trip — which makes it structurally impossible
    /// for a stopped actor to cause the old "agent disappeared" panic.
    start: watch::Receiver<AgentStartPayload>,
    review_recipient: bool,
}

fn is_review_recipient(origin: AgentOrigin, parent_agent_id: Option<&AgentId>) -> bool {
    origin == AgentOrigin::User && parent_agent_id.is_none()
}

pub(crate) struct AgentClosePreparation(Option<Arc<AtomicBool>>);

impl AgentClosePreparation {
    pub(crate) fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for AgentClosePreparation {
    fn drop(&mut self) {
        if let Some(closing) = &self.0 {
            closing.store(false, Ordering::SeqCst);
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StartupFailure {
    BackendFailed,
    SessionPersistenceFailed,
    ReplayFailed,
    Terminated,
    CompletionUnavailable,
}

impl StartupFailure {
    pub fn message(&self) -> &'static str {
        match self {
            Self::BackendFailed => "Agent backend startup failed",
            Self::SessionPersistenceFailed => "Agent session registration could not be persisted",
            Self::ReplayFailed => "Agent resume replay failed before startup admission",
            Self::Terminated => "Agent terminated during startup",
            Self::CompletionUnavailable => "Agent startup completion channel closed",
        }
    }
}

struct StartupCompletion(watch::Sender<Option<Result<SessionId, StartupFailure>>>);

impl StartupCompletion {
    fn complete(&self, result: Result<SessionId, StartupFailure>) {
        self.0.send_if_modified(|completion| {
            if completion.is_some() {
                return false;
            }
            *completion = Some(result);
            true
        });
    }
}

impl Drop for StartupCompletion {
    fn drop(&mut self) {
        self.complete(Err(StartupFailure::Terminated));
    }
}

const SCHEDULED_ENTRY_FAILED_MESSAGE: &str = "Tyde could not enter the destination project. Your project and workspace are unchanged. Report the entry failure; do not edit outside your assigned project.";

pub(crate) const CHILD_OWNERSHIP_MOVE_REJECTION: &str =
    "Close this agent's child agents before moving it";

pub(crate) const BACKGROUND_WORK_MOVE_REJECTION: &str = "Cannot enter another project while background commands, workflows, or sub-agents are running. Cancel or finish them, then retry.";

pub(crate) struct AgentProjectMoveGuard {
    moving: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct NativeRegistrationState {
    pending: Arc<std::sync::atomic::AtomicUsize>,
    owner_start: watch::Receiver<AgentStartPayload>,
    actor: mpsc::UnboundedSender<AgentCommand>,
}

pub(crate) struct NativeRegistrationGuard {
    count: Arc<std::sync::atomic::AtomicUsize>,
    actor: mpsc::UnboundedSender<AgentCommand>,
}
impl Drop for NativeRegistrationGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
        let _ = self.actor.send(AgentCommand::NativeRegistrationSettled);
    }
}

impl Drop for AgentProjectMoveGuard {
    fn drop(&mut self) {
        self.moving.store(false, Ordering::SeqCst);
    }
}

pub(crate) struct ScheduledProjectMove {
    pub project_id: Option<protocol::ProjectId>,
    pub project_store: Arc<crate::host::ProjectCatalogHandle>,
    pub guard: AgentProjectMoveGuard,
    pub restarts_backend: bool,
}

#[derive(Default)]
struct AgentProjectMoves {
    scheduled: Option<ScheduledProjectMove>,
    pending: Option<PendingAgentProjectMove>,
    held_commands: VecDeque<AgentCommand>,
    entry_pending:
        Option<oneshot::Receiver<Result<crate::host::lifecycle::ProjectEntryExecution, String>>>,
    entry_execution: Option<Result<crate::host::lifecycle::ProjectEntryExecution, String>>,
    /// The turn that scheduled a restart has ended, but the UI still shows it
    /// working so the restart does not read as an idle agent.
    idle_withheld: bool,
    restart_boundary_reached: bool,
    restart_source: Option<mpsc::UnboundedReceiver<BackendRestartSourceEvent>>,
    restart_source_drained: Option<oneshot::Sender<Result<(), String>>>,
}

impl AgentProjectMoves {
    fn terminalize(&mut self) {
        if let Some(movement) = self.pending.take() {
            match movement.origin {
                ProjectMoveOrigin::Immediate { reply } => {
                    let _ = reply.send(Err("Agent backend closed during project entry".to_owned()));
                }
                ProjectMoveOrigin::Scheduled { execution } => {
                    if let Ok(execution) = execution {
                        execution.complete(crate::host::lifecycle::ProjectEntryOutcome::Cancelled);
                    }
                }
            }
        }
        self.scheduled = None;
        self.entry_pending = None;
        self.entry_execution = None;
        self.restart_source = None;
        self.restart_source_drained = None;
        self.restart_boundary_reached = false;
    }
}

#[cfg(feature = "test-support")]
type ProjectMoveDeliveryTestGates =
    std::sync::Mutex<HashMap<String, Arc<crate::host::SpawnOperationTestGateInner>>>;

#[cfg(feature = "test-support")]
fn project_move_delivery_test_gates() -> &'static ProjectMoveDeliveryTestGates {
    static GATES: std::sync::OnceLock<ProjectMoveDeliveryTestGates> = std::sync::OnceLock::new();
    GATES.get_or_init(Default::default)
}

#[cfg(feature = "test-support")]
pub(crate) fn install_project_move_delivery_test_gate(
    name: String,
    gate: Arc<crate::host::SpawnOperationTestGateInner>,
) {
    assert!(
        project_move_delivery_test_gates()
            .lock()
            .expect("project delivery test gates")
            .insert(name, gate)
            .is_none()
    );
}

#[cfg(feature = "test-support")]
fn notify_project_move_delivery_test_gate(name: &str, command: &AgentCommand) {
    if matches!(command, AgentCommand::DeliverMessage { human: Some(_), .. })
        && let Some(gate) = project_move_delivery_test_gates()
            .lock()
            .expect("project delivery test gates")
            .remove(name)
    {
        crate::host::notify_spawn_operation_test_gate_inner(&gate);
    }
}

enum ProjectMoveFailure {
    Busy,
    Rejected(String),
    Unreconciled(String),
}

type ProjectMoveOperation =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProjectMoveFailure>> + Send>>;

enum ProjectMoveOrigin {
    Scheduled {
        execution: Result<crate::host::lifecycle::ProjectEntryExecution, String>,
    },
    Immediate {
        reply: oneshot::Sender<Result<AgentStartPayload, String>>,
    },
}

type ProjectBackendRestart = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = BackendRestartOutcome<BackendHandle, RunningBackend>>
            + Send,
    >,
>;

enum ProjectMoveStage {
    Provider(ProjectMoveOperation),
    BackendRestart(ProjectBackendRestart),
    Registration,
    Children(ProjectMoveOperation),
    Publication,
}

enum ProjectMoveStageResult {
    Plain(Result<(), ProjectMoveFailure>),
    Restart(Box<BackendRestartOutcome<BackendHandle, RunningBackend>>),
}

struct PendingAgentProjectMove {
    project_id: Option<protocol::ProjectId>,
    roots: Vec<String>,
    stage: ProjectMoveStage,
    origin: ProjectMoveOrigin,
    readiness_epoch: u64,
    restart_typing_published: bool,
    restart_cancel: watch::Sender<BackendRestartCancel>,
}

struct AgentProjectMoveRequest<'a> {
    backend: &'a mut Option<BackendHandle>,
    events: &'a mut EventStream,
    session_store: &'a Arc<SessionStoreHandle>,
    session_id: Option<&'a SessionId>,
    current_start: &'a AgentStartPayload,
    native_registrations: &'a std::sync::atomic::AtomicUsize,
    execution_scope: &'a ExecutionScope,
    spawn_config: &'a BackendSpawnConfig,
    session_settings: &'a SessionSettingsValues,
    use_mock_backend: bool,
    project_id: Option<protocol::ProjectId>,
    destination: Option<protocol::Project>,
    roots: Vec<String>,
    restart_cancel: watch::Receiver<BackendRestartCancel>,
    restart_source: &'a mut Option<mpsc::UnboundedReceiver<BackendRestartSourceEvent>>,
    restart_source_drained: &'a mut Option<oneshot::Sender<Result<(), String>>>,
}

fn rejected_project_move_stage(failure: ProjectMoveFailure) -> ProjectMoveStage {
    ProjectMoveStage::Provider(Box::pin(std::future::ready(Err(failure))))
}

fn begin_project_move_stage(request: AgentProjectMoveRequest<'_>) -> ProjectMoveStage {
    if !crate::workbench::requires_backend_restart(
        request.execution_scope.project(),
        request.destination.as_ref(),
    ) {
        return ProjectMoveStage::Provider(begin_agent_project_move(
            request.backend.as_mut().expect("running actor has backend"),
            request.session_store,
            request.session_id,
            request.current_start,
            request.native_registrations,
            request.project_id,
            request.roots,
        ));
    }
    let Some(session_id) = request.session_id.cloned() else {
        return rejected_project_move_stage(ProjectMoveFailure::Rejected(
            "Agent has no saved conversation to move".to_owned(),
        ));
    };
    if request.native_registrations.load(Ordering::SeqCst) > 0 {
        return rejected_project_move_stage(ProjectMoveFailure::Busy);
    }
    let running = request.backend.take().expect("running actor has backend");
    let running_events = request.events.take_for_restart();
    let (source_tx, source_rx) = mpsc::unbounded_channel();
    let (drained, source_drained) = oneshot::channel();
    *request.restart_source = Some(source_rx);
    *request.restart_source_drained = Some(drained);
    let native_session_id = running.session_id();
    let session_store = Arc::clone(request.session_store);
    let project_id = request.project_id;
    let commit_roots = request.roots.clone();
    let commit: BackendRestartCommit = Box::pin(async move {
        session_store
            .move_to_project(&session_id, project_id, commit_roots)
            .await
    });
    let mut spawn = request.spawn_config.clone();
    spawn.session_settings = Some(request.session_settings.clone());
    ProjectMoveStage::BackendRestart(Box::pin(restart_agent_backend(BackendRestartRequest {
        kind: request.current_start.backend_kind,
        use_mock_backend: request.use_mock_backend,
        session_id: native_session_id,
        spawn,
        relocation: BackendSessionRelocation {
            source: BackendExecutionTarget {
                scope: request.execution_scope.clone(),
                roots: request.current_start.workspace_roots.clone(),
            },
            destination: BackendExecutionTarget {
                scope: ExecutionScope::new(request.destination),
                roots: request.roots,
            },
        },
        running: (running, running_events),
        drain: BackendRestartDrain {
            events: source_tx,
            drained: source_drained,
        },
        commit,
        cancel: request.restart_cancel,
    })))
}

fn begin_agent_project_move(
    backend: &mut crate::backend::handle::BackendHandle,
    session_store: &Arc<SessionStoreHandle>,
    session_id: Option<&SessionId>,
    current_start: &AgentStartPayload,
    native_registrations: &std::sync::atomic::AtomicUsize,
    project_id: Option<protocol::ProjectId>,
    roots: Vec<String>,
) -> ProjectMoveOperation {
    let Some(session_id) = session_id.cloned() else {
        return Box::pin(std::future::ready(Err(ProjectMoveFailure::Rejected(
            "Agent has no saved conversation to move".to_owned(),
        ))));
    };
    if native_registrations.load(Ordering::SeqCst) > 0 {
        return Box::pin(std::future::ready(Err(ProjectMoveFailure::Busy)));
    }
    let session_store = Arc::clone(session_store);
    let previous_roots = current_start.workspace_roots.clone();
    let changed = previous_roots != roots;
    let operation = if changed {
        backend.set_workspace_roots(roots.clone())
    } else {
        Box::pin(std::future::ready(Ok(())))
    };
    let rollback = changed.then(|| backend.set_workspace_roots(previous_roots));
    Box::pin(async move {
        let moved = match operation.await {
            Ok(()) => {
                session_store
                    .move_to_project(&session_id, project_id, roots)
                    .await
            }
            Err(crate::backend::WorkspaceRelocationError::Busy) => {
                return Err(ProjectMoveFailure::Busy);
            }
            Err(crate::backend::WorkspaceRelocationError::Rejected(error)) => {
                return Err(ProjectMoveFailure::Rejected(error));
            }
            Err(crate::backend::WorkspaceRelocationError::OutcomeUnknown(error)) => Err(error),
        };
        if let Err(error) = moved {
            if let Some(rollback) = rollback
                && let Err(rollback) = rollback.await
            {
                return Err(ProjectMoveFailure::Unreconciled(format!(
                    "{error}. The workspace could not be restored: {rollback}. Reopen the saved conversation before continuing."
                )));
            }
            return Err(ProjectMoveFailure::Rejected(error));
        }
        Ok(())
    })
}

fn detach_agent_project(
    project_id: &protocol::ProjectId,
    current_start: &mut AgentStartPayload,
    start_tx: &watch::Sender<AgentStartPayload>,
    event_log: &mut AgentEventLog,
) -> AgentStartPayload {
    if current_start.project_id.as_ref() == Some(project_id) {
        current_start.project_id = None;
        overwrite_agent_start_payload(event_log, current_start);
        start_tx.send_replace(current_start.clone());
    }
    current_start.clone()
}

use protocol::TaskUsageSource as TokenUsageSource;

#[derive(Default)]
struct ToolPublication {
    closed: bool,
    published: HashSet<String>,
    waiting: HashMap<String, Vec<oneshot::Sender<Result<(), String>>>>,
}
impl ToolPublication {
    fn wait(&mut self, tool_id: String, reply: oneshot::Sender<Result<(), String>>) {
        if self.closed {
            let _ = reply.send(Err(
                "Native child owner is no longer publishing tools".to_owned()
            ));
        } else if self.published.contains(&tool_id) {
            let _ = reply.send(Ok(()));
        } else {
            self.waiting.entry(tool_id).or_default().push(reply);
        }
    }
    fn close(&mut self) {
        self.closed = true;
        for (_, waiters) in self.waiting.drain() {
            for reply in waiters {
                let _ = reply.send(Err(
                    "Native child owner stopped before publishing its tool request".to_owned(),
                ));
            }
        }
    }
    fn observe(&mut self, event: &ChatEvent) {
        if let ChatEvent::ToolRequest(request) = event {
            self.published.insert(request.tool_call_id.clone());
            if let Some(waiters) = self.waiting.remove(&request.tool_call_id) {
                for reply in waiters {
                    let _ = reply.send(Ok(()));
                }
            }
        }
    }
}
impl Drop for ToolPublication {
    fn drop(&mut self) {
        self.close();
    }
}

use crate::backend::TokenUsageTrackingMode;

fn context_estimate_matches(
    estimate: &ContextBreakdown,
    current: &protocol::CurrentContextUsage,
) -> bool {
    current
        .known()
        .is_some_and(|(input_tokens, context_window)| {
            estimate.input_tokens == input_tokens && estimate.context_window == context_window
        })
}

#[derive(Debug, Default)]
struct AgentActivityStatsTracker {
    accounting_restore_incomplete: bool,
    accounting_session_shared: bool,
    stats: AgentActivityStats,
    seen_tool_calls: HashSet<String>,
    token_usage_by_source: HashMap<TokenUsageSource, TaskTokenUsageScope>,
    authoritative_token_usage_by_source: HashMap<TokenUsageSource, TokenUsage>,
    authoritative_turn_sources: HashSet<TokenUsageSource>,
    provisional_request_usage_by_source: HashMap<TokenUsageSource, TokenUsage>,
    message_generations: HashMap<TokenUsageSource, (u64, u64)>,
    latest_turn_source: HashMap<u64, u64>,
    generation: u64,
    native_turn_generations: HashMap<protocol::ModelTurnId, u64>,
    unattributed_native_turns: HashSet<protocol::ModelTurnId>,
    historical_native_ownership_incomplete: bool,
    typing: bool,
    active_reasoning: String,
    latest_model: Option<String>,
    token_usage_tracking_mode: TokenUsageTrackingMode,
}

impl AgentActivityStatsTracker {
    fn for_backend(backend_kind: BackendKind) -> Self {
        let mut tracker = Self {
            token_usage_tracking_mode: crate::backend::token_usage_tracking_mode(backend_kind),
            ..Self::default()
        };
        if tracker.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
            tracker.stats.current_context_usage = Some(protocol::CurrentContextUsage::Unknown);
        }
        tracker
    }

    fn snapshot(&self) -> AgentActivityStats {
        self.stats.clone()
    }

    fn accounting_snapshot(&self) -> protocol::TaskUsageAccounting {
        let mut accounting = protocol::TaskUsageAccounting {
            historical_native_ownership_incomplete: self.historical_native_ownership_incomplete,
            unattributed_turns: self.unattributed_native_turns.iter().cloned().collect(),
            observed: true,
            pending_submission: false,
            generation: self.generation,
            entries: self
                .token_usage_by_source
                .iter()
                .map(|(source, usage)| {
                    let generation = match source {
                        TokenUsageSource::Generation(generation) => *generation,
                        TokenUsageSource::ModelRequest(request) => {
                            self.native_turn_generations[&request.turn_id]
                        }
                        _ => self.message_generations[source].0,
                    };
                    (source.clone(), generation, usage.clone())
                })
                .collect(),
            messages: self
                .message_generations
                .iter()
                .map(|(source, (generation, position))| (source.clone(), *generation, *position))
                .collect(),
            turns: self
                .native_turn_generations
                .iter()
                .map(|(turn, generation)| (turn.clone(), *generation))
                .collect(),
        };
        complete_accounting_coverage(&mut accounting);
        accounting
    }

    fn restore_accounting(&mut self, accounting: protocol::TaskUsageAccounting) {
        self.historical_native_ownership_incomplete |=
            accounting.historical_native_ownership_incomplete;
        self.generation = self.generation.max(accounting.generation);
        self.message_generations.extend(
            accounting
                .messages
                .into_iter()
                .map(|(source, generation, position)| (source, (generation, position))),
        );
        self.native_turn_generations.extend(accounting.turns);
        self.unattributed_native_turns
            .extend(accounting.unattributed_turns);
        if self.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
            self.token_usage_by_source.extend(
                accounting
                    .entries
                    .into_iter()
                    .filter(|(source, _, _)| !matches!(source, TokenUsageSource::Generation(_)))
                    .map(|(source, _, usage)| (source, usage)),
            );
        }
    }

    fn task_usage_amount(&self, reported_usage: &TokenUsage) -> TaskTokenUsageAmount {
        let mut amount = TaskTokenUsageAmount::from_token_usage(reported_usage);
        amount.partial_fields =
            crate::host::aggregate_task_token_usage(self.token_usage_by_source.values())
                .usage
                .partial_fields;
        amount
    }

    fn usage_snapshot(&self) -> (TaskTokenUsageScope, Option<String>) {
        if self.accounting_session_shared {
            return (
                TaskTokenUsageScope::Unavailable {
                    reason: TaskTokenUsageUnavailableReason::SharedSessionAccounting,
                },
                self.latest_model.clone(),
            );
        }
        let (usage, model) = self.usage_snapshot_with_reported_usage_floor(None);
        (
            if self.accounting_restore_incomplete {
                usage.with_incomplete_reason(
                    TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete,
                )
            } else {
                usage
            },
            model,
        )
    }

    fn usage_snapshot_with_reported_usage_floor(
        &self,
        reported_usage_floor: Option<&TokenUsage>,
    ) -> (TaskTokenUsageScope, Option<String>) {
        if let Some(total_tokens) = self
            .stats
            .token_usage_total_only
            .filter(|total| *total >= self.stats.token_usage.total_tokens)
        {
            let mut usage = if self
                .token_usage_by_source
                .values()
                .any(|scope| scope.reported_usage().is_some())
            {
                self.task_usage_amount(&self.stats.token_usage)
            } else {
                TaskTokenUsageAmount::total_only(total_tokens)
            };
            if total_tokens > usage.total_tokens {
                tracing::debug!(
                    reported_total = total_tokens,
                    split_total = usage.total_tokens,
                    "Preserving task usage breakdown beneath aggregate-only observation"
                );
                usage.mark_reported_fields_partial();
                usage.total_tokens = total_tokens;
            }
            return (
                TaskTokenUsageScope::Known {
                    usage: Box::new(usage),
                },
                self.latest_model.clone(),
            );
        }
        if self.token_usage_by_source.is_empty() {
            return (
                TaskTokenUsageScope::Unavailable {
                    reason: TaskTokenUsageUnavailableReason::NoAssistantTurnCompleted,
                },
                self.latest_model.clone(),
            );
        }

        let reported_usage = reported_usage_floor
            .filter(|floor| floor.total_tokens > self.stats.token_usage.total_tokens)
            .unwrap_or(&self.stats.token_usage);
        let has_reported_usage_floor =
            reported_usage.total_tokens > self.stats.token_usage.total_tokens;
        let mut has_reported_usage = false;
        let mut partial_seen = false;
        let mut unavailable_count = 0_u32;
        let mut reasons = Vec::new();
        for usage in self.token_usage_by_source.values() {
            match usage {
                TaskTokenUsageScope::Known { .. } => {
                    has_reported_usage = true;
                }
                TaskTokenUsageScope::Partial {
                    unavailable_count: count,
                    reasons: partial_reasons,
                    ..
                } => {
                    has_reported_usage = true;
                    partial_seen = true;
                    unavailable_count = unavailable_count.saturating_add(*count);
                    extend_task_token_usage_reasons(&mut reasons, partial_reasons);
                }
                TaskTokenUsageScope::Unavailable { reason } => {
                    unavailable_count = unavailable_count.saturating_add(1);
                    extend_task_token_usage_reasons(&mut reasons, &[*reason]);
                }
            }
        }
        has_reported_usage |= has_reported_usage_floor;
        reasons.sort();
        let usage = if !has_reported_usage {
            TaskTokenUsageScope::Unavailable {
                reason: reasons
                    .first()
                    .copied()
                    .unwrap_or(TaskTokenUsageUnavailableReason::NoAssistantTurnCompleted),
            }
        } else if partial_seen || unavailable_count > 0 {
            TaskTokenUsageScope::Partial {
                usage: Box::new(self.task_usage_amount(reported_usage)),
                unavailable_count,
                reasons,
            }
        } else {
            TaskTokenUsageScope::Known {
                usage: Box::new(self.task_usage_amount(reported_usage)),
            }
        };
        (usage, self.latest_model.clone())
    }

    fn observe_chat_event(
        &mut self,
        event: &mut ChatEvent,
        source_seq: u64,
        active_stream_text: &str,
    ) -> bool {
        let previous = self.stats.clone();
        match event {
            ChatEvent::MessageAdded(message) => {
                if matches!(message.sender, MessageSender::Assistant { .. }) {
                    self.observe_model(message.model_info.as_ref());
                    self.update_last_output(&message.content, source_seq);
                    self.stamp_message_turn_token_usage(message, source_seq);
                }
            }
            ChatEvent::MessageMetadataUpdated(update) => {
                self.observe_model(update.model_info.as_ref());
                self.stamp_metadata_turn_token_usage(update, source_seq);
            }
            ChatEvent::StreamDelta(delta) => {
                if !delta.text.trim().is_empty() {
                    self.update_last_output(active_stream_text, source_seq);
                }
            }
            ChatEvent::StreamReasoningDelta(delta) => {
                self.active_reasoning.push_str(&delta.text);
                let active_reasoning = self.active_reasoning.clone();
                self.update_last_output(&active_reasoning, source_seq);
            }
            ChatEvent::StreamEnd(data) => {
                self.observe_model(data.message.model_info.as_ref());
                self.update_last_output(&data.message.content, source_seq);
                self.stamp_message_turn_token_usage(&mut data.message, source_seq);
                self.active_reasoning.clear();
            }
            ChatEvent::ToolRequest(request) => {
                if self.seen_tool_calls.insert(request.tool_call_id.clone()) {
                    self.stats.tool_calls = self.stats.tool_calls.saturating_add(1);
                    self.stats.source_through_seq = Some(source_seq);
                }
            }
            ChatEvent::TypingStatusChanged(typing) => {
                if *typing && !self.typing {
                    self.generation = self.generation.saturating_add(1);
                }
                self.typing = *typing;
            }
            ChatEvent::ToolProgress(_)
            | ChatEvent::ToolExecutionCompleted(_)
            | ChatEvent::GoalCapabilities(_)
            | ChatEvent::GoalChanged(_)
            | ChatEvent::GoalCompleted(_)
            | ChatEvent::SlashCommandsChanged(_)
            | ChatEvent::TaskUpdate(_)
            | ChatEvent::RestartRecovery { .. }
            | ChatEvent::OperationCancelled(_)
            | ChatEvent::RetrySequenceUpdated(_)
            | ChatEvent::RetryAttempt(_)
            | ChatEvent::Orchestration(_)
            | ChatEvent::AgentHandoff(_) => {}
            ChatEvent::ContextCompaction(compaction)
                if compaction.status == ContextCompactionTimelineStatus::Completed =>
            {
                self.clear_current_context_usage(source_seq);
            }
            ChatEvent::ContextCompaction(_) => {}
            ChatEvent::StreamStart(data) => {
                if let Some(model) = data.model.as_ref().filter(|model| !model.trim().is_empty()) {
                    self.latest_model = Some(model.clone());
                }
                self.active_reasoning.clear();
            }
        }
        self.stats != previous
    }

    fn observe_model_request_token_usage(
        &mut self,
        usage: ModelRequestTokenUsage,
        source_seq: u64,
    ) -> bool {
        let previous = self.stats.clone();
        if !self
            .native_turn_generations
            .contains_key(&usage.request_id.turn_id)
        {
            let reported = self
                .native_turn_generations
                .iter()
                .filter(|(turn, _)| !self.unattributed_native_turns.contains(*turn))
                .map(|(_, generation)| *generation)
                .collect::<HashSet<_>>();
            let ambiguous = self.historical_native_ownership_incomplete
                || (1..self.generation).any(|generation| !reported.contains(&generation));
            if ambiguous {
                self.unattributed_native_turns
                    .insert(usage.request_id.turn_id.clone());
            }
            tracing::debug!(
                ambiguous,
                admission_generation = self.generation,
                "Observed native accounting ownership"
            );
            self.native_turn_generations
                .insert(usage.request_id.turn_id.clone(), self.generation);
        }
        let mut recorded = false;

        // Token accounting belongs to whichever mode the backend reports in. A
        // Messages-mode backend already accumulates its totals from message
        // usage, and letting a request event overwrite `token_usage` there
        // would replace measured totals with a second, partial view of the
        // same turn.
        if self.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
            self.token_usage_by_source.insert(
                TokenUsageSource::ModelRequest(usage.request_id),
                TaskTokenUsageScope::Known {
                    usage: Box::new(TaskTokenUsageAmount::from_token_usage(&usage.request)),
                },
            );
            self.stats.token_usage = usage.cumulative;
            recorded = true;
        }

        // Occupancy is a measurement, not an accounting total: how full the
        // window is, independent of how the backend's token counts are
        // tracked. Gating it behind the accounting mode is what left every
        // non-Codex backend unable to report it at all.
        if let Some(current) = usage.current_context_usage {
            self.stats.estimated_context_breakdown = usage
                .estimated_context_breakdown
                .filter(|estimate| context_estimate_matches(estimate, &current));
            self.stats.current_context_usage = Some(current);
            recorded = true;
        }

        if !recorded {
            return false;
        }
        self.stats.source_through_seq = Some(source_seq);
        self.stats != previous
    }

    fn clear_current_context_usage(&mut self, source_seq: u64) -> bool {
        let cleared_usage = match self.token_usage_tracking_mode {
            TokenUsageTrackingMode::ModelRequests => Some(protocol::CurrentContextUsage::Unknown),
            TokenUsageTrackingMode::Messages => None,
        };
        if self.stats.current_context_usage == cleared_usage
            && self.stats.estimated_context_breakdown.is_none()
        {
            return false;
        }
        self.stats.current_context_usage = cleared_usage;
        self.stats.estimated_context_breakdown = None;
        self.stats.source_through_seq = Some(source_seq);
        true
    }

    fn observe_total_only_token_usage(&mut self, total_tokens: u64, source_seq: u64) -> bool {
        if self.token_usage_tracking_mode != TokenUsageTrackingMode::Messages {
            return false;
        }
        let previous = self.stats.clone();
        self.stats.token_usage_total_only = Some(
            self.stats
                .token_usage_total_only
                .unwrap_or_default()
                .max(total_tokens),
        );
        self.stats.source_through_seq = Some(source_seq);
        self.stats != previous
    }

    fn observe_model(&mut self, model_info: Option<&protocol::ModelInfo>) {
        let Some(model) = model_info
            .map(|info| info.model.trim())
            .filter(|model| !model.is_empty())
        else {
            return;
        };
        self.latest_model = Some(model.to_owned());
    }

    fn update_last_output(&mut self, text: &str, source_seq: u64) {
        let Some(line) = last_non_empty_logical_line(text) else {
            return;
        };
        if self.stats.last_output_line.as_ref() != Some(&line) {
            self.stats.last_output_line = Some(line);
            self.stats.source_through_seq = Some(source_seq);
        }
    }

    fn stamp_message_turn_token_usage(&mut self, message: &mut ChatMessage, source_seq: u64) {
        if self.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests
            && message.token_usage.is_none()
        {
            return;
        }
        let source = token_usage_source_for_message(message, source_seq);
        message.token_usage = Some(self.scoped_token_usage_for_source(
            source,
            message.token_usage.clone(),
            source_seq,
        ));
    }

    fn stamp_metadata_turn_token_usage(
        &mut self,
        update: &mut MessageMetadataUpdateData,
        source_seq: u64,
    ) {
        let Some(token_usage) = update.token_usage.clone() else {
            return;
        };
        update.token_usage = Some(self.scoped_token_usage_for_source(
            TokenUsageSource::Message(update.message_id.clone()),
            Some(token_usage),
            source_seq,
        ));
    }

    fn scoped_token_usage_for_source(
        &mut self,
        source: TokenUsageSource,
        token_usage: Option<MessageTokenUsage>,
        source_seq: u64,
    ) -> MessageTokenUsage {
        let mut token_usage = token_usage.unwrap_or_else(|| {
            MessageTokenUsage::unavailable(TokenUsageUnavailableReason::BackendDidNotReport)
        });
        if self.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
            return token_usage;
        }
        if let Some(meter) = &token_usage.session_meter {
            self.stats.current_context_usage = Some(match meter.as_ref() {
                protocol::types::SessionMeter::Reported { context, .. } => context.clone(),
                protocol::types::SessionMeter::Unavailable => {
                    protocol::CurrentContextUsage::Unknown
                }
            });
            self.stats.estimated_context_breakdown = None;
            self.stats.source_through_seq = Some(source_seq);
        }
        let (generation, position) = *self
            .message_generations
            .entry(source.clone())
            .or_insert((self.generation, source_seq));
        let turn_source = TokenUsageSource::Generation(generation);
        let Some(turn_usage) = token_usage.turn.known_usage().cloned() else {
            if self.authoritative_turn_sources.contains(&source) {
                return token_usage;
            }
            if let Some(request_usage) = token_usage.request.known_usage().cloned() {
                self.provisional_request_usage_by_source
                    .insert(source.clone(), request_usage.clone());
                self.token_usage_by_source.insert(
                    source,
                    TaskTokenUsageScope::Known {
                        usage: Box::new(TaskTokenUsageAmount::from_token_usage(&request_usage)),
                    },
                );
                self.refresh_token_usage();
                self.stats.source_through_seq = Some(source_seq);
            } else {
                let reason = match token_usage.turn {
                    TokenUsageScope::Known { .. } => {
                        TaskTokenUsageUnavailableReason::AgentUnavailable
                    }
                    TokenUsageScope::Unavailable { reason } => {
                        task_token_usage_reason_from_message_reason(reason)
                    }
                };
                self.token_usage_by_source
                    .insert(source, TaskTokenUsageScope::Unavailable { reason });
            }
            return token_usage;
        };

        // A turn snapshot covers the generation, not just the response carrying
        // it. Late metadata keeps its original generation and cannot replace a
        // newer response's running snapshot.
        let newer_turn_observed = self
            .latest_turn_source
            .get(&generation)
            .is_some_and(|latest| *latest > position);
        if !newer_turn_observed {
            self.latest_turn_source.insert(generation, position);
            let covered = self
                .message_generations
                .iter()
                .filter(|(_, (candidate, first_seq))| {
                    *candidate == generation && *first_seq <= position
                })
                .map(|(source, _)| source.clone())
                .collect::<Vec<_>>();
            for source in covered {
                self.provisional_request_usage_by_source.remove(&source);
                self.token_usage_by_source.remove(&source);
                self.authoritative_turn_sources.insert(source);
            }
            self.token_usage_by_source.insert(
                turn_source.clone(),
                TaskTokenUsageScope::Known {
                    usage: Box::new(TaskTokenUsageAmount::from_token_usage(&turn_usage)),
                },
            );
            self.authoritative_token_usage_by_source
                .insert(turn_source, turn_usage);
        }
        self.refresh_token_usage();
        // Messages-mode task totals come from own generation measurements.
        // Preserve provider cumulative metadata without making it a second
        // accounting source (native absolute ownership is ModelRequests mode).
        if matches!(
            token_usage.cumulative,
            TokenUsageScope::Unavailable {
                reason: TokenUsageUnavailableReason::BackendDidNotReport
            }
        ) {
            token_usage.cumulative = match synthesized_cumulative_unavailable_reason(
                self.token_usage_by_source.values(),
            ) {
                Some(reason) => TokenUsageScope::Unavailable { reason },
                None => TokenUsageScope::Known {
                    usage: Box::new(self.stats.token_usage.clone()),
                },
            };
        }
        tracing::debug!(
            generation,
            late_snapshot = newer_turn_observed,
            turn_sources = self.authoritative_token_usage_by_source.len(),
            request_sources = self.provisional_request_usage_by_source.len(),
            "Reconciled generation token accounting"
        );
        self.stats.source_through_seq = Some(source_seq);
        token_usage
    }

    fn refresh_token_usage(&mut self) {
        self.stats.token_usage = total_token_usage(
            self.authoritative_token_usage_by_source
                .values()
                .chain(self.provisional_request_usage_by_source.values()),
        );
    }
}

fn complete_accounting_coverage(accounting: &mut protocol::TaskUsageAccounting) {
    let reported = accounting
        .entries
        .iter()
        .map(|(_, generation, _)| *generation)
        .collect::<HashSet<_>>();
    for generation in 1..=accounting.generation {
        if !reported.contains(&generation) {
            accounting.entries.push((
                TokenUsageSource::Generation(generation),
                generation,
                TaskTokenUsageScope::Unavailable {
                    reason: TaskTokenUsageUnavailableReason::BackendDidNotReport,
                },
            ));
        }
    }
}

fn total_token_usage<'a>(entries: impl Iterator<Item = &'a TokenUsage>) -> TokenUsage {
    let mut total = TokenUsage::default();
    for usage in entries {
        total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
        total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
        total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
        add_optional_tokens(&mut total.cached_prompt_tokens, usage.cached_prompt_tokens);
        add_optional_tokens(
            &mut total.cache_creation_input_tokens,
            usage.cache_creation_input_tokens,
        );
        add_optional_tokens(&mut total.reasoning_tokens, usage.reasoning_tokens);
    }
    total
}

fn extend_task_token_usage_reasons(
    reasons: &mut Vec<TaskTokenUsageUnavailableReason>,
    additions: &[TaskTokenUsageUnavailableReason],
) {
    for reason in additions {
        if !reasons.contains(reason) {
            reasons.push(*reason);
        }
    }
}

fn task_token_usage_reason_from_message_reason(
    reason: TokenUsageUnavailableReason,
) -> TaskTokenUsageUnavailableReason {
    match reason {
        TokenUsageUnavailableReason::BackendDidNotReport => {
            TaskTokenUsageUnavailableReason::BackendDidNotReport
        }
        TokenUsageUnavailableReason::ProviderScopeAmbiguous => {
            TaskTokenUsageUnavailableReason::ProviderScopeAmbiguous
        }
    }
}

fn synthesized_cumulative_unavailable_reason<'a>(
    usages: impl Iterator<Item = &'a TaskTokenUsageScope>,
) -> Option<TokenUsageUnavailableReason> {
    let mut reason = None;
    for usage in usages {
        let Some(candidate) = (match usage {
            TaskTokenUsageScope::Known { .. } => None,
            TaskTokenUsageScope::Partial {
                reasons: task_reasons,
                ..
            } => Some(token_usage_reason_from_task_reasons(task_reasons)),
            TaskTokenUsageScope::Unavailable {
                reason: task_reason,
            } => Some(token_usage_reason_from_task_reason(*task_reason)),
        }) else {
            continue;
        };
        if candidate == TokenUsageUnavailableReason::ProviderScopeAmbiguous {
            return Some(candidate);
        }
        reason = reason.or(Some(candidate));
    }
    reason
}

fn token_usage_reason_from_task_reasons(
    reasons: &[TaskTokenUsageUnavailableReason],
) -> TokenUsageUnavailableReason {
    if reasons.contains(&TaskTokenUsageUnavailableReason::ProviderScopeAmbiguous) {
        TokenUsageUnavailableReason::ProviderScopeAmbiguous
    } else {
        TokenUsageUnavailableReason::BackendDidNotReport
    }
}

fn token_usage_reason_from_task_reason(
    reason: TaskTokenUsageUnavailableReason,
) -> TokenUsageUnavailableReason {
    match reason {
        TaskTokenUsageUnavailableReason::ProviderScopeAmbiguous => {
            TokenUsageUnavailableReason::ProviderScopeAmbiguous
        }
        TaskTokenUsageUnavailableReason::AgentStarting
        | TaskTokenUsageUnavailableReason::NoAssistantTurnCompleted
        | TaskTokenUsageUnavailableReason::BackendDidNotReport
        | TaskTokenUsageUnavailableReason::AgentUnavailable
        | TaskTokenUsageUnavailableReason::HelperAccountingUnavailable
        | TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete
        | TaskTokenUsageUnavailableReason::SharedSessionAccounting
        | TaskTokenUsageUnavailableReason::ObservationInterrupted => {
            TokenUsageUnavailableReason::BackendDidNotReport
        }
    }
}

fn token_usage_source_for_message(message: &ChatMessage, source_seq: u64) -> TokenUsageSource {
    message
        .message_id
        .clone()
        .map(TokenUsageSource::Message)
        .unwrap_or(TokenUsageSource::EventSeq(source_seq))
}

fn last_non_empty_logical_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        // The activity preview shares a bootstrap with the full live reply.
        .map(|line| match line.char_indices().nth(512) {
            Some((end, _)) => format!("{}…", &line[..end]),
            None => line.to_owned(),
        })
}

fn known_turn_usage(token_usage: &Option<MessageTokenUsage>) -> Option<&TokenUsage> {
    token_usage.as_ref()?.turn.known_usage()
}

fn add_optional_tokens(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterruptOutcome {
    Interrupted,
    Rejected,
    NotRunning,
}

impl AgentHandle {
    pub(crate) fn review_recipient(&self) -> bool {
        self.review_recipient
    }

    pub(crate) async fn record_handoff(
        &self,
        handoff: protocol::AgentHandoff,
    ) -> Result<(), String> {
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::RecordHandoff { handoff, reply })
            .map_err(|_| "Handoff source stopped".to_owned())?;
        received
            .await
            .map_err(|_| "Handoff source stopped before recording navigation".to_owned())?
    }

    pub async fn send_input(&self, input: AgentInput) -> bool {
        if self.is_closing() {
            return false;
        }
        self.tx.send(AgentCommand::SendInput(input)).is_ok()
    }

    pub(crate) fn is_moving_project(&self) -> bool {
        self.moving_project.load(Ordering::SeqCst)
    }

    pub(crate) fn reserve_project_move(&self) -> Result<AgentProjectMoveGuard, String> {
        self.moving_project
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| "This agent is already moving".to_owned())?;
        Ok(AgentProjectMoveGuard {
            moving: self.moving_project.clone(),
        })
    }

    pub(crate) async fn await_tool_publication(&self, tool_id: String) -> Result<(), String> {
        let (reply, outcome) = oneshot::channel();
        self.tx
            .send(AgentCommand::AwaitToolPublication { tool_id, reply })
            .map_err(|_| {
                "Native child owner stopped before publishing its tool request".to_owned()
            })?;
        outcome
            .await
            .map_err(|_| "Native child publication ended without an outcome".to_owned())?
    }

    pub(crate) async fn await_native_publication(&self) -> Result<(), String> {
        let Some(mut published) = self.native_publication.clone() else {
            return Ok(());
        };
        if native_publication_settled(&mut published).await {
            Ok(())
        } else {
            Err("Native child's parent was never published".to_owned())
        }
    }

    pub(crate) fn native_registration_state(&self) -> NativeRegistrationState {
        self.native_registration.clone()
    }

    pub(crate) fn native_owner_start(&self) -> AgentStartPayload {
        self.native_registration.owner_start.borrow().clone()
    }

    pub(crate) fn begin_native_registration(&self) -> NativeRegistrationGuard {
        self.native_registration
            .pending
            .fetch_add(1, Ordering::SeqCst);
        NativeRegistrationGuard {
            count: self.native_registration.pending.clone(),
            actor: self.native_registration.actor.clone(),
        }
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst) || self.is_close_preparing()
    }

    pub(crate) fn is_close_preparing(&self) -> bool {
        self.close_preparing.load(Ordering::SeqCst)
    }

    pub(crate) fn prepare_close(&self) -> Option<AgentClosePreparation> {
        // Restart admission also sets closing; an explicit close must still win.
        self.close_preparing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| AgentClosePreparation(Some(Arc::clone(&self.close_preparing))))
    }

    pub(crate) fn begin_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.accepting_input.store(false, Ordering::SeqCst);
    }

    pub(crate) async fn wait_for_swarm_startup_ready(&self) -> Result<SessionId, StartupFailure> {
        self.wait_for_startup_completion().await
    }

    pub(crate) fn enqueue_swarm_message(
        &self,
        payload: SendMessagePayload,
        human: Option<(
            protocol::HumanInputId,
            crate::self_improvement::ConfigHandle,
        )>,
    ) -> Result<AgentDeliveryReceipt, AgentDeliveryFailure> {
        self.enqueue_delivery(
            AgentInput::SendMessage(payload),
            RunningTurnRedirect::IdleOnly,
            human.map(|(id, config)| HumanDelivery {
                id,
                action: protocol::HumanInputAction::InterruptAndSend,
                config,
            }),
            None,
        )
    }

    pub(crate) fn enqueue_swarm_wake(
        &self,
        payload: SendMessagePayload,
    ) -> Result<AgentDeliveryReceipt, AgentDeliveryFailure> {
        self.enqueue_delivery(
            AgentInput::SteerMessage(payload),
            RunningTurnRedirect::SwarmWake,
            None,
            None,
        )
    }

    pub(crate) fn enqueue_message(
        &self,
        payload: SendMessagePayload,
    ) -> Result<AgentDeliveryReceipt, AgentDeliveryFailure> {
        self.enqueue_delivery(
            AgentInput::SendMessage(payload),
            RunningTurnRedirect::SteerElseInterrupt,
            None,
            None,
        )
    }

    pub(crate) async fn edit_queued_message(
        &self,
        edit: protocol::EditQueuedMessagePayload,
    ) -> Result<(), String> {
        self.deliver_input(
            AgentInput::EditQueuedMessage(edit),
            RunningTurnRedirect::SteerElseInterrupt,
        )
        .await
    }

    /// Delivers an agent-control follow-up and waits for the actor's own
    /// acceptance.
    ///
    /// [`AgentHandle::send_input`] is fire-and-forget: it reports only that the
    /// mailbox took the command, which is why a parked terminal actor can
    /// accept one and answer with a typed transcript rejection. That behavior
    /// is load-bearing for client/router input and is unchanged.
    ///
    /// This method is the checked counterpart. It returns `Ok(())` only once
    /// the actor has accepted or queued the message **and** published an active
    /// turn through its own status handle, so a caller that immediately waits
    /// on the agent cannot observe a stale idle snapshot. Every state in which
    /// the actor drops the message instead — relay, active or blocked
    /// compaction, closing, parked terminal, dead mailbox — returns `Err`
    /// without touching the target's status and without appending a second
    /// transcript error for a message that was never seen.
    pub(crate) async fn deliver_message(&self, payload: SendMessagePayload) -> Result<(), String> {
        self.deliver_input(
            AgentInput::SendMessage(payload),
            RunningTurnRedirect::SteerElseInterrupt,
        )
        .await
    }

    pub(crate) async fn deliver_review(
        &self,
        project: &protocol::ProjectId,
        payload: SendMessagePayload,
    ) -> Result<(), String> {
        self.enqueue_delivery(
            AgentInput::SendMessage(payload),
            RunningTurnRedirect::SteerElseInterrupt,
            None,
            Some(project.clone()),
        )
        .map_err(|error| error.to_string())?
        .wait()
        .await
        .map_err(|error| error.to_string())
    }

    /// [`Self::deliver_message`] that steers into a running turn when the
    /// backend supports it, and otherwise interrupts that turn and sends next.
    pub(crate) async fn deliver_steer_message(
        &self,
        payload: SendMessagePayload,
    ) -> Result<(), String> {
        self.deliver_input(
            AgentInput::SteerMessage(payload),
            RunningTurnRedirect::SteerElseInterrupt,
        )
        .await
    }

    /// [`Self::deliver_message`] that interrupts a running turn and sends
    /// next, without steering even when the backend supports it.
    pub(crate) async fn deliver_interrupt_message(
        &self,
        payload: SendMessagePayload,
    ) -> Result<(), String> {
        self.deliver_input(
            AgentInput::SteerMessage(payload),
            RunningTurnRedirect::Interrupt,
        )
        .await
    }

    async fn deliver_input(
        &self,
        input: AgentInput,
        redirect: RunningTurnRedirect,
    ) -> Result<(), String> {
        let receipt = self
            .enqueue_delivery(input, redirect, None, None)
            .map_err(|error| error.to_string())?;
        receipt.wait().await.map_err(|error| error.to_string())
    }

    pub(crate) fn enqueue_human_input(
        &self,
        input: AgentInput,
        id: protocol::HumanInputId,
        action: protocol::HumanInputAction,
        config: crate::self_improvement::ConfigHandle,
    ) -> Result<AgentDeliveryReceipt, AgentDeliveryFailure> {
        let (reply, receipt) = oneshot::channel();
        self.tx
            .send(AgentCommand::DeliverMessage {
                input,
                review_project: None,
                redirect: match action {
                    protocol::HumanInputAction::InterruptAndSend => RunningTurnRedirect::Interrupt,
                    protocol::HumanInputAction::Send | protocol::HumanInputAction::Steer => {
                        RunningTurnRedirect::SteerElseInterrupt
                    }
                },
                human: Some(HumanDelivery { id, action, config }),
                reply,
            })
            .map_err(|_| {
                AgentDeliveryFailure::Rejected(DELIVERY_REJECTED_MAILBOX_CLOSED.to_owned())
            })?;
        Ok(AgentDeliveryReceipt(receipt))
    }

    pub(crate) async fn request_tyde_permissions(
        &self,
        request: protocol::AgentTydePermissionRequest,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::RequestTydePermissions { request, reply })
            .map_err(|_| "Agent is no longer running".to_owned())?;
        result
            .await
            .map_err(|_| "Agent closed before the permission request was resolved".to_owned())?
    }

    pub(crate) async fn deny_tyde_permission_request(&self, id: uuid::Uuid) -> Result<(), String> {
        self.resolve_tyde_permission_request(id, false).await
    }

    pub(crate) async fn cancel_tyde_permission_request(
        &self,
        id: uuid::Uuid,
    ) -> Result<(), String> {
        self.resolve_tyde_permission_request(id, true).await
    }

    async fn resolve_tyde_permission_request(
        &self,
        id: uuid::Uuid,
        cancelled: bool,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::DenyTydePermissionRequest {
                id,
                cancelled,
                reply,
            })
            .map_err(|_| "Agent is no longer running".to_owned())?;
        result
            .await
            .map_err(|_| "Agent did not acknowledge the permission decision".to_owned())?
    }

    /// Queues the change without waiting: a starting agent applies it once its
    /// session exists. The receiver settles when the actor has applied it.
    pub(super) fn set_owner(
        &self,
        owner: Option<protocol::ProfileId>,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (reply, result) = oneshot::channel();
        let _ = self.tx.send(AgentCommand::SetOwner { owner, reply });
        result
    }

    pub(crate) async fn set_tyde_permissions(
        &self,
        access: protocol::AgentTydePermissions,
        request_id: Option<uuid::Uuid>,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::SetTydePermissions {
                access,
                request_id,
                reply,
            })
            .map_err(|_| "Agent is no longer running".to_owned())?;
        result
            .await
            .map_err(|_| "Agent did not acknowledge the Tyde permissions".to_owned())?
    }

    fn enqueue_delivery(
        &self,
        input: AgentInput,
        redirect: RunningTurnRedirect,
        human: Option<HumanDelivery>,
        review_project: Option<protocol::ProjectId>,
    ) -> Result<AgentDeliveryReceipt, AgentDeliveryFailure> {
        if self.is_closing() {
            return Err(AgentDeliveryFailure::Rejected(
                DELIVERY_REJECTED_CLOSING.to_owned(),
            ));
        }
        let (reply, receipt) = oneshot::channel();
        self.tx
            .send(AgentCommand::DeliverMessage {
                input,
                review_project,
                redirect,
                human,
                reply,
            })
            .map_err(|_| {
                AgentDeliveryFailure::Rejected(DELIVERY_REJECTED_MAILBOX_CLOSED.to_owned())
            })?;
        Ok(AgentDeliveryReceipt(receipt))
    }

    pub fn begin_compact(
        &self,
        summary_prompt: String,
        max_summary_bytes: usize,
    ) -> CompactionStart {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return CompactionStart::Rejected("agent is not accepting input".to_owned());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::Compact {
                summary_prompt,
                max_summary_bytes,
                reply: reply_tx,
            })
            .is_err()
        {
            return CompactionStart::Closed;
        }
        CompactionStart::Started(reply_rx)
    }

    pub async fn begin_compact_if_inactive(
        &self,
        expected_activity_counter: u64,
        expected_supervisor_settings_epoch: u64,
        supervisor_settings_rx: watch::Receiver<crate::host::SupervisorSettingsSignal>,
        summary_prompt: String,
        max_summary_bytes: usize,
    ) -> CompactionStart {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return CompactionStart::Rejected("agent is not accepting input".to_owned());
        }
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::CompactIfInactive {
                expected_activity_counter,
                expected_supervisor_settings_epoch,
                supervisor_settings_rx,
                summary_prompt,
                max_summary_bytes,
                accepted: accepted_tx,
                reply: reply_tx,
            })
            .is_err()
        {
            return CompactionStart::Closed;
        }
        match accepted_rx.await {
            Ok(Ok(())) => CompactionStart::Started(reply_rx),
            Ok(Err(error)) => CompactionStart::Rejected(error),
            Err(_) => CompactionStart::Closed,
        }
    }

    /// Resolves once the running turn has stopped. See
    /// [`AgentCommand::BeginReplacement`].
    pub(crate) async fn begin_replacement(&self) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        let _ = self.tx.send(AgentCommand::BeginReplacement { reply });
        result
            .await
            .map_err(|_| "The agent stopped before it could be replaced".to_owned())?
    }

    pub(crate) async fn take_replacement_queue(
        &self,
    ) -> Result<Vec<protocol::QueuedMessageEntry>, String> {
        let (reply, result) = oneshot::channel();
        let _ = self.tx.send(AgentCommand::TakeReplacementQueue { reply });
        result
            .await
            .map_err(|_| "The agent stopped before handing over its queue".to_owned())
    }

    pub(crate) fn set_parent(&self, parent: AgentParent) {
        let _ = self.tx.send(AgentCommand::SetParent { parent });
    }

    pub async fn release_compaction(&self) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ReleaseCompaction { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        reply_rx.await.is_ok()
    }

    pub(crate) async fn compaction_capability(
        &self,
    ) -> Option<crate::backend::BackendCompactionCapability> {
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::ReadCompactionCapability { reply })
            .ok()?;
        received.await.ok()
    }

    pub(crate) async fn requested_compaction_route(
        &self,
        trigger: CompactionTrigger,
    ) -> Result<protocol::RequestedCompactionRoute, String> {
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::ReadRequestedCompactionRoute { trigger, reply })
            .map_err(|_| "agent stopped before compaction route was read".to_owned())?;
        received
            .await
            .map_err(|_| "agent stopped before compaction route was read".to_owned())?
    }

    pub(crate) async fn request_context_compaction(
        &self,
        trigger: CompactionTrigger,
        focus: Option<String>,
        barrier_timeout: Duration,
    ) -> Result<CompactionOperationId, String> {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return Err("agent is not accepting input".to_owned());
        }
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::RequestContextCompaction {
                trigger,
                focus,
                barrier_timeout,
                inactivity_gate: None,
                reply,
            })
            .map_err(|_| "agent stopped before compaction was admitted".to_owned())?;
        received
            .await
            .map_err(|_| "agent stopped before compaction was admitted".to_owned())?
    }

    pub(crate) async fn request_context_compaction_if_inactive(
        &self,
        expected_activity_counter: u64,
        expected_supervisor_settings_epoch: u64,
        supervisor_settings_rx: watch::Receiver<crate::host::SupervisorSettingsSignal>,
        barrier_timeout: Duration,
    ) -> Result<CompactionOperationId, String> {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return Err("agent is not accepting input".to_owned());
        }
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::RequestContextCompaction {
                trigger: CompactionTrigger::SupervisorRequested,
                focus: None,
                barrier_timeout,
                inactivity_gate: Some((
                    expected_activity_counter,
                    expected_supervisor_settings_epoch,
                    supervisor_settings_rx,
                )),
                reply,
            })
            .map_err(|_| "agent stopped before compaction was admitted".to_owned())?;
        received
            .await
            .map_err(|_| "agent stopped before compaction was admitted".to_owned())?
    }

    pub(crate) async fn schedule_project_move(
        &self,
        movement: ScheduledProjectMove,
    ) -> Result<(), String> {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return Err("Wait until the agent is ready before moving it".to_owned());
        }
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::ScheduleProjectMove { movement, reply })
            .map_err(|_| "Agent stopped before entry was scheduled".to_owned())?;
        received
            .await
            .map_err(|_| "Agent stopped before entry was admitted".to_owned())?
    }

    pub(crate) async fn detach_project(
        &self,
        project_id: protocol::ProjectId,
    ) -> Result<AgentStartPayload, String> {
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::DetachProject { project_id, reply })
            .map_err(|_| "Agent stopped before project detachment".to_owned())?;
        received
            .await
            .map_err(|_| "Agent stopped before completing project detachment".to_owned())
    }

    pub(crate) async fn move_native_project(
        &self,
        project_id: Option<protocol::ProjectId>,
        roots: Vec<String>,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::MoveNativeProject {
                project_id,
                roots,
                reply,
            })
            .map_err(|_| "Native child stopped during project entry".to_owned())?;
        result
            .await
            .map_err(|_| "Native child project entry ended without an outcome".to_owned())?
    }

    pub async fn move_to_project(
        &self,
        project_id: Option<protocol::ProjectId>,
        destination: Option<protocol::Project>,
        roots: Vec<String>,
    ) -> Result<AgentStartPayload, String> {
        if !self.accepting_input.load(Ordering::SeqCst) {
            return Err("Wait until the agent is ready before moving it".to_owned());
        }
        let (reply, received) = oneshot::channel();
        self.tx
            .send(AgentCommand::MoveToProject {
                project_id,
                destination,
                roots,
                reply,
            })
            .map_err(|_| "Agent stopped before moving".to_owned())?;
        received
            .await
            .map_err(|_| "Agent stopped before completing the move".to_owned())?
    }

    pub async fn set_name(&self, name: String) -> Option<bool> {
        self.set_name_with_persistence(name, InitialAgentAliasPersistence::User)
            .await
    }

    async fn set_name_with_persistence(
        &self,
        name: String,
        persistence: InitialAgentAliasPersistence,
    ) -> Option<bool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::SetName {
                name,
                persistence,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    pub async fn apply_generated_name(&self, result: Result<String, String>) -> Option<bool> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ApplyGeneratedName {
                result,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    async fn wait_for_startup_completion(&self) -> Result<SessionId, StartupFailure> {
        let mut completion = self.startup_completion.clone();
        loop {
            if let Some(result) = completion.borrow_and_update().clone() {
                return result;
            }
            completion
                .changed()
                .await
                .map_err(|_| StartupFailure::CompletionUnavailable)?;
        }
    }

    pub(crate) async fn wait_for_tychat_startup(&self) -> Result<SessionId, StartupFailure> {
        #[cfg(feature = "test-support")]
        if let Some(gate) = &self.resume_readiness_test_gate {
            gate.settling.cancelled().await;
        }
        let completion = self.wait_for_startup_completion();
        tokio::pin!(completion);
        let result = std::future::poll_fn(|context| {
            let result = std::future::Future::poll(completion.as_mut(), context);
            #[cfg(feature = "test-support")]
            if let Some(gate) = &self.resume_readiness_test_gate
                && !gate.observed.is_cancelled()
            {
                gate.observed.cancel();
            }
            result
        })
        .await;
        tracing::info!(session_present = result.is_ok(), failure = ?result.as_ref().err(),
            "Tychat startup completion observed");
        result
    }

    pub(crate) async fn deliver_tychat(
        &self,
        message: protocol::TychatOwnerMessage,
    ) -> Result<protocol::TychatDeliveryReceipt, String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::TychatDeliver {
                message,
                after_interrupt: false,
                reply,
            })
            .map_err(|_| "Tychat agent closed")?;
        result
            .await
            .map_err(|_| "Tychat delivery was not acknowledged".to_owned())?
    }

    pub(crate) async fn human_input_accepted(
        &self,
        id: protocol::HumanInputId,
        config: crate::self_improvement::ConfigHandle,
    ) -> Result<bool, String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::HumanInputAccepted { id, config, reply })
            .map_err(|_| "Agent mailbox is closed".to_owned())?;
        result
            .await
            .map_err(|_| "Agent stopped before answering".to_owned())?
    }

    pub(crate) async fn send_tychat(&self, text: String) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::TychatSend { text, reply })
            .map_err(|_| "Tychat agent closed")?;
        result
            .await
            .map_err(|_| "Tychat message was not acknowledged".to_owned())?
    }

    pub(crate) async fn apply_tychat_settings(
        &self,
        values: SessionSettingsValues,
    ) -> Result<bool, String> {
        let (reply, result) = oneshot::channel();
        self.tx
            .send(AgentCommand::TychatSettings { values, reply })
            .map_err(|_| "Tychat agent closed")?;
        result
            .await
            .map_err(|_| "Tychat settings were not acknowledged".to_owned())?
    }

    pub fn snapshot(&self) -> AgentStartPayload {
        self.start.borrow().clone()
    }

    pub async fn read_output(&self, after_seq: Option<u64>, limit: usize) -> Option<Vec<Envelope>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ReadOutput {
                after_seq,
                limit,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    pub async fn read_latest_output(&self) -> Option<Result<AgentControlOutput, String>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ReadLatestOutput { reply: reply_tx })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    pub async fn fetch_session_history(
        &self,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Option<SessionHistoryWindow> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::FetchSessionHistory {
                before_seq,
                limit,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    pub async fn read_activity_history(
        &self,
        after_seq: Option<u64>,
        max_events: usize,
        max_bytes: usize,
    ) -> Option<AgentActivityHistorySnapshot> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ReadActivityHistory {
                after_seq,
                max_events,
                max_bytes,
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    pub(crate) fn accounting_is_settled(&self) -> bool {
        self.actor_finished() || self.final_usage.borrow().is_some()
    }

    pub(crate) async fn mark_accounting_session_shared(&self) -> Result<(), String> {
        let (reply, receiver) = oneshot::channel();
        self.tx
            .send(AgentCommand::MarkAccountingSessionShared { reply })
            .map_err(|_| "Accounting owner is no longer running".to_owned())?;
        receiver
            .await
            .map_err(|_| "Accounting ownership acknowledgement was lost".to_owned())?
    }

    pub(crate) async fn read_usage_snapshot(&self) -> Option<AgentUsageSnapshot> {
        if self.actor_finished() {
            return self.final_usage.borrow().clone();
        }
        // Pending native startup cannot serve the usage mailbox yet. It has
        // not published accounting/timing observations, not a measured zero.
        let unavailable = match self.startup_completion.borrow().as_ref() {
            None => Some(TaskTokenUsageUnavailableReason::AgentStarting),
            Some(Err(_)) => Some(TaskTokenUsageUnavailableReason::AgentUnavailable),
            Some(Ok(_)) => None,
        };
        if let Some(reason) = unavailable {
            return Some(AgentUsageSnapshot {
                accounting: protocol::TaskUsageAccounting {
                    observed: reason == TaskTokenUsageUnavailableReason::AgentStarting
                        && self.initial_usage_generation > 0,
                    generation: self.initial_usage_generation,
                    ..Default::default()
                },
                observation: protocol::TaskUsageObservation::Unobserved,
                native_usage: None,
                navigation: protocol::TaskUsageNavigation::LiveAgent,
                parent_session_id: None,
                timing: Default::default(),
                start: self.snapshot(),
                usage: TaskTokenUsageScope::Unavailable { reason },
                model: None,
            });
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ReadUsageSnapshot {
                reply: UsageSnapshotReply {
                    sender: reply_tx,
                    #[cfg(feature = "test-support")]
                    pending: PendingUsageReadForTest::new(self.pending_usage_reads.clone()),
                },
            })
            .is_err()
        {
            return None;
        }
        reply_rx.await.ok()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn pending_usage_reads_for_test(&self) -> watch::Receiver<usize> {
        self.pending_usage_reads.subscribe()
    }

    pub async fn interrupt(&self) -> InterruptOutcome {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::Interrupt { reply: reply_tx })
            .is_err()
        {
            return InterruptOutcome::NotRunning;
        }
        reply_rx.await.unwrap_or(InterruptOutcome::NotRunning)
    }

    pub async fn cancel_background_task(
        &self,
        tool_call_id: &str,
    ) -> crate::backend::CancelBackgroundTaskOutcome {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::CancelBackgroundTask {
                tool_call_id: tool_call_id.to_owned(),
                reply: reply_tx,
            })
            .is_err()
        {
            return crate::backend::CancelBackgroundTaskOutcome::NotTracked;
        }
        reply_rx
            .await
            .unwrap_or(crate::backend::CancelBackgroundTaskOutcome::NotTracked)
    }

    pub async fn prepare_restart(&self) {
        self.accepting_input.store(false, Ordering::SeqCst);
        self.closing.store(true, Ordering::SeqCst);
        self.actor_status.prepare_restart().await;
    }

    pub async fn stop_for_restart(&self) -> Result<AgentUsageSnapshot, String> {
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = self.diagnostics.slot, phase = ?AccountingDiagnosticPhase::StopRequested);
        self.prepare_restart().await;
        let (reply, done) = oneshot::channel();
        let command_sent = self.tx.send(AgentCommand::StopForRestart { reply }).is_ok();
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = self.diagnostics.slot, phase = ?AccountingDiagnosticPhase::StopDispatched, command_sent);
        let acknowledged = command_sent && done.await.is_ok();
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(),
            accounting_actor = self.diagnostics.slot,
            phase = ?AccountingDiagnosticPhase::StopSettled,
            termination = ?*self.diagnostics.termination.borrow(),
            command_sent,
            acknowledged,
            actor_finished = self.actor_finished(),
            checkpoint_present = self.final_usage.borrow().is_some(),
            "agent restart stop settled"
        );
        self.final_usage_snapshot()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn install_close_return_gate(
        &self,
        gate: Arc<crate::host::SpawnOperationTestGateInner>,
    ) -> Result<(), String> {
        self.close_return_test_gate
            .set(gate)
            .map_err(|_| "Close return gate is already installed".to_owned())
    }

    async fn wait_actor_termination(&self) -> Result<ActorTermination, String> {
        self.diagnostics
            .termination
            .clone()
            .wait_for(|termination| *termination != ActorTermination::Running)
            .await
            .map(|termination| *termination)
            .map_err(|_| "Actor termination owner stopped without completion".to_owned())
    }

    pub(crate) async fn wait_for_termination(&self) -> Result<(), String> {
        match self.wait_actor_termination().await? {
            ActorTermination::Returned => Ok(()),
            ActorTermination::Dropped => {
                Err("Agent teardown was cancelled after close admission".to_owned())
            }
            ActorTermination::Unwinding => {
                Err("Agent teardown panicked after close admission".to_owned())
            }
            ActorTermination::Running => {
                Err("Actor termination observation was inconsistent".to_owned())
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn wait_termination_for_test(&self) {
        self.wait_actor_termination()
            .await
            .expect("actor termination observation");
    }

    pub fn actor_finished(&self) -> bool {
        self.actor_abort.is_finished()
    }

    pub fn kill_for_restart(&self) {
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = self.diagnostics.slot,
            phase = ?AccountingDiagnosticPhase::CancellationRequested, checkpoint_present = self.final_usage.borrow().is_some());
        self.processes.kill_all();
        self.actor_abort.abort();
    }

    pub(crate) async fn retry_close_recovery(&self) {
        self.actor_status.withdraw_recovery().await;
    }

    pub(crate) async fn close_persistence_result(&self) -> Result<(), String> {
        match self.actor_status.snapshot().await.close_recovery_error {
            Some(error) => Err(format!("Cannot persist agent recovery: {error}")),
            None => Ok(()),
        }
    }

    pub(crate) fn published_final_usage(&self) -> Option<AgentUsageSnapshot> {
        self.final_usage.borrow().clone()
    }

    pub(crate) fn final_usage_snapshot(&self) -> Result<AgentUsageSnapshot, String> {
        self.final_usage.borrow().clone().ok_or_else(|| {
            tracing::error!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(),
                accounting_actor = self.diagnostics.slot,
                phase = ?AccountingDiagnosticPhase::CheckpointMissing,
                termination = ?*self.diagnostics.termination.borrow(),
                actor_finished = self.actor_finished(),
                checkpoint_channel_closed = self.final_usage.has_changed().is_err(),
                "required final task accounting checkpoint is absent"
            );
            "The actor ended without a final task accounting checkpoint; durable observations were not replaced".to_owned()
        })
    }

    pub async fn close(&self) -> bool {
        let started = std::time::Instant::now();
        tracing::info!(target: "server::agent_close", accounting_actor = self.diagnostics.slot, "actor close requested");
        self.begin_closing();
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::Close { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        let acknowledged = reply_rx.await.is_ok();
        tracing::info!(target: "server::agent_close", accounting_actor = self.diagnostics.slot, elapsed_ms = started.elapsed().as_millis(), acknowledged, runtime = ?tokio::runtime::Handle::current().runtime_flavor(), "actor close reply received");
        acknowledged
    }

    #[cfg(feature = "test-support")]
    pub async fn force_backend_shutdown_for_conformance(&self) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::ForceBackendShutdownForConformance { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    /// Test support: the live mock backend's control handle, or `None` when
    /// this agent has no running mock backend.
    #[cfg(feature = "test-support")]
    pub async fn mock_control(&self) -> Option<crate::backend::mock::MockControl> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(AgentCommand::ReadMockControl { reply: reply_tx })
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    pub(crate) fn begin_attach(&self, mut stream: Stream) -> Option<AgentAttachment> {
        stream.register_bootstrap();
        let (reply, completed) = oneshot::channel();
        let (admitted, admission) = oneshot::channel();
        self.tx
            .send(AgentCommand::Attach(PendingAgentAttach {
                stream,
                reply,
                admitted: Some(admitted),
                actor: self.tx.clone(),
            }))
            .ok()?;
        Some(AgentAttachment {
            completed,
            admitted: admission,
        })
    }

    pub async fn attach(&self, stream: Stream) -> bool {
        let Some(reply_rx) = self.begin_attach(stream) else {
            return false;
        };
        reply_rx.completed.await.unwrap_or(false)
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone, Default)]
struct ResumeReadinessTestGate {
    settling: tokio_util::sync::CancellationToken,
    observed: tokio_util::sync::CancellationToken,
    release: tokio_util::sync::CancellationToken,
}

#[cfg(feature = "test-support")]
pub struct InstalledResumeReadinessTestGate(ResumeReadinessTestGate);

#[cfg(feature = "test-support")]
impl InstalledResumeReadinessTestGate {
    pub async fn wait_until_settling(&self) {
        self.0.settling.cancelled().await;
    }

    pub async fn wait_until_observed(&self) {
        self.0.observed.cancelled().await;
    }

    pub fn release(&self) {
        self.0.release.cancel();
    }
}

#[cfg(feature = "test-support")]
impl Drop for InstalledResumeReadinessTestGate {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(feature = "test-support")]
fn resume_readiness_test_gates()
-> &'static std::sync::Mutex<HashMap<String, ResumeReadinessTestGate>> {
    static GATES: std::sync::OnceLock<std::sync::Mutex<HashMap<String, ResumeReadinessTestGate>>> =
        std::sync::OnceLock::new();
    GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
pub(crate) fn install_resume_readiness_test_gate(
    agent_name: String,
) -> InstalledResumeReadinessTestGate {
    let gate = ResumeReadinessTestGate::default();
    let replaced = resume_readiness_test_gates()
        .lock()
        .expect("resume readiness test gate mutex")
        .insert(agent_name, gate.clone());
    assert!(
        replaced.is_none(),
        "resume readiness test gate already installed"
    );
    InstalledResumeReadinessTestGate(gate)
}

#[cfg(feature = "test-support")]
type StartupCompletionTestGates =
    std::sync::Mutex<HashMap<String, Arc<crate::host::SpawnOperationTestGateInner>>>;

#[cfg(feature = "test-support")]
type StartupBackendReadyTestGates =
    std::sync::Mutex<HashMap<String, Arc<crate::host::SpawnOperationTestGateInner>>>;

#[cfg(feature = "test-support")]
fn startup_completion_test_gates() -> &'static StartupCompletionTestGates {
    static GATES: std::sync::OnceLock<StartupCompletionTestGates> = std::sync::OnceLock::new();
    GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
fn startup_backend_ready_test_gates() -> &'static StartupBackendReadyTestGates {
    static GATES: std::sync::OnceLock<StartupBackendReadyTestGates> = std::sync::OnceLock::new();
    GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
pub(crate) fn install_startup_completion_test_gate(
    agent_name: String,
    gate: Arc<crate::host::SpawnOperationTestGateInner>,
) {
    let replaced = startup_completion_test_gates()
        .lock()
        .expect("startup completion test gate mutex poisoned")
        .insert(agent_name, gate);
    assert!(
        replaced.is_none(),
        "startup completion test gate already installed"
    );
}

#[cfg(feature = "test-support")]
pub(crate) fn install_startup_backend_ready_test_gate(
    agent_name: String,
    gate: Arc<crate::host::SpawnOperationTestGateInner>,
) {
    let replaced = startup_backend_ready_test_gates()
        .lock()
        .expect("startup backend-ready test gate mutex poisoned")
        .insert(agent_name, gate);
    assert!(
        replaced.is_none(),
        "startup backend-ready test gate already installed"
    );
}

#[cfg(feature = "test-support")]
fn non_cancellable_startup_test_agents() -> &'static std::sync::Mutex<HashSet<String>> {
    static AGENTS: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::OnceLock::new();
    AGENTS.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// Starts the named agent as a backend whose startup workers outlive a drop
/// of the startup future.
#[cfg(feature = "test-support")]
pub(crate) fn install_non_cancellable_startup_test_agent(agent_name: String) {
    non_cancellable_startup_test_agents()
        .lock()
        .expect("non-cancellable startup test mutex poisoned")
        .insert(agent_name);
}

#[cfg(feature = "test-support")]
fn startup_is_non_cancellable_for_test(agent_name: &str) -> bool {
    non_cancellable_startup_test_agents()
        .lock()
        .expect("non-cancellable startup test mutex poisoned")
        .contains(agent_name)
}

#[cfg(feature = "test-support")]
async fn wait_for_startup_completion_test_gate(agent_name: &str) {
    let gate = startup_completion_test_gates()
        .lock()
        .expect("startup completion test gate mutex poisoned")
        .get(agent_name)
        .cloned();
    if let Some(gate) = gate {
        eprintln!("TYDE STARTUP PRE-READY GATE ENTER name={agent_name}");
        crate::host::wait_for_spawn_operation_test_gate_inner(&gate).await;
        eprintln!("TYDE STARTUP PRE-READY GATE RELEASE name={agent_name}");
        startup_completion_test_gates()
            .lock()
            .expect("startup completion test gate mutex poisoned")
            .remove(agent_name);
    }
}

#[cfg(feature = "test-support")]
async fn wait_for_startup_backend_ready_test_gate(agent_name: &str) {
    let gate = startup_backend_ready_test_gates()
        .lock()
        .expect("startup backend-ready test gate mutex poisoned")
        .get(agent_name)
        .cloned();
    if let Some(gate) = gate {
        eprintln!("TYDE STARTUP READY GATE ENTER name={agent_name}");
        crate::host::wait_for_spawn_operation_test_gate_inner(&gate).await;
        eprintln!("TYDE STARTUP READY GATE RELEASE name={agent_name}");
        startup_backend_ready_test_gates()
            .lock()
            .expect("startup backend-ready test gate mutex poisoned")
            .remove(agent_name);
    }
}

#[cfg(feature = "test-support")]
fn notify_startup_name_stashed_test_gate(agent_name: &str) {
    let gate = startup_completion_test_gates()
        .lock()
        .expect("startup completion test gate mutex poisoned")
        .get(agent_name)
        .cloned();
    if let Some(gate) = gate {
        crate::host::notify_spawn_operation_test_gate_inner(&gate);
    }
}

#[cfg(feature = "test-support")]
type ResumeQueueDispatchTestGates =
    std::sync::Mutex<HashMap<String, Arc<crate::host::SpawnOperationTestGateInner>>>;

#[cfg(feature = "test-support")]
fn resume_queue_dispatch_test_gates() -> &'static ResumeQueueDispatchTestGates {
    static GATES: std::sync::OnceLock<ResumeQueueDispatchTestGates> = std::sync::OnceLock::new();
    GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
pub(crate) fn install_resume_queue_dispatch_test_gate(
    agent_name: String,
    gate: Arc<crate::host::SpawnOperationTestGateInner>,
) {
    let replaced = resume_queue_dispatch_test_gates()
        .lock()
        .expect("resume queue dispatch test gate mutex poisoned")
        .insert(agent_name, gate);
    assert!(
        replaced.is_none(),
        "resume queue dispatch test gate already installed"
    );
}

#[cfg(feature = "test-support")]
async fn wait_for_resume_queue_dispatch_test_gate(agent_name: &str) {
    let gate = resume_queue_dispatch_test_gates()
        .lock()
        .expect("resume queue dispatch test gate mutex poisoned")
        .get(agent_name)
        .cloned();
    if let Some(gate) = gate {
        crate::host::wait_for_spawn_operation_test_gate_inner(&gate).await;
        resume_queue_dispatch_test_gates()
            .lock()
            .expect("resume queue dispatch test gate mutex poisoned")
            .remove(agent_name);
    }
}

#[cfg(not(feature = "test-support"))]
async fn wait_for_resume_queue_dispatch_test_gate(_agent_name: &str) {}

#[cfg(feature = "test-support")]
fn restart_continuation_dispatch_test_gates() -> &'static ResumeQueueDispatchTestGates {
    static GATES: std::sync::OnceLock<ResumeQueueDispatchTestGates> = std::sync::OnceLock::new();
    GATES.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(feature = "test-support")]
pub(crate) fn install_restart_continuation_dispatch_test_gate(
    agent_name: String,
    gate: Arc<crate::host::SpawnOperationTestGateInner>,
) {
    let replaced = restart_continuation_dispatch_test_gates()
        .lock()
        .expect("restart continuation dispatch test gate mutex poisoned")
        .insert(agent_name, gate);
    assert!(
        replaced.is_none(),
        "restart continuation dispatch test gate already installed"
    );
}

#[cfg(feature = "test-support")]
async fn wait_for_restart_continuation_dispatch_test_gate(agent_name: &str) {
    let gate = restart_continuation_dispatch_test_gates()
        .lock()
        .expect("restart continuation dispatch test gate mutex poisoned")
        .remove(agent_name);
    if let Some(gate) = gate {
        crate::host::wait_for_spawn_operation_test_gate_inner(&gate).await;
    }
}

#[cfg(not(feature = "test-support"))]
async fn wait_for_restart_continuation_dispatch_test_gate(_agent_name: &str) {}

#[cfg(feature = "test-support")]
async fn hold_resume_queue_dispatch_boundary(
    agent_name: &str,
    backend: &mut Option<BackendHandle>,
    actor_tx: &mpsc::UnboundedSender<AgentCommand>,
    rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
) -> bool {
    let mut gate = Box::pin(wait_for_resume_queue_dispatch_test_gate(agent_name));
    let mut deferred = Vec::new();
    let mut forced_closed = false;
    let mut rx_open = true;
    loop {
        tokio::select! {
            biased;
            command = rx.recv(), if rx_open => {
                match command {
                    Some(AgentCommand::ForceBackendShutdownForConformance { reply }) => {
                        let closed = if let Some(live_backend) = backend.take() {
                            live_backend.shutdown().await;
                            forced_closed = true;
                            true
                        } else {
                            false
                        };
                        let _ = reply.send(closed);
                    }
                    Some(command) => deferred.push(command),
                    None => rx_open = false,
                }
            }
            () = &mut gate => break,
        }
    }
    for command in deferred {
        let _ = actor_tx.send(command);
    }
    forced_closed
}

#[cfg(not(feature = "test-support"))]
async fn hold_resume_queue_dispatch_boundary(
    _agent_name: &str,
    _backend: &mut Option<BackendHandle>,
    _actor_tx: &mpsc::UnboundedSender<AgentCommand>,
    _rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
) -> bool {
    false
}

enum ActorLifecycle {
    Running,
    Closing,
}

pub(crate) struct GenerateAgentNameRequest {
    pub backend_kind: BackendKind,
    pub prompt: String,
    pub session_settings: Option<SessionSettingsValues>,
    pub use_mock_backend: bool,
    pub capacity_tx: HostCapacityTx,
}

pub(crate) struct GenerateAgentActivitySummaryRequest {
    pub summary_agent_id: AgentId,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub rendered_history: String,
    pub previous_summary: Option<String>,
    pub source_from_seq: Option<u64>,
    pub source_through_seq: Option<u64>,
    pub session_settings: Option<SessionSettingsValues>,
    pub use_mock_backend: bool,
    pub capacity_tx: HostCapacityTx,
}

struct PrepareContextFallbackRequest {
    backend_kind: BackendKind,
    workspace_roots: Vec<String>,
    logical_session_id: SessionId,
    transcript_store: TranscriptStore,
    transcript_high_water: u64,
    requested_focus: Option<String>,
    spawn_config: BackendSpawnConfig,
    use_mock_backend: bool,
    capacity_tx: HostCapacityTx,
    backend_storage: crate::backend::BackendStorage,
}

/// Starts one Tyde naming-helper turn. A backend may satisfy that turn with
/// one or more provider calls; Hermes, for example, continues internally after
/// `finish_reason=length`. Tyde does not add a naming retry on top of that
/// backend-owned 1..N call sequence.
pub(crate) async fn generate_agent_name(
    request: GenerateAgentNameRequest,
) -> Result<String, String> {
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return Ok(IMAGE_ONLY_AGENT_NAME.to_string());
    }

    if request.use_mock_backend {
        if prompt.contains("__mock_async_generated_name__") {
            return Ok("Generated Async Name".to_owned());
        }
        return generate_mock_name(prompt);
    }

    let name_prompt = build_name_generation_prompt(prompt);
    let result = run_helper_text_turn(HelperTextTurn {
        label: "agent name generator",
        backend_kind: request.backend_kind,
        session_settings: request.session_settings,
        capacity_tx: request.capacity_tx,
        prompt: name_prompt.clone(),
    })
    .await
    .and_then(|text| sanitize_generated_agent_name(&text));
    if let Err(err) = &result {
        tracing::warn!(
            backend_kind = ?request.backend_kind,
            cost_hint = ?SpawnCostHint::Low,
            prompt = %prompt,
            name_prompt = %name_prompt,
            error = %err,
            "agent name generator failed"
        );
    }
    result
}

pub(crate) struct HelperTextTurn {
    pub label: &'static str,
    pub backend_kind: BackendKind,
    pub session_settings: Option<SessionSettingsValues>,
    pub capacity_tx: HostCapacityTx,
    pub prompt: String,
}

/// Runs one low-cost, tool-less inference turn in an isolated workspace and
/// returns the assistant's raw final text.
pub(crate) async fn run_helper_text_turn(turn: HelperTextTurn) -> Result<String, String> {
    let mut spawn_config = agent_name_generation_spawn_config(turn.session_settings);
    let isolated_workspace = tempfile::tempdir()
        .map_err(|err| format!("failed to create isolated {} workspace: {err}", turn.label))?;
    let workspace_roots = vec![isolated_workspace.path().to_string_lossy().into_owned()];
    let initial_input = SendMessagePayload {
        message: turn.prompt,
        images: None,
        origin: None,
        tool_response: None,
    };
    let helper_agent_id = AgentId(Uuid::new_v4().to_string());
    let (host_sub_agent_spawn_tx, _host_sub_agent_spawn_rx) = mpsc::unbounded_channel();
    spawn_config.subagent_emitter = Some(Arc::new(
        HostSubAgentEmitterContext {
            host_sub_agent_spawn_tx,
            capacity_tx: turn.capacity_tx,
        }
        .emitter(helper_agent_id),
    ));
    let (_backend, mut events, _session_id) = spawn_backend(
        false,
        turn.backend_kind,
        workspace_roots,
        spawn_config,
        initial_input,
    )
    .await
    .map_err(|err| {
        format!(
            "{} failed to start for backend {:?}: {}",
            turn.label, turn.backend_kind, err
        )
    })?;
    collect_helper_text_events(&mut events, turn.label).await
}

pub(crate) fn agent_name_generation_spawn_config(
    session_settings: Option<SessionSettingsValues>,
) -> BackendSpawnConfig {
    BackendSpawnConfig {
        execution_mode: BackendExecutionMode::InferenceOnly,
        context_bootstrap: false,
        cost_hint: Some(SpawnCostHint::Low),
        custom_agent_id: None,
        startup_mcp_servers: Vec::new(),
        session_settings,
        provider_version: None,
        backend_storage: crate::backend::BackendStorage::default(),
        backend_config: Default::default(),
        acp_agent: None,
        subagent_emitter: None,
        mock_launch: None,
        resolved_spawn_config: customization::ResolvedSpawnConfig::inference_only(),
    }
}

pub(crate) async fn send_usage_wakeup(
    #[cfg(feature = "test-support")] host: &crate::host::HostHandle,
    target: &crate::usage_wakeup::WakeupTarget,
    config: BackendSpawnConfig,
    use_mock_backend: bool,
) -> Result<(), String> {
    let workspace = tempfile::tempdir()
        .map_err(|error| format!("Cannot create isolated usage wake-up workspace: {error}"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let (backend, mut events, _) = tokio::time::timeout_at(
        deadline,
        spawn_backend(
            use_mock_backend,
            target.backend_kind,
            vec![workspace.path().to_string_lossy().into_owned()],
            config.clone(),
            SendMessagePayload {
                message: "hi".to_owned(),
                images: None,
                origin: None,
                tool_response: None,
            },
        ),
    )
    .await
    .map_err(|_| "Usage wake-up startup timed out".to_owned())??;
    #[cfg(feature = "test-support")]
    if let Some(control) = backend.mock_control() {
        host.record_usage_wakeup_launch_for_test(crate::host::UsageWakeupLaunchForTest {
            backend_kind: target.backend_kind,
            config,
            control,
        })
        .await;
    }
    let result = tokio::time::timeout_at(deadline, async {
        let mut answered = false;
        let mut output_bytes = 0;
        for _ in 0..512 {
            let Some(event) = events.recv().await else {
                return Err("Usage wake-up ended without completing its turn".to_owned());
            };
            match event {
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, MessageSender::Error) =>
                {
                    return Err(message.content);
                }
                ChatEvent::ToolRequest(_) => {
                    return Err("Usage wake-up requested a tool".to_owned());
                }
                ChatEvent::StreamDelta(delta) | ChatEvent::StreamReasoningDelta(delta) => {
                    output_bytes += delta.text.len();
                    if output_bytes > 4096 {
                        return Err("Usage wake-up exceeded its response budget".to_owned());
                    }
                }
                ChatEvent::RetryAttempt(_) | ChatEvent::OperationCancelled(_) => {
                    return Err("Usage wake-up was cancelled or attempted a retry".to_owned());
                }
                ChatEvent::StreamEnd(end)
                    if matches!(end.message.sender, MessageSender::Assistant { .. }) =>
                {
                    if !end.message.tool_calls.is_empty() {
                        return Err("Usage wake-up attempted a tool call".to_owned());
                    }
                    if end.message.content.len() > 4096 {
                        return Err("Usage wake-up exceeded its response budget".to_owned());
                    }
                    answered |= !end.message.content.trim().is_empty();
                }
                ChatEvent::TypingStatusChanged(false) if answered => return Ok(()),
                _ => {}
            }
        }
        Err("Usage wake-up exceeded its event budget".to_owned())
    })
    .await
    .unwrap_or_else(|_| Err("Usage wake-up timed out".to_owned()));
    tokio::time::timeout(Duration::from_secs(10), backend.shutdown())
        .await
        .map_err(|_| "Usage wake-up cleanup timed out".to_owned())?;
    result
}

pub fn usage_wakeup_spawn_config(
    settings: SessionSettingsValues,
    storage: crate::backend::BackendStorage,
) -> BackendSpawnConfig {
    let mut config = agent_name_generation_spawn_config(Some(settings));
    // Naming may choose a cheaper model; waking must spend the selected quota.
    config.cost_hint = None;
    config.backend_storage = storage;
    config
}

async fn collect_helper_text_events(
    events: &mut EventStream,
    label: &str,
) -> Result<String, String> {
    let mut streamed_text = String::new();
    // Some backends run session-setup commands before the helper turn, and
    // each command completion emits its own typing false (captured live on
    // the Tycode wire: SetRootAgent produces typing true → RootAgentChanged →
    // typing false before the prompt turn starts). Typing false only means
    // "turn completed without a response" once the turn itself has produced a
    // message or stream frame; earlier ones are setup noise. A backend that
    // never produces either is bounded by the caller's timeout rather than
    // misread here.
    let mut turn_started = false;
    while let Some(event) = events.recv().await {
        match event {
            ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::Error) => {
                return Err(message.content);
            }
            ChatEvent::MessageAdded(_) | ChatEvent::StreamStart(_) => {
                turn_started = true;
            }
            ChatEvent::StreamDelta(delta) => {
                turn_started = true;
                streamed_text.push_str(&delta.text);
            }
            ChatEvent::StreamEnd(data) => {
                turn_started = true;
                let final_content = data.message.content;
                let candidate = if final_content.trim().is_empty() {
                    std::mem::take(&mut streamed_text)
                } else {
                    final_content
                };
                if candidate.trim().is_empty() {
                    continue;
                }
                return Ok(candidate);
            }
            ChatEvent::TypingStatusChanged(false) if turn_started => {
                return Err(format!(
                    "{label} turn completed before producing a final response"
                ));
            }
            _ => {}
        }
    }

    Err(format!("{label} ended before producing a final response"))
}

pub(crate) async fn generate_agent_activity_summary(
    request: GenerateAgentActivitySummaryRequest,
) -> Result<AgentActivitySummary, String> {
    let rendered_history = request.rendered_history.trim();
    if rendered_history.is_empty() {
        return Err("activity summary input was empty".to_owned());
    }

    if request.use_mock_backend {
        return generate_mock_activity_summary(request);
    }

    let prompt =
        build_activity_summary_prompt(rendered_history, request.previous_summary.as_deref());
    let logged_prompt_len = prompt.len();
    let target_workspace_root_count = request.workspace_roots.len();
    let mut spawn_config = agent_name_generation_spawn_config(request.session_settings.clone());
    let initial_input = SendMessagePayload {
        message: prompt,
        images: None,
        origin: None,
        tool_response: None,
    };
    let (host_sub_agent_spawn_tx, _host_sub_agent_spawn_rx) = mpsc::unbounded_channel();
    let isolated_workspace = tempfile::tempdir()
        .map_err(|err| format!("failed to create isolated activity summary workspace: {err}"))?;
    let workspace_roots = vec![isolated_workspace.path().to_string_lossy().into_owned()];
    spawn_config.subagent_emitter = Some(Arc::new(
        HostSubAgentEmitterContext {
            host_sub_agent_spawn_tx,
            capacity_tx: request.capacity_tx.clone(),
        }
        .emitter(request.summary_agent_id.clone()),
    ));
    let (_backend, mut events, _session_id) = match spawn_backend(
        false,
        request.backend_kind,
        workspace_roots,
        spawn_config,
        initial_input,
    )
    .await
    {
        Ok(result) => result,
        Err(err) => {
            return Err(format!(
                "agent activity summary generator failed to start for backend {:?}: {}",
                request.backend_kind, err
            ));
        }
    };

    collect_agent_activity_summary_events(
        &request,
        &mut events,
        logged_prompt_len,
        target_workspace_root_count,
    )
    .await
}

async fn prepare_context_fallback(
    request: PrepareContextFallbackRequest,
) -> Result<PreparedContextFallback, String> {
    wait_for_context_fallback_test_gate(&request.logical_session_id).await;
    let rendered_transcript = load_authoritative_compaction_transcript(
        &request.transcript_store,
        &request.logical_session_id,
        request.transcript_high_water,
    )
    .await?;
    let before_messages = rendered_transcript
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count() as u64;
    let summary = generate_fallback_compaction_summary(
        request.backend_kind,
        rendered_transcript,
        request.requested_focus.as_deref(),
        request.spawn_config.session_settings.clone(),
        request.use_mock_backend,
        request.capacity_tx,
        request.backend_storage.clone(),
    )
    .await?;

    let seed = crate::backend::BackendContextSeed {
        workspace_roots: request.workspace_roots,
        summary,
    };
    let binding = if request.use_mock_backend {
        crate::backend::prepare_mock_compacted_backend_binding(
            request.backend_kind,
            request.spawn_config,
            seed,
        )
        .await
    } else {
        crate::backend::prepare_compacted_backend_binding(
            request.backend_kind,
            request.spawn_config,
            seed,
        )
        .await
    }
    .map_err(|error| error.to_string())?;
    if binding.ready.backend_kind != request.backend_kind
        || binding.ready.provider_session_id != binding.provider_session_id
        || !binding.ready.bootstrap_terminal_seen
        || !binding.ready.provider_idle_seen
        || !binding.ready.replay_or_setup_drained
        || binding.ready.unsafe_activity_observed
    {
        binding.backend.shutdown().await;
        return Err(
            "prepared backend binding did not provide complete readiness evidence".to_owned(),
        );
    }
    Ok(PreparedContextFallback {
        binding,
        metrics: CompactionMetrics {
            before_messages: Some(before_messages),
            after_messages: Some(1),
            messages_summarized: Some(before_messages),
            precomputed: Some(true),
            ..CompactionMetrics::default()
        },
    })
}

async fn load_authoritative_compaction_transcript(
    store: &TranscriptStore,
    session_id: &SessionId,
    high_water: u64,
) -> Result<String, String> {
    if !store.actor_io_enabled() {
        return Err("canonical transcript storage is unavailable".to_owned());
    }
    let session_id = session_id.clone();
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        if !store.is_authoritative(&session_id) {
            return Err("canonical transcript is not authoritative".to_owned());
        }
        let mut rendered = String::new();
        for record in store.load(&session_id)? {
            if record.sequence > high_water
                || !matches!(
                    record.visibility,
                    crate::store::transcript::TranscriptVisibility::Visible
                        | crate::store::transcript::TranscriptVisibility::TimelineMarker
                )
            {
                continue;
            }
            let event = serde_json::to_string(&record.event)
                .map_err(|error| format!("failed to render canonical transcript: {error}"))?;
            rendered.push_str(&event);
            rendered.push('\n');
        }
        if rendered.trim().is_empty() {
            return Err("canonical transcript contains no visible context".to_owned());
        }
        Ok(rendered)
    })
    .await
    .map_err(|error| format!("canonical transcript read task failed: {error}"))?
}

async fn generate_fallback_compaction_summary(
    backend_kind: BackendKind,
    rendered_transcript: String,
    requested_focus: Option<&str>,
    session_settings: Option<SessionSettingsValues>,
    use_mock_backend: bool,
    capacity_tx: HostCapacityTx,
    backend_storage: crate::backend::BackendStorage,
) -> Result<String, String> {
    if use_mock_backend {
        return Ok(format!(
            "Mock compacted context preserving {} canonical transcript bytes.",
            rendered_transcript.len()
        ));
    }
    let focus = requested_focus
        .map(str::trim)
        .filter(|focus| !focus.is_empty())
        .unwrap_or("Preserve the active task, decisions, constraints, and next steps.");
    let prompt = format!(
        "Produce a faithful compacted working-context handoff from the canonical transcript below. \
Return only the handoff, with no preamble. Preserve active tasks, decisions, constraints, exact \
identifiers, unresolved failures, and concrete next steps. Do not call tools. Requested focus: \
{focus}\n\nCanonical transcript:\n{rendered_transcript}"
    );
    let mut spawn_config = agent_name_generation_spawn_config(session_settings);
    spawn_config.backend_storage = backend_storage;
    let initial_input = SendMessagePayload {
        message: prompt,
        images: None,
        origin: None,
        tool_response: None,
    };
    let isolated_workspace = tempfile::tempdir().map_err(|error| {
        format!("failed to create isolated compaction summary workspace: {error}")
    })?;
    let workspace_roots = vec![isolated_workspace.path().to_string_lossy().into_owned()];
    let (host_sub_agent_spawn_tx, _host_sub_agent_spawn_rx) = mpsc::unbounded_channel();
    let summary_agent_id = AgentId(Uuid::new_v4().to_string());
    spawn_config.subagent_emitter = Some(Arc::new(
        HostSubAgentEmitterContext {
            host_sub_agent_spawn_tx,
            capacity_tx,
        }
        .emitter(summary_agent_id),
    ));
    let (_backend, mut events, _session_id) = spawn_backend(
        false,
        backend_kind,
        workspace_roots,
        spawn_config,
        initial_input,
    )
    .await
    .map_err(|error| format!("fallback summary generator failed to start: {error}"))?;
    let collect = async {
        let mut summary = String::new();
        while let Some(event) = events.recv().await {
            match event {
                ChatEvent::StreamDelta(delta) => {
                    push_summary_capped(&mut summary, &delta.text, MAX_COMPACTION_SUMMARY_BYTES);
                }
                ChatEvent::StreamEnd(end) if summary.trim().is_empty() => {
                    push_summary_capped(
                        &mut summary,
                        &end.message.content,
                        MAX_COMPACTION_SUMMARY_BYTES,
                    );
                }
                ChatEvent::MessageAdded(message)
                    if matches!(message.sender, MessageSender::Error) =>
                {
                    return Err(message.content);
                }
                ChatEvent::ToolRequest(request) => {
                    return Err(format!(
                        "fallback summary generator attempted tool {}",
                        tool_request_label(&request.tool_type)
                    ));
                }
                ChatEvent::TypingStatusChanged(false) if !summary.trim().is_empty() => break,
                _ => {}
            }
        }
        let summary = summary.trim().to_owned();
        if summary.is_empty() {
            Err("fallback summary generator produced no context".to_owned())
        } else {
            Ok(summary)
        }
    };
    tokio::time::timeout(Duration::from_secs(300), collect)
        .await
        .map_err(|_| "fallback summary generator timed out".to_owned())?
}

async fn collect_agent_activity_summary_events(
    request: &GenerateAgentActivitySummaryRequest,
    events: &mut EventStream,
    logged_prompt_len: usize,
    target_workspace_root_count: usize,
) -> Result<AgentActivitySummary, String> {
    let mut streamed_text = String::new();
    let mut stream_delta_count = 0usize;
    let mut chat_event_count = 0usize;
    let mut stream_end_without_usable_text_count = 0usize;
    let mut backend_error: Option<String> = None;
    let mut attempted_tools = Vec::new();
    while let Some(event) = events.recv().await {
        chat_event_count += 1;
        match event {
            ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::Error) => {
                backend_error = Some(message.content);
            }
            ChatEvent::StreamDelta(delta) => {
                stream_delta_count += 1;
                streamed_text.push_str(&delta.text);
            }
            ChatEvent::StreamEnd(data) => {
                let final_content = data.message.content;
                if let Some(text) = sanitize_activity_summary_candidate_text([
                    final_content.as_str(),
                    streamed_text.as_str(),
                ]) {
                    return Ok(AgentActivitySummary {
                        text,
                        generated_at_ms: now_ms(),
                        source_from_seq: request.source_from_seq,
                        source_through_seq: request.source_through_seq,
                    });
                }
                stream_end_without_usable_text_count =
                    stream_end_without_usable_text_count.saturating_add(1);
                let attempted_tool_labels =
                    activity_summary_attempted_tool_labels(&attempted_tools);
                tracing::debug!(
                    summary_agent_id = %request.summary_agent_id,
                    backend_kind = ?request.backend_kind,
                    cost_hint = ?SpawnCostHint::Low,
                    prompt_len = logged_prompt_len,
                    target_workspace_root_count,
                    chat_event_count,
                    stream_delta_count,
                    stream_end_without_usable_text_count,
                    final_content_len = final_content.len(),
                    streamed_text_len = streamed_text.len(),
                    backend_error = ?backend_error.as_deref(),
                    attempted_tool_count = attempted_tools.len(),
                    attempted_tools = %attempted_tool_labels,
                    "agent activity summary generator stream segment ended without usable assistant text"
                );
            }
            ChatEvent::ToolRequest(requested_tool) => {
                let tool_name = tool_request_label(&requested_tool.tool_type).to_string();
                let tool_call_id = requested_tool.tool_call_id;
                tracing::warn!(
                    summary_agent_id = %request.summary_agent_id,
                    backend_kind = ?request.backend_kind,
                    tool_name = %tool_name,
                    tool_call_id = %tool_call_id,
                    "activity summary generator attempted a tool call; ignoring and continuing"
                );
                attempted_tools.push(ActivitySummaryToolAttempt {
                    tool_name,
                    tool_call_id,
                });
            }
            _ => {}
        }
    }

    if let Some(text) = sanitize_activity_summary_candidate_text([streamed_text.as_str()]) {
        return Ok(AgentActivitySummary {
            text,
            generated_at_ms: now_ms(),
            source_from_seq: request.source_from_seq,
            source_through_seq: request.source_through_seq,
        });
    }

    let attempted_tool_labels = activity_summary_attempted_tool_labels(&attempted_tools);
    tracing::warn!(
        summary_agent_id = %request.summary_agent_id,
        backend_kind = ?request.backend_kind,
        cost_hint = ?SpawnCostHint::Low,
        prompt_len = logged_prompt_len,
        target_workspace_root_count,
        chat_event_count,
        stream_delta_count,
        stream_end_without_usable_text_count,
        backend_error = ?backend_error.as_deref(),
        attempted_tool_count = attempted_tools.len(),
        attempted_tools = %attempted_tool_labels,
        "agent activity summary generator ended without usable assistant text"
    );
    Err(activity_summary_no_usable_text_error(
        backend_error.as_deref(),
        &attempted_tools,
    ))
}

#[derive(Debug)]
struct ActivitySummaryToolAttempt {
    tool_name: String,
    tool_call_id: String,
}

fn sanitize_activity_summary_candidate_text<'a>(
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    candidates.into_iter().find_map(|candidate| {
        if candidate.trim().is_empty() {
            return None;
        }
        sanitize_activity_summary_text(candidate).ok()
    })
}

fn activity_summary_no_usable_text_error(
    backend_error: Option<&str>,
    attempted_tools: &[ActivitySummaryToolAttempt],
) -> String {
    let mut message =
        "agent activity summary generator produced no usable assistant text".to_owned();
    if let Some(error) = backend_error
        .map(str::trim)
        .filter(|error| !error.is_empty())
    {
        message.push_str(": backend error: ");
        message.push_str(error);
    }
    if !attempted_tools.is_empty() {
        let attempted_tool_labels = activity_summary_attempted_tool_labels(attempted_tools);
        message.push_str("; attempted ");
        message.push_str(&attempted_tools.len().to_string());
        message.push_str(" tool call(s)");
        if !attempted_tool_labels.is_empty() {
            message.push_str(": ");
            message.push_str(&attempted_tool_labels);
        }
    }
    message
}

fn activity_summary_attempted_tool_labels(
    attempted_tools: &[ActivitySummaryToolAttempt],
) -> String {
    attempted_tools
        .iter()
        .map(|attempt| {
            if attempt.tool_call_id.trim().is_empty() {
                attempt.tool_name.clone()
            } else {
                format!("{} ({})", attempt.tool_name, attempt.tool_call_id)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Start `backend_kind` through `Backend::spawn`. The mock stands in for every
/// kind when the host runs on the mock backend.
async fn spawn_backend(
    use_mock_backend: bool,
    backend_kind: BackendKind,
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    initial_input: SendMessagePayload,
) -> BackendSpawnResult {
    if use_mock_backend {
        return spawn_through_trait::<MockBackend>(workspace_roots, config, initial_input).await;
    }
    with_backend_type!(
        backend_kind,
        |B| spawn_through_trait::<B>(workspace_roots, config, initial_input).await,
        removed => Err("Tycode backend has been removed".to_owned())
    )
}

async fn spawn_through_trait<B: Backend>(
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    initial_input: SendMessagePayload,
) -> BackendSpawnResult {
    B::validate_tool_categories(&config.resolved_spawn_config.excluded_tool_categories)?;
    let (backend, events) = B::spawn(workspace_roots, config, initial_input).await?;
    let session_id = Backend::session_id(&backend);
    Ok((Box::new(backend), events, session_id))
}

async fn resume_backend(
    use_mock_backend: bool,
    backend_kind: BackendKind,
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    session_id: SessionId,
) -> BackendResumeResult {
    if use_mock_backend {
        return resume_through_trait::<MockBackend>(workspace_roots, config, session_id).await;
    }
    with_backend_type!(
        backend_kind,
        |B| resume_through_trait::<B>(workspace_roots, config, session_id).await,
        removed => Err("Tycode backend has been removed".to_owned())
    )
}

async fn resume_through_trait<B: Backend>(
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    session_id: SessionId,
) -> BackendResumeResult {
    B::validate_tool_categories(&config.resolved_spawn_config.excluded_tool_categories)?;
    let (backend, events) = B::resume(workspace_roots, config, session_id).await?;
    Ok((Box::new(backend), events))
}

async fn fork_backend(
    use_mock_backend: bool,
    backend_kind: BackendKind,
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    from_session_id: SessionId,
    initial_input: SendMessagePayload,
) -> BackendForkResult {
    if use_mock_backend {
        return fork_through_trait::<MockBackend>(
            workspace_roots,
            config,
            from_session_id,
            initial_input,
        )
        .await;
    }
    with_backend_type!(
        backend_kind,
        |B| fork_through_trait::<B>(workspace_roots, config, from_session_id, initial_input).await,
        removed => Err(BackendStartupError::backend_failed(
            "Tycode backend has been removed",
        ))
    )
}

async fn fork_through_trait<B: Backend>(
    workspace_roots: Vec<String>,
    config: BackendSpawnConfig,
    from_session_id: SessionId,
    initial_input: SendMessagePayload,
) -> BackendForkResult {
    B::validate_tool_categories(&config.resolved_spawn_config.excluded_tool_categories)
        .map_err(BackendStartupError::backend_failed)?;
    let (backend, events) =
        B::fork(workspace_roots, config, from_session_id, initial_input).await?;
    let session_id = Backend::session_id(&backend);
    Ok((Box::new(backend), events, session_id))
}

pub(crate) fn spawn_agent_actor(
    agent_id: AgentId,
    start_tx: watch::Sender<AgentStartPayload>,
    request: ResolvedSpawnRequest,
    runtime: AgentActorRuntimeContext,
) -> (AgentHandle, oneshot::Receiver<Result<SessionId, String>>) {
    let start = start_tx.borrow().clone();
    let AgentActorRuntimeContext {
        resume_checkpoint,
        tychat,
        #[cfg(feature = "test-support")]
        swarm_startup_test_gates,
        startup_admission,
        review_startup_admission,
        session_store,
        transcript_store,
        host_sub_agent_spawn_tx,
        capacity_tx,
        mut supervisor_settings_rx,
        mut lane_keep_working_rx,
        mut usage_limits_rx,
        use_mock_backend: supervisor_use_mock_backend,
        supervisor_compaction_tx,
        session_summary_count_tx,
        review_registry,
        status_handle,
        provider_version,
        backend_storage,
        response_metrics,
    } = runtime;
    let supervisor_capacity_tx = capacity_tx.clone();
    let sub_agent_context = HostSubAgentEmitterContext {
        host_sub_agent_spawn_tx,
        capacity_tx,
    };
    let compaction_capacity_tx = sub_agent_context.capacity_tx.clone();
    let compaction_backend_storage = backend_storage.clone();
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentCommand>();
    // A supervisor follow-up is an ordinary message, so it re-enters through
    // this actor's own mailbox instead of getting a private delivery path.
    let supervisor_kick_tx = tx.clone();
    let accepting_input = Arc::new(AtomicBool::new(false));
    let accepting_input_task = Arc::clone(&accepting_input);
    let closing = Arc::new(AtomicBool::new(false));
    // Session registration precedes replay; only startup_completion admits startup consumers.
    let (session_binding_tx, session_binding_rx) = oneshot::channel();
    let review_recipient = is_review_recipient(start.origin, start.parent_agent_id.as_ref());
    let start_rx = start_tx.subscribe();
    let native_registration = NativeRegistrationState {
        pending: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        owner_start: start_rx.clone(),
        actor: tx.clone(),
    };
    let actor_native_registrations = native_registration.pending.clone();

    let (final_usage_tx, final_usage) = watch::channel(None);
    let (diagnostics, mut termination_guard) = ActorDiagnostics::new(final_usage.clone());
    let accounting_actor = diagnostics.slot;
    #[cfg(feature = "test-support")]
    let close_return_test_gate = Arc::new(std::sync::OnceLock::new());
    #[cfg(feature = "test-support")]
    let actor_close_return_test_gate = Arc::clone(&close_return_test_gate);
    let actor_tx = tx.clone();

    let processes = crate::backend::subprocess::ProcessOwner::default();
    let actor_processes = processes.clone();
    let actor_status = status_handle.clone();
    let (completion_tx, startup_completion) = watch::channel(None);
    let actor_startup_completion = StartupCompletion(completion_tx);
    #[cfg(feature = "test-support")]
    let resume_readiness_test_gate = resume_readiness_test_gates()
        .lock()
        .expect("resume readiness test gate mutex")
        .remove(&start.name);
    #[cfg(feature = "test-support")]
    let actor_resume_readiness_test_gate = resume_readiness_test_gate.clone();
    let initial_usage_generation = u64::from(request.resume_session_id.is_none());
    let actor = async move {
        let ResolvedSpawnRequest {
            parent_session_id,
            restoration,
            backend_kind,
            workspace_roots,
            initial_input,
            cost_hint,
            session_settings,
            session_settings_schema,
            backend_config,
            acp_agent,
            mut resolved_spawn_config,
            resume_session_id,
            fork_from_session_id,
            inherited_history,
            startup_warning,
            startup_failure,
            initial_alias,
            use_mock_backend,
            mock_launch,
            ..
        } = request;
        if (start.parent_agent_id.is_some() || parent_session_id.is_some())
            && crate::backend::capabilities_for_backend_kind(backend_kind)
                .contains(tyde_agent_adapter::BackendCapability::UserQuestionRequests)
            && !resolved_spawn_config
                .excluded_tool_categories
                .contains(&protocol::ToolCategory::AskUser)
        {
            resolved_spawn_config
                .excluded_tool_categories
                .push(protocol::ToolCategory::AskUser);
        }
        resolved_spawn_config.assert_session_policy(startup_failure.is_some());
        let startup_mcp_servers =
            customization::protocol_mcp_servers_to_startup(&resolved_spawn_config.mcp_servers);
        let mut tool_publication = ToolPublication::default();
        let mut current_start = start.clone();
        let session_resumability_config = resolved_spawn_config.clone();
        let workspace_emitter = Arc::new(sub_agent_context.clone().emitter(agent_id.clone()));
        let spawn_config = BackendSpawnConfig {
            execution_mode: BackendExecutionMode::Agent,
            context_bootstrap: false,
            cost_hint,
            custom_agent_id: current_start.custom_agent_id.clone(),
            startup_mcp_servers,
            session_settings,
            provider_version: provider_version.clone(),
            backend_storage,
            backend_config: backend_config.clone(),
            acp_agent: acp_agent.clone(),
            subagent_emitter: Some(workspace_emitter.clone()),
            mock_launch: None,
            resolved_spawn_config: resolved_spawn_config.clone(),
        };
        let initial_cost_hint = spawn_config.cost_hint;
        let initial_session_settings = spawn_config.session_settings.clone();
        let compaction_spawn_config = spawn_config.clone();
        let canonical_stream = format!("/agent/{}", agent_id);
        let mut event_log = AgentEventLog {
            message_accounting: crate::backend::token_usage_tracking_mode(backend_kind)
                == TokenUsageTrackingMode::Messages,
            final_usage_tx: Some(final_usage_tx),
            accounting_actor,
            parent_session_id: parent_session_id.clone(),
            ..Default::default()
        };
        let mut latest_output = AgentControlLatestOutput::default();
        let mut accepted_human_inputs =
            HashMap::<protocol::HumanInputId, protocol::AcceptedHumanInput>::new();
        let mut replay_state = AgentReplayState::default();
        let mut latest_slash_commands: Option<protocol::SlashCommandCatalog> = None;
        let mut last_backend_event_at: Option<Instant> = None;
        let mut last_stall_interrupt_at: Option<Instant> = None;
        let mut subscribers: Vec<Stream> = Vec::new();
        let mut active_stream_text = String::new();
        let mut activity_stats = AgentActivityStatsTracker::for_backend(backend_kind);
        activity_stats.generation = initial_usage_generation;
        event_log.accounting = activity_stats.accounting_snapshot();
        event_log.accounting.pending_submission = initial_usage_generation > 0;
        event_log.own_usage = Some(activity_stats.usage_snapshot());
        let mut activity_event_seq = 0_u64;
        let mut current_session_id = resume_session_id.clone();
        let mut pending_alias = initial_alias;
        let session_schema = session_settings_schema;
        let mut current_session_settings = resolve_backend_session_settings(
            backend_kind,
            &BackendSpawnConfig {
                execution_mode: BackendExecutionMode::Agent,
                context_bootstrap: false,
                cost_hint: initial_cost_hint,
                custom_agent_id: current_start.custom_agent_id.clone(),
                acp_agent: None,
                subagent_emitter: None,
                mock_launch: None,
                startup_mcp_servers: Vec::new(),
                session_settings: initial_session_settings,
                provider_version: spawn_config.provider_version.clone(),
                backend_storage: spawn_config.backend_storage.clone(),
                backend_config,
                resolved_spawn_config,
            },
        );
        event_log.response_sampler =
            Some(response_metrics.sampler(&current_start, Some(&current_session_settings)));
        let mut resume_recovery = None;
        let mut startup_failure = startup_failure;
        let persisted_queue = if let Some(session_id) = resume_session_id.as_ref() {
            match status_handle
                .bind_recovery(
                    Arc::clone(&session_store),
                    session_id.clone(),
                    (startup_failure.is_none()
                        && session_resumability_config.is_rebuilt_by_resume())
                    .then(|| SessionRestoreState {
                        agent_id: Some(current_start.agent_id.clone()),
                        origin: current_start.origin,
                        workflow: current_start.workflow.clone(),
                    }),
                    current_start.parent_agent_id.clone(),
                )
                .await
            {
                Ok(state) => {
                    resume_recovery = state.turn_recovery;
                    state.queued_messages
                }
                Err(error) => {
                    startup_failure = Some(AgentStartupFailure::internal(format!(
                        "Cannot bind durable agent recovery: {error}"
                    )));
                    Vec::new()
                }
            }
        } else if let (None, Some(first_input)) = (startup_failure.as_ref(), initial_input.as_ref())
        {
            let reservation = startup_reservation(
                &current_start,
                first_input,
                fork_from_session_id.as_ref(),
                initial_cost_hint,
                &current_session_settings,
                &session_resumability_config,
            );
            match status_handle
                .reserve_startup(Arc::clone(&session_store), reservation)
                .await
            {
                Ok(queued) => queued,
                Err(error) => {
                    startup_failure = Some(AgentStartupFailure::internal(format!(
                        "cannot record the agent's startup for restart recovery: {error}"
                    )));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        #[cfg(feature = "test-support")]
        if current_start.swarm_membership.is_some()
            && resume_session_id.is_none()
            && startup_failure.is_none()
            && let Some(gate) = &swarm_startup_test_gates.reservation
        {
            tracing::warn!(
                "Swarm startup boundary diagnostic: durable reservation before provider startup"
            );
            tokio::select! {
                biased;
                () = swarm_startup_test_gates.stopped.cancelled() => return,
                () = crate::host::wait_for_spawn_operation_test_gate_inner(gate) => {},
            }
        }
        if let Some(session_id) = resume_session_id.as_ref() {
            replay_state.journal = Some(transcript_store.open_session(session_id));
            replay_state.journal_agent_id = Some(current_start.agent_id.clone());
        }
        let mut queue = persisted_queue
            .into_iter()
            .enumerate()
            .map(|(index, entry)| SequencedQueuedMessage {
                sequence: index as u64 + 1,
                entry,
            })
            .collect::<VecDeque<_>>();
        let mut next_queue_sequence = queue.len() as u64 + 1;
        let mut project_moves = AgentProjectMoves::default();
        let mut pending_inputs: VecDeque<AgentInput> = VecDeque::new();
        let mut held_controls: VecDeque<HeldControlDelivery> = VecDeque::new();
        // Checked deliveries this actor has already acknowledged as accepted
        // and parked in `pending_inputs` behind a gate — either the startup
        // loop or the resume-replay barrier. Two later transitions would
        // otherwise normalize a resumed agent back to completed while that
        // accepted work is still queued, publishing Idle for a message the
        // caller was told was accepted: `record_agent_started(is_resume)` and
        // `publish_resumed_agent_idle` at barrier completion. Both consult this
        // count, and both run before the gate lifts and the queue drains, so it
        // is never decremented.
        //
        // This is deliberately checked-delivery specific rather than
        // `pending_inputs.is_empty()`: ordinary fire-and-forget `SendInput`
        // queues the same way and its resume behavior must not change.
        let mut acknowledged_gated_deliveries: usize = 0;
        let mut pending_name_commands = VecDeque::new();
        let mut pending_owner_commands = VecDeque::new();
        assert!(
            resume_session_id.is_none() || fork_from_session_id.is_none(),
            "spawn request cannot both resume and fork a session"
        );
        let starts_with_initial_turn = resume_session_id.is_none();
        let is_resume = resume_session_id.is_some();
        if is_resume {
            current_start.session_id = resume_session_id.clone();
            let _ = start_tx.send(current_start.clone());
        }
        let fork_source_session_id = fork_from_session_id.clone();
        let mut resume_uses_authoritative_transcript = match resume_session_id.as_ref() {
            Some(session_id) => transcript_is_authoritative(&transcript_store, session_id).await,
            None => false,
        };

        let mut startup_input_rejections: Vec<AgentErrorPayload> = Vec::new();
        let mut early_accounting_error = None;
        let resume_message_accounting_seeded = resume_checkpoint.is_some()
            && activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::Messages;
        if let Some(saved) = resume_checkpoint {
            let session = &saved.record.id;
            activity_stats.accounting_session_shared |= saved.record.accounting_session_shared;
            activity_stats.accounting_restore_incomplete |=
                saved.record.accounting_history_incomplete;
            if resume_message_accounting_seeded {
                if let Some(accounting) = &saved.accounting {
                    activity_stats
                        .message_generations
                        .extend(accounting.messages.iter().map(
                            |(source, generation, position)| {
                                (source.clone(), (*generation, *position))
                            },
                        ));
                }
                resume_uses_authoritative_transcript |= saved.record.task_accounting_source
                    == Some(crate::store::session::TaskAccountingSource::CanonicalMessages);
                if let Err(error) = seed_existing_transcript_history(
                    &transcript_store,
                    session,
                    &canonical_stream,
                    &mut event_log,
                    Some((&mut activity_stats, &mut activity_event_seq)),
                    false,
                )
                .await
                {
                    tracing::error!(
                        error_bytes = error.len(),
                        "canonical task accounting was unavailable before backend startup"
                    );
                    activity_stats.accounting_restore_incomplete = true;
                    if let Err(error) = session_store
                        .update(session, |record| {
                            record.accounting_history_incomplete = true
                        })
                        .await
                    {
                        early_accounting_error = Some(error);
                    }
                    startup_input_rejections.push(AgentErrorPayload { agent_id: current_start.agent_id.clone(), code: AgentErrorCode::Internal, fatal: false, message: "Saved task accounting is incomplete or unreadable; historical coverage cannot be certified complete.".to_owned() });
                }
            } else if let Some(mut usage) = saved.native_usage {
                usage.current_context_usage = None;
                usage.estimated_context_breakdown = None;
                event_log.native_usage = Some(usage.clone());
                activity_stats.observe_model_request_token_usage(usage, activity_event_seq);
                activity_event_seq = activity_event_seq.saturating_add(1);
            }
            activity_stats.generation = activity_stats
                .generation
                .max(saved.record.task_usage_generation_floor);
            if let Some(accounting) = saved.accounting {
                activity_stats.restore_accounting(accounting);
            } else if activity_stats.token_usage_tracking_mode
                == TokenUsageTrackingMode::ModelRequests
            {
                activity_stats.historical_native_ownership_incomplete = true;
            }
            event_log.accounting = activity_stats.accounting_snapshot();
            event_log
                .timing
                .restore(saved.timing, &session_store, session, &status_handle)
                .await;
            event_log.own_usage = Some(activity_stats.usage_snapshot());
        }
        #[cfg(feature = "test-support")]
        let startup_gate_name = current_start.name.clone();
        let _restoration_guard = restoration.as_ref().map(|admission| {
            status_handle.bind_restoration(admission.clone(), resume_recovery.is_some())
        });
        // Set once the restart barrier admitted the first prompt: from then on
        // the provider may own the turn, so a restart stop must let startup
        // finish and record the session instead of dropping it.
        let initial_turn_admitted = AtomicBool::new(false);
        let startup_cancellation_supported =
            crate::backend::startup_drop_cancels_workers(backend_kind);
        #[cfg(feature = "test-support")]
        let startup_cancellation_supported = startup_cancellation_supported
            && !startup_is_non_cancellable_for_test(&startup_gate_name);
        let mut startup_admission_waiting = startup_admission.is_some();
        let startup_admission_changed = tokio_util::sync::CancellationToken::new();
        let mut startup_future = Box::pin(async {
            if let Some(admission) = startup_admission {
                let admitted = admission.await;
                startup_admission_changed.cancel();
                admitted.map_err(|_| {
                    AgentStartupFailure::internal("Swarm startup admission was withdrawn")
                })?;
            }
            // A restored parent must not resume until its restored children
            // have settled, so their continuations reach the provider first.
            let restored_startup_timeout = match restoration.as_ref() {
                Some(admission) => {
                    admission.wait_for_activation().await;
                    admission.startup_timeout
                }
                None => None,
            };
            // Timing out drops the startup future. A backend whose startup
            // workers outlive that drop would keep starting after its parent
            // was released, so it holds its parent until its startup ends.
            let restored_startup_timeout =
                restored_startup_timeout.filter(|_| startup_cancellation_supported);
            let startup = async {
                #[cfg(feature = "test-support")]
                wait_for_startup_completion_test_gate(&startup_gate_name).await;
                if let Some(admission) = review_startup_admission
                    && admission.await.is_err()
                {
                    return Err(AgentStartupFailure::internal(
                        "Review startup admission was withdrawn".to_owned(),
                    ));
                }
                let mcp_config_validation = if use_mock_backend {
                    Ok(())
                } else {
                    validate_startup_mcp_configuration(&spawn_config.startup_mcp_servers).await
                };
                tracing::debug!(
                    valid = mcp_config_validation.is_ok(),
                    "MCP configuration validated"
                );
                let startup_result: Result<
                    (
                        BackendHandle,
                        EventStream,
                        SessionId,
                        Option<SendMessagePayload>,
                    ),
                    AgentStartupFailure,
                > = if let Err(error) = mcp_config_validation {
                    Err(AgentStartupFailure::backend_failed(error))
                } else if let Some(err) = startup_failure {
                    Err(err)
                } else {
                    let launch_config = BackendSpawnConfig {
                        mock_launch,
                        ..spawn_config
                    };
                    match resume_session_id {
                        Some(session_id) => {
                            let resumed = resume_backend(
                                use_mock_backend,
                                backend_kind,
                                workspace_roots.clone(),
                                launch_config,
                                session_id.clone(),
                            )
                            .await;
                            resumed
                                .map(|(backend, events)| {
                                    (backend, events, session_id, initial_input)
                                })
                                .map_err(AgentStartupFailure::backend_failed)
                        }
                        None => {
                            if let Err(failure) =
                                admit_initial_turn(&status_handle, &initial_turn_admitted).await
                            {
                                Err(failure)
                            } else if let Some(from_session_id) = fork_from_session_id {
                                let first_input =
                                    initial_input.expect("fork spawn requires initial_input");
                                let forked = fork_backend(
                                    use_mock_backend,
                                    backend_kind,
                                    workspace_roots.clone(),
                                    launch_config,
                                    from_session_id,
                                    first_input,
                                )
                                .await;
                                forked
                                    .map(|(backend, events, session_id)| {
                                        (backend, events, session_id, None)
                                    })
                                    .map_err(AgentStartupFailure::from)
                            } else {
                                let first_input =
                                    initial_input.expect("new spawn requires initial_input");
                                let spawned = spawn_backend(
                                    use_mock_backend,
                                    backend_kind,
                                    workspace_roots.clone(),
                                    launch_config,
                                    first_input,
                                )
                                .await;
                                spawned
                                    .map(|(backend, events, session_id)| {
                                        (backend, events, session_id, None)
                                    })
                                    .map_err(AgentStartupFailure::backend_failed)
                            }
                        }
                    }
                };
                #[cfg(feature = "test-support")]
                if startup_result.is_ok() {
                    wait_for_startup_backend_ready_test_gate(&startup_gate_name).await;
                }
                startup_result
            };
            // A restored agent's parent waits for it to settle, so its startup
            // must end within the bound instead of holding the parent forever.
            match restored_startup_timeout {
                Some(timeout) => match tokio::time::timeout(timeout, startup).await {
                    Ok(result) => result,
                    Err(_) => {
                        tracing::warn!(
                            timeout = ?timeout,
                            "restored agent backend startup timed out"
                        );
                        Err(AgentStartupFailure::backend_failed(format!(
                            "timed out after {timeout:?} waiting for the restored agent to start"
                        )))
                    }
                },
                None => startup.await,
            }
        });
        let mut pending_startup_attaches: Vec<PendingAgentAttach> = Vec::new();
        let mut restart_deferred = false;
        let mut deferred_restart_stop: Option<oneshot::Sender<()>> = None;

        let startup_result = loop {
            let startup_event = tokio::select! {
                biased;
                _ = status_handle.wait_for_restart(), if !restart_deferred => {
                    if initial_turn_admitted.load(Ordering::SeqCst) {
                        restart_deferred = true;
                        continue;
                    }
                    tracing::info!("stopping backend startup for host restart");
                    let _ = session_binding_tx.send(Err("host stopped during startup".to_owned()));
                    publish_final_usage(&current_start, &mut event_log);
                    return;
                }
                () = startup_admission_changed.cancelled(), if startup_admission_waiting => {
                    startup_admission_waiting = false;
                    continue;
                }
                event = next_agent_startup_event(
                    startup_future.as_mut(), &mut rx, startup_cancellation_supported || startup_admission_waiting,
                ) => event,
            };
            match startup_event {
                AgentStartupEvent::Completed(result) => break result,
                AgentStartupEvent::Command(command) => {
                    let Some(command) = *command else {
                        return;
                    };
                    match command {
                        AgentCommand::CancelBackgroundTask { reply, .. } => {
                            let _ =
                                reply.send(crate::backend::CancelBackgroundTaskOutcome::NotTracked);
                        }
                        AgentCommand::Interrupt { reply } => {
                            tracing::debug!(
                                agent_id = %current_start.agent_id,
                                ?backend_kind,
                                "interrupting agent during backend startup"
                            );
                            let _ = reply.send(InterruptOutcome::Interrupted);
                            break Err(AgentStartupFailure::internal("agent startup interrupted"));
                        }
                        AgentCommand::StopForRestart { reply } => {
                            accepting_input_task.store(false, Ordering::SeqCst);
                            status_handle.prepare_restart().await;
                            if initial_turn_admitted.load(Ordering::SeqCst) {
                                restart_deferred = true;
                                deferred_restart_stop = Some(reply);
                                continue;
                            }
                            let _ = session_binding_tx
                                .send(Err("host stopped during startup".to_owned()));
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(
                                &accepting_input_task,
                                &status_handle,
                                Some(reply),
                                ActorFinish::StopForRestart,
                                ActorUsageFinalization {
                                    start: &current_start,
                                    event_log: &mut event_log,
                                },
                            )
                            .await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                        AgentCommand::Close { reply } => {
                            tracing::debug!(
                                agent_id = %current_start.agent_id,
                                ?backend_kind,
                                "closing agent during backend startup"
                            );
                            accepting_input_task.store(false, Ordering::SeqCst);
                            status_handle.withdraw_recovery().await;
                            status_handle
                                .update(|status| {
                                    status.terminated = true;
                                    status.is_thinking = false;
                                    status.turn_completed = true;
                                    status.pending_user_response = None;
                                    status.blocked_on_user_response = false;
                                    status.activity_counter =
                                        status.activity_counter.saturating_add(1);
                                })
                                .await;
                            flush_pending_agent_attaches(
                                &event_log,
                                &replay_state,
                                &mut latest_output,
                                latest_slash_commands.as_ref(),
                                &mut subscribers,
                                &mut pending_startup_attaches,
                                &status_handle,
                            )
                            .await;
                            publish_final_usage(&current_start, &mut event_log);
                            let _ = reply.send(());
                            let _ = session_binding_tx.send(Err("agent startup closed".to_owned()));
                            return;
                        }
                        AgentCommand::Attach(attachment) => {
                            tracing::debug!(
                                agent_id = %current_start.agent_id,
                                stream = %attachment.stream.path(),
                                "deferring agent stream attachment until startup bootstrap is available"
                            );
                            pending_startup_attaches.push(attachment);
                        }
                        AgentCommand::ReadOutput { reply, .. } => {
                            let _ = reply.send(Vec::new());
                        }
                        AgentCommand::ReadLatestOutput { reply } => {
                            let _ = reply.send(Ok(latest_output.output().clone()));
                        }
                        AgentCommand::FetchSessionHistory {
                            before_seq,
                            limit,
                            reply,
                        } => {
                            let _ = reply
                                .send(session_history_window(&event_log, before_seq, limit, None));
                        }
                        AgentCommand::ReadActivityHistory { reply, .. } => {
                            let _ = reply.send(AgentActivityHistorySnapshot {
                                rendered: String::new(),
                                from_seq: None,
                                through_seq: None,
                                event_count: 0,
                                active_stream_included: false,
                            });
                        }
                        AgentCommand::MarkAccountingSessionShared { reply } => {
                            activity_stats.accounting_session_shared = true;
                            event_log.own_usage = Some(activity_stats.usage_snapshot());
                            let _ = reply.send(Ok(()));
                        }
                        AgentCommand::ReadUsageSnapshot { reply } => {
                            reply.send(agent_usage_snapshot_from_tracker(
                                &current_start,
                                &activity_stats,
                                &mut event_log,
                            ));
                        }
                        AgentCommand::MoveNativeProject { reply, .. } => {
                            let _ = reply.send(Err(
                                "Only a live native relay follows its owner project".to_owned(),
                            ));
                        }

                        AgentCommand::AwaitToolPublication { tool_id, reply } => {
                            tool_publication.wait(tool_id, reply);
                        }
                        AgentCommand::NativeRegistrationSettled => {}
                        AgentCommand::ScheduleProjectMove { reply, .. } => {
                            let _ = reply.send(Err(
                                "This agent cannot enter another project in its current state"
                                    .to_owned(),
                            ));
                        }
                        AgentCommand::DetachProject { project_id, reply } => {
                            if current_start.project_id.as_ref() == Some(&project_id) {
                                current_start.project_id = None;
                                start_tx.send_replace(current_start.clone());
                            }
                            let _ = reply.send(current_start.clone());
                        }
                        AgentCommand::MoveToProject { reply, .. } => {
                            let _ = reply.send(Err(
                                "Wait until the agent is ready before moving it".to_owned(),
                            ));
                        }
                        AgentCommand::SetTydePermissions { reply, .. }
                        | AgentCommand::RequestTydePermissions { reply, .. }
                        | AgentCommand::DenyTydePermissionRequest { reply, .. } => {
                            let _ = reply.send(Err("Wait until the agent has started before changing its Tyde permissions".to_owned()));
                        }
                        AgentCommand::RecordHandoff { reply, .. } => {
                            let _ = reply.send(Err("Handoff source is still starting".to_owned()));
                        }
                        command @ AgentCommand::SetName { .. } => {
                            pending_name_commands.push_back(command);
                            #[cfg(feature = "test-support")]
                            notify_startup_name_stashed_test_gate(&current_start.name);
                        }
                        command @ (AgentCommand::SetOwner { .. }
                        | AgentCommand::SetParent { .. }) => {
                            pending_owner_commands.push_back(command);
                        }
                        command @ AgentCommand::ApplyGeneratedName { .. } => {
                            pending_name_commands.push_back(command);
                            #[cfg(feature = "test-support")]
                            notify_startup_name_stashed_test_gate(&current_start.name);
                        }
                        AgentCommand::BeginReplacement { reply } => {
                            let _ = reply.send(Err("Wait until the agent has started".to_owned()));
                        }
                        AgentCommand::TakeReplacementQueue { reply } => {
                            let _ = reply.send(Vec::new());
                        }
                        AgentCommand::Compact { reply, .. } => {
                            let _ = reply.send(Err("agent backend is starting".to_owned()));
                        }
                        AgentCommand::CompactIfInactive {
                            accepted, reply, ..
                        } => {
                            let error = "agent backend is starting".to_owned();
                            let _ = accepted.send(Err(error.clone()));
                            let _ = reply.send(Err(error));
                        }
                        AgentCommand::ReadCompactionCapability { reply } => {
                            let _ =
                                reply.send(crate::backend::BackendCompactionCapability::default());
                        }
                        AgentCommand::ReadRequestedCompactionRoute { reply, .. } => {
                            let _ = reply.send(Err("agent backend is starting".to_owned()));
                        }
                        AgentCommand::RequestContextCompaction { reply, .. } => {
                            let _ = reply.send(Err("agent backend is starting".to_owned()));
                        }
                        AgentCommand::ContextCompactionFallbackPrepared { result, .. } => {
                            if let Ok(prepared) = result {
                                prepared.binding.backend.shutdown().await;
                            }
                        }
                        AgentCommand::ContextCompactionTerminal { .. }
                        | AgentCommand::RetryContextCompaction { .. }
                        | AgentCommand::ContextCompactionBarrierExpired { .. } => {}
                        AgentCommand::ReleaseCompaction { reply } => {
                            let _ = reply.send(());
                        }
                        AgentCommand::SendInput(input) => {
                            match hold_gated_input(
                                input,
                                &mut queue,
                                &mut next_queue_sequence,
                                &status_handle,
                            )
                            .await
                            {
                                Ok(Some(input)) => pending_inputs.push_back(input),
                                Ok(None) => {}
                                Err(message) => startup_input_rejections.push(AgentErrorPayload {
                                    agent_id: current_start.agent_id.clone(),
                                    code: AgentErrorCode::Internal,
                                    message,
                                    fatal: false,
                                }),
                            }
                        }
                        AgentCommand::TychatDeliver { reply, .. } => {
                            let _ = reply.send(Err("Tychat agent is starting".into()));
                        }
                        AgentCommand::TychatSettings { reply, .. } => {
                            let _ = reply.send(Err("Tychat agent is starting".into()));
                        }
                        AgentCommand::TychatSend { reply, .. } => {
                            let _ = reply.send(Err("Tychat agent is starting".into()));
                        }
                        AgentCommand::HumanInputAccepted { id, config, reply } => {
                            let _ = reply.send(Ok(accepted_human_inputs.contains_key(&id)
                                || config.human_was_seen(&id)));
                        }
                        AgentCommand::DeliverMessage {
                            input,
                            review_project,
                            redirect,
                            human,
                            reply,
                        } => {
                            if review_project.is_some()
                                && review_project != current_start.project_id
                            {
                                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                                    "The recipient has left the reviewed project.".to_owned(),
                                )));
                                continue;
                            }
                            if matches!(
                                redirect,
                                RunningTurnRedirect::IdleOnly | RunningTurnRedirect::SwarmWake
                            ) {
                                let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                continue;
                            }
                            if is_agent_control_redirect(&input, redirect, &human)
                                || matches!(input, AgentInput::EditQueuedMessage(_))
                            {
                                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                                    DELIVERY_REJECTED_STARTING.to_owned(),
                                )));
                                continue;
                            }
                            let Some(reply) = prepare_delivery_ack(
                                reply,
                                human,
                                &input,
                                &current_start,
                                latest_output.output(),
                                &mut accepted_human_inputs,
                            ) else {
                                continue;
                            };
                            // Accepted: a starting agent is already active
                            // (`started` is false), and the message is queued
                            // for dispatch once the backend is up. Rejecting it
                            // here would make spawn-then-send racy for no gain.
                            // A message that cannot be held durably is refused
                            // instead, since a restart would lose it.
                            match hold_gated_input(
                                input,
                                &mut queue,
                                &mut next_queue_sequence,
                                &status_handle,
                            )
                            .await
                            {
                                Ok(held) => {
                                    acknowledged_gated_deliveries =
                                        acknowledged_gated_deliveries.saturating_add(1);
                                    if let Some(input) = held {
                                        pending_inputs.push_back(input);
                                    }
                                    let _ = reply.send(Ok(()));
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(AgentDeliveryFailure::Rejected(error)));
                                }
                            }
                        }
                        #[cfg(feature = "test-support")]
                        AgentCommand::ForceBackendShutdownForConformance { reply } => {
                            let _ = reply.send(true);
                            break Err(AgentStartupFailure::backend_failed(
                                "agent backend owner died during startup",
                            ));
                        }
                        // The backend does not exist yet; the fixture always
                        // reads the control after consuming `AgentStart`,
                        // which is only published once startup completed.
                        #[cfg(feature = "test-support")]
                        AgentCommand::ReadMockControl { reply } => {
                            let _ = reply.send(None);
                        }
                    }
                }
            }
        };
        drop(startup_future);
        for command in pending_name_commands
            .into_iter()
            .chain(pending_owner_commands)
        {
            let _ = actor_tx.send(command);
        }
        if let Some(reply) = deferred_restart_stop {
            let _ = actor_tx.send(AgentCommand::StopForRestart { reply });
        }

        let (backend, mut events, actor_session_id, mut initial_follow_up) = match startup_result {
            Ok(result) => result,
            Err(err) => {
                tracing::warn!(
                    origin = ?current_start.origin,
                    code = ?err.code,
                    pending_attaches = pending_startup_attaches.len(),
                    "agent backend startup failed"
                );
                actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                let _ = session_binding_tx.send(Err(err.message.clone()));
                let payload = AgentErrorPayload {
                    agent_id: current_start.agent_id.clone(),
                    code: err.code,
                    message: format!("failed to start agent backend: {}", err.message),
                    fatal: true,
                };
                append_event(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    FrameKind::AgentStart,
                    &current_start,
                )
                .await;
                for rejection in startup_input_rejections.drain(..) {
                    append_event(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        FrameKind::AgentError,
                        &rejection,
                    )
                    .await;
                }
                upsert_activity_stats_snapshot(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    &current_start.agent_id,
                    &activity_stats,
                )
                .await;
                // A failed agent accepts no settings edits, so it has no
                // schema to offer; clients still need its snapshot to render
                // that instead of waiting for one.
                append_event(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    FrameKind::SessionSettings,
                    &SessionSettingsPayload {
                        values: current_session_settings.clone(),
                        schema: None,
                    },
                )
                .await;
                actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                enter_terminal_failure(
                    TerminalFailureContext {
                        accepting_input: &accepting_input_task,
                        status_handle: &status_handle,
                        canonical_stream: &canonical_stream,
                        event_log: &mut event_log,
                        replay_state: &mut replay_state,
                        subscribers: &mut subscribers,
                        queue: &mut queue,
                        compaction: None,
                    },
                    &payload,
                )
                .await;
                flush_pending_agent_attaches(
                    &event_log,
                    &replay_state,
                    &mut latest_output,
                    latest_slash_commands.as_ref(),
                    &mut subscribers,
                    &mut pending_startup_attaches,
                    &status_handle,
                )
                .await;
                // A startup a restart cut short stays reserved so the next
                // launch reconstructs it; any other failure is final.
                if !status_handle.restarting() {
                    status_handle.withdraw_recovery().await;
                }
                park_terminal_agent(
                    &session_store,
                    &transcript_store,
                    current_session_id.as_ref(),
                    &mut pending_alias,
                    &mut current_start,
                    &start_tx,
                    &mut event_log,
                    &replay_state,
                    &mut latest_output,
                    &mut subscribers,
                    &mut pending_inputs,
                    &mut held_controls,
                    &mut rx,
                    &status_handle,
                    &accepted_human_inputs,
                    &mut project_moves,
                )
                .await;
                return;
            }
        };
        tracing::debug!(
            agent_id = %current_start.agent_id,
            ?backend_kind,
            "agent backend startup completed"
        );
        let mut tychat_turn: Option<protocol::TychatTurnId> = None;
        let mut tychat_final: Option<String> = None;
        let mut tychat_sends: u32 = 0;
        // True while tychat_send_message is the agent's latest tool call this
        // turn; only then does it replace the automatic final reply.
        let mut tychat_final_covered = false;
        let mut tychat_handoff: Option<(
            protocol::TychatOwnerMessage,
            oneshot::Sender<Result<protocol::TychatDeliveryReceipt, String>>,
        )> = None;
        let mut relocation_wake = backend.workspace_relocation_wake();
        tracing::info!(target: "tyde_project_entry_diagnostic", available = relocation_wake.is_some(), "Actor captured backend relocation subscription");
        let mut backend = Some(backend);
        // Fixed by the spawn until a restart relaunches inside another workspace.
        let mut execution_scope = ExecutionScope::capture();
        let mut lane_wake = LaneWakeBackoff::default();
        let mut in_turn = starts_with_initial_turn;
        let mut idle_transition_armed = false;
        // Last typing value the backend itself emitted. While this is true the
        // backend has an open turn, so a generic Error card is a mid-turn
        // diagnostic, not a terminal signal — ending the turn on it desyncs
        // this actor from the still-streaming backend, and every later event
        // of that turn is then dropped as a stream identity violation. The
        // error-ends-turn heuristic below only fires once the backend has gone
        // quiet (never emitted typing(true), or already emitted typing(false))
        // without a proper idle marker. Interrupted tool completions are not
        // gated on this: they are a narrow, deliberately terminal marker even
        // while typing is on.
        let mut backend_typing = false;
        let mut project_move_waiting_for_backend = false;
        let mut project_readiness_epoch: u64 = 0;
        let mut pending_tool_response_ids: HashSet<String> = HashSet::new();
        let mut open_tool_call_ids: HashSet<String> = HashSet::new();
        let mut open_tool_requests: HashMap<String, protocol::ToolRequest> = HashMap::new();
        let mut completed_tool_call_ids = if resume_uses_authoritative_transcript {
            load_authoritative_completed_tool_call_ids(&transcript_store, &actor_session_id).await
        } else {
            HashSet::new()
        };
        if status_handle.pending_restart_continuation() {
            initial_follow_up = Some(SendMessagePayload {
                message: restart_continuation_message(&[]),
                origin: Some(MessageOrigin::HostRestart),
                images: None,
                tool_response: None,
            });
        }
        let mut active_agent_await_ids: HashSet<String> = HashSet::new();
        let mut lifecycle = ActorLifecycle::Running;
        let mut close_reply: Option<oneshot::Sender<()>> = None;
        let mut close_deadline: Option<tokio::time::Instant> = None;
        let mut active_compaction: Option<ActiveCompaction> = None;
        let mut context_compaction: Option<CompactionFlight> = None;
        let mut usage_pause: Option<UsageLimitPause> = None;
        let mut usage_tick = tokio::time::interval(Duration::from_secs(1));
        usage_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Observations already accounted for by a requested operation's marker.
        // The flight alone cannot carry this: the terminal result takes it, and
        // the backend's observation of the same compaction arrives afterwards on
        // a different channel with nothing left to correlate against. Bounded
        // because a long-lived agent compacts many times; an entry that is never
        // consumed can only ever suppress the one observation it names.
        let mut correlated_compaction_observations: VecDeque<CompactionObservationId> =
            VecDeque::new();
        let mut compaction_blocked = false;
        // Set while a replacement on another backend is starting; new messages
        // then join the queue it inherits.
        let mut replacing = false;
        let mut replacement_reply: Option<oneshot::Sender<Result<(), String>>> = None;
        current_session_id = Some(actor_session_id.clone());
        replay_state.journal = Some(transcript_store.open_session(&actor_session_id));
        replay_state.journal_agent_id = Some(current_start.agent_id.clone());
        current_start.session_id = Some(actor_session_id.clone());
        let _ = start_tx.send(current_start.clone());
        let mut resume_replay_gate_pending = is_resume;
        let mut replay_model_request_checkpoint = None;
        let mut deferred_resume_events = VecDeque::new();
        let mut resume_replay_boundary: Option<Result<(), String>> = None;
        let mut resume_live_turn_seen = false;
        let mut pending_resume_attaches: Vec<PendingAgentAttach> = Vec::new();
        if is_resume {
            pending_resume_attaches.append(&mut pending_startup_attaches);
        }
        let persistence = async {
            let restore_state = persist_agent_session(
                &session_store,
                &actor_session_id,
                parent_session_id,
                &current_start,
                &current_session_settings,
                &session_resumability_config,
                &mut pending_alias,
            )
            .await?;
            let timing = if is_resume {
                None
            } else {
                Some(session_store.initial_timing(&actor_session_id).await?)
            };
            status_handle
                .promote_reservation(
                    Arc::clone(&session_store),
                    actor_session_id.clone(),
                    restore_state,
                    current_start.parent_agent_id.clone(),
                )
                .await?;
            Ok::<_, String>(timing)
        }
        .await;
        let initial_timing = match persistence {
            Ok(timing) => timing,
            Err(err) => {
                if let Some(backend) = backend.take() {
                    backend.shutdown().await;
                }
                current_start.session_id = None;
                let _ = start_tx.send(current_start.clone());
                let message = if current_start.swarm_membership.is_some() {
                    format!("Cannot persist swarm session ownership: {err}")
                } else {
                    format!("Cannot persist agent session ownership: {err}")
                };
                let payload = AgentErrorPayload {
                    agent_id: current_start.agent_id.clone(),
                    code: AgentErrorCode::Internal,
                    message,
                    fatal: true,
                };
                append_event(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    FrameKind::AgentStart,
                    &current_start,
                )
                .await;
                append_event(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    FrameKind::AgentError,
                    &payload,
                )
                .await;
                status_handle
                    .update(|status| {
                        status.terminated = true;
                        status.is_thinking = false;
                        status.turn_completed = true;
                        status.last_error = Some(payload.message.clone());
                        status.activity_counter = status.activity_counter.saturating_add(1);
                    })
                    .await;
                let _ = session_binding_tx.send(Err(payload.message));
                actor_startup_completion.complete(Err(StartupFailure::SessionPersistenceFailed));
                pending_resume_attaches.append(&mut pending_startup_attaches);
                upsert_activity_stats_snapshot(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    &current_start.agent_id,
                    &activity_stats,
                )
                .await;
                flush_pending_agent_attaches(
                    &event_log,
                    &replay_state,
                    &mut latest_output,
                    latest_slash_commands.as_ref(),
                    &mut subscribers,
                    &mut pending_resume_attaches,
                    &status_handle,
                )
                .await;
                park_terminal_agent(
                    &session_store,
                    &transcript_store,
                    None,
                    &mut pending_alias,
                    &mut current_start,
                    &start_tx,
                    &mut event_log,
                    &replay_state,
                    &mut latest_output,
                    &mut subscribers,
                    &mut pending_inputs,
                    &mut held_controls,
                    &mut rx,
                    &status_handle,
                    &accepted_human_inputs,
                    &mut project_moves,
                )
                .await;
                return;
            }
        };
        #[cfg(feature = "test-support")]
        if current_start.swarm_membership.is_some()
            && let Some(gate) = &swarm_startup_test_gates.session
        {
            tracing::warn!(
                "Swarm startup boundary diagnostic: owned session persisted before swarm completion"
            );
            tokio::select! {
                biased;
                () = swarm_startup_test_gates.stopped.cancelled() => return,
                () = crate::host::wait_for_spawn_operation_test_gate_inner(gate) => {},
            }
        }
        if let Some(timing) = initial_timing {
            event_log
                .timing
                .restore(timing, &session_store, &actor_session_id, &status_handle)
                .await;
        }
        event_log.timing_context = Some((Arc::clone(&session_store), actor_session_id.clone()));
        let mut persisted_resume_task_list = if is_resume {
            session_store.get_task_list(&actor_session_id).await
        } else {
            None
        };
        let _ = session_binding_tx.send(Ok(actor_session_id.clone()));
        if resume_message_accounting_seeded && activity_stats.typing {
            match journal_message_accounting_boundary(&transcript_store, &actor_session_id).await {
                Ok(outcome) => {
                    report_transcript_persistence(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        &mut replay_state,
                        Ok(Some(outcome)),
                    )
                    .await;
                    activity_stats.accounting_restore_incomplete |=
                        event_log.accounting_history_incomplete;
                    if event_log.accounting_storage_failed {
                        tool_publication.close();
                        early_accounting_error =
                            Some("Cannot preserve incomplete task-accounting coverage".to_owned());
                    }
                    let mut idle = ChatEvent::TypingStatusChanged(false);
                    let source_seq = activity_event_seq;
                    activity_event_seq = activity_event_seq.saturating_add(1);
                    observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| {
                        stats.observe_chat_event(&mut idle, source_seq, "")
                    });
                }
                Err(error) => {
                    activity_stats.accounting_restore_incomplete = true;
                    early_accounting_error = Some(error);
                }
            }
        }
        accepting_input_task.store(
            !resume_replay_gate_pending && !status_handle.restarting(),
            Ordering::SeqCst,
        );
        if !resume_replay_gate_pending {
            actor_startup_completion.complete(Ok(actor_session_id.clone()));
        }
        let has_acknowledged_gated_deliveries = acknowledged_gated_deliveries > 0;
        let continuation_pending = status_handle.pending_restart_continuation();
        status_handle
            .update(|s| {
                record_agent_started(s, is_resume);
                if continuation_pending {
                    // The interrupted turn is being continued by the host; it
                    // never went idle, so it must not read as ready to await.
                    s.is_thinking = true;
                    s.turn_completed = false;
                }
                if has_acknowledged_gated_deliveries {
                    // A resume normalizes to completed here. That would publish
                    // Idle for a message this actor already acknowledged as
                    // accepted, so re-assert the active turn it is queued for.
                    s.is_thinking = true;
                    s.turn_completed = false;
                }
            })
            .await;
        append_event(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            FrameKind::AgentStart,
            &current_start,
        )
        .await;
        for rejection in startup_input_rejections.drain(..) {
            append_event(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                FrameKind::AgentError,
                &rejection,
            )
            .await;
        }
        let mut accounting_coverage_error = early_accounting_error;
        if is_resume && activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::Messages
        {
            let session = actor_session_id.clone();
            match session_store
                .read(move |store| {
                    store
                        .get_result(&session)?
                        .map(|record| record.accounting_history_incomplete)
                        .ok_or_else(|| "Task accounting session is missing".to_owned())
                })
                .await
            {
                Ok(incomplete) => activity_stats.accounting_restore_incomplete |= incomplete,
                Err(error) => {
                    activity_stats.accounting_restore_incomplete = true;
                    accounting_coverage_error = Some(error);
                }
            }
        }
        if resume_uses_authoritative_transcript
            && let Err(error) = seed_existing_transcript_history(
                &transcript_store,
                &actor_session_id,
                &canonical_stream,
                &mut event_log,
                None,
                true,
            )
            .await
        {
            tracing::error!(
                error_bytes = error.len(),
                "failed to seed authoritative resume transcript"
            );
            if activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::Messages {
                activity_stats.accounting_restore_incomplete = true;
                if let Err(error) = session_store
                    .update(&actor_session_id, |record| {
                        record.accounting_history_incomplete = true
                    })
                    .await
                {
                    accounting_coverage_error = Some(error);
                }
            }
            append_event(&canonical_stream, &mut event_log, &mut subscribers, FrameKind::AgentError, &AgentErrorPayload {
                agent_id: current_start.agent_id.clone(), code: AgentErrorCode::Internal, fatal: false,
                message: if activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::Messages {
                    "Saved task accounting is incomplete or unreadable; historical coverage cannot be certified complete.".to_owned()
                } else { "Saved chat history is incomplete or unreadable. Native task counters are reported separately.".to_owned() },
            }).await;
        }
        if let Some(history) = inherited_history {
            let imported = seed_fork_transcript_history(
                &transcript_store,
                &history.session_id,
                &actor_session_id,
                &canonical_stream,
                &mut event_log,
            )
            .await;
            let _ = history.imported.send(imported);
        }
        if let Some(source_session_id) = fork_source_session_id.as_ref()
            && let Err(error) = seed_fork_transcript_history(
                &transcript_store,
                source_session_id,
                &actor_session_id,
                &canonical_stream,
                &mut event_log,
            )
            .await
        {
            tracing::error!(
                source_session_id = %source_session_id,
                fork_session_id = %actor_session_id,
                %error,
                "failed to seed fork transcript history"
            );
        }
        if let Some(error) = accounting_coverage_error {
            tracing::error!(
                error_bytes = error.len(),
                "Task accounting coverage storage failed; stopping resume"
            );
            if let Some(backend) = backend.take() {
                backend.shutdown().await;
            }
            let payload = AgentErrorPayload { agent_id: current_start.agent_id.clone(), code: AgentErrorCode::Internal, fatal: true,
                message: "Cannot load or save task accounting coverage. Resolve the session storage error before resuming work.".to_owned() };
            append_event(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                FrameKind::AgentError,
                &payload,
            )
            .await;
            status_handle
                .update(|status| {
                    status.terminated = true;
                    status.is_thinking = false;
                    status.turn_completed = true;
                    status.last_error = Some(payload.message.clone());
                    status.activity_counter = status.activity_counter.saturating_add(1);
                })
                .await;
            upsert_activity_stats_snapshot(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                &current_start.agent_id,
                &activity_stats,
            )
            .await;
            flush_pending_agent_attaches(
                &event_log,
                &replay_state,
                &mut latest_output,
                latest_slash_commands.as_ref(),
                &mut subscribers,
                &mut pending_resume_attaches,
                &status_handle,
            )
            .await;
            park_terminal_agent(
                &session_store,
                &transcript_store,
                current_session_id.as_ref(),
                &mut pending_alias,
                &mut current_start,
                &start_tx,
                &mut event_log,
                &replay_state,
                &mut latest_output,
                &mut subscribers,
                &mut pending_inputs,
                &mut held_controls,
                &mut rx,
                &status_handle,
                &accepted_human_inputs,
                &mut project_moves,
            )
            .await;
            return;
        }
        upsert_activity_stats_snapshot(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            &current_start.agent_id,
            &activity_stats,
        )
        .await;
        let backend_capability = backend
            .as_ref()
            .expect("backend must exist after startup")
            .compaction_capability();
        upsert_context_compaction_capability(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            &ContextCompactionCapabilityPayload {
                agent_id: current_start.agent_id.clone(),
                logical_session_id: actor_session_id.clone(),
                availability: crate::host::requested_compaction_availability(
                    &backend_capability,
                    &crate::host::CompactionRoutingPolicy::default(),
                    transcript_is_authoritative(&transcript_store, &actor_session_id).await,
                ),
            },
        )
        .await;
        if let Some(warning) = startup_warning {
            append_event(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                FrameKind::AgentError,
                &AgentErrorPayload {
                    agent_id: current_start.agent_id.clone(),
                    code: AgentErrorCode::Internal,
                    message: warning,
                    fatal: false,
                },
            )
            .await;
        }
        append_event(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            FrameKind::SessionSettings,
            &SessionSettingsPayload {
                values: current_session_settings.clone(),
                schema: session_schema.clone(),
            },
        )
        .await;
        update_queued_messages_snapshot(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            &queue,
            &status_handle,
        )
        .await;
        if !resume_replay_gate_pending {
            flush_pending_agent_attaches(
                &event_log,
                &replay_state,
                &mut latest_output,
                latest_slash_commands.as_ref(),
                &mut subscribers,
                &mut pending_startup_attaches,
                &status_handle,
            )
            .await;
        }

        if starts_with_initial_turn {
            mark_agent_turn_active(&status_handle).await;
        }
        let mut initial_follow_up = initial_follow_up.filter(|input| {
            !input.message.trim().is_empty()
                || input
                    .images
                    .as_ref()
                    .is_some_and(|images| !images.is_empty())
        });
        let initial_usage_hold = {
            let signal = usage_limits_rx.borrow();
            signal.settings.enabled
                && usage_limit_report(&signal, backend_kind).is_some_and(|report| {
                    report.buckets.iter().any(|bucket| {
                        usage_limit_used(bucket)
                            .is_some_and(|used| used >= signal.settings.stop_used_percent)
                    })
                })
        };
        if initial_usage_hold
            && initial_follow_up
                .as_ref()
                .is_some_and(|input| input.origin != Some(MessageOrigin::HostRestart))
            && let Some(input) = initial_follow_up.take()
        {
            pending_inputs.push_back(AgentInput::SendMessage(input));
        }
        if !resume_replay_gate_pending && let Some(input) = initial_follow_up.take() {
            match send_initial_follow_up_or_park(
                input,
                InitialFollowUpContext {
                    backend: &mut backend,
                    in_turn: &mut in_turn,
                    idle_transition_armed: &mut idle_transition_armed,
                    session_store: &session_store,
                    transcript_store: &transcript_store,
                    current_session_id: current_session_id.as_ref(),
                    pending_alias: &mut pending_alias,
                    current_start: &mut current_start,
                    start_tx: &start_tx,
                    accepting_input: &accepting_input_task,
                    status_handle: &status_handle,
                    canonical_stream: &canonical_stream,
                    event_log: &mut event_log,
                    latest_output: &mut latest_output,
                    latest_slash_commands: latest_slash_commands.as_ref(),
                    pending_attaches: &mut pending_startup_attaches,
                    replay_state: &mut replay_state,
                    subscribers: &mut subscribers,
                    queue: &mut queue,
                    next_queue_sequence: &mut next_queue_sequence,
                    pending_inputs: &mut pending_inputs,
                    held_controls: &mut held_controls,
                    rx: &mut rx,
                    project_moves: &mut project_moves,
                    accepted_human_inputs: &accepted_human_inputs,
                },
            )
            .await
            {
                InitialFollowUpDispatch::Sent => {}
                InitialFollowUpDispatch::Retained(input) => initial_follow_up = Some(input),
                InitialFollowUpDispatch::Terminated => return,
            }
        }
        let mut supervisor_state = supervisor::SupervisorState::new(
            &status_handle.snapshot().await,
            supervisor_settings_rx.borrow().settings,
            Instant::now(),
        );
        let mut last_supervisor_settings = *supervisor_settings_rx.borrow();
        // Carries the activity counter the verdict was launched under, which is
        // the whole staleness check: if it still matches, nothing happened in
        // this conversation while the call was out.
        let (supervisor_verdict_tx, mut supervisor_verdict_rx) = mpsc::unbounded_channel::<(
            u64,
            Result<supervisor::SupervisionVerdict, supervisor::SupervisionFailure>,
        )>();
        let mut published_activity = status_handle.snapshot().await.activity();
        let mut published_move_gate = None;
        loop {
            let move_gate = project_moves.scheduled.is_some();
            if published_move_gate != Some(move_gate) {
                published_move_gate = Some(move_gate);
                if queue
                    .iter()
                    .any(|queued| queued.entry.queued_for_project_move != move_gate)
                {
                    for queued in &mut queue {
                        queued.entry.queued_for_project_move = move_gate;
                    }
                    update_queued_messages_snapshot(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        &queue,
                        &status_handle,
                    )
                    .await;
                }
            }
            if event_log.accounting_storage_failed {
                tool_publication.close();
                if let Some(backend) = backend.take() {
                    backend.shutdown().await;
                }
                status_handle
                    .update(|status| {
                        status.terminated = true;
                        status.is_thinking = false;
                        status.turn_completed = true;
                        status.activity_counter = status.activity_counter.saturating_add(1);
                    })
                    .await;
                park_terminal_agent(
                    &session_store,
                    &transcript_store,
                    current_session_id.as_ref(),
                    &mut pending_alias,
                    &mut current_start,
                    &start_tx,
                    &mut event_log,
                    &replay_state,
                    &mut latest_output,
                    &mut subscribers,
                    &mut pending_inputs,
                    &mut held_controls,
                    &mut rx,
                    &status_handle,
                    &accepted_human_inputs,
                    &mut project_moves,
                )
                .await;
                return;
            }
            if matches!(lifecycle, ActorLifecycle::Closing) {
                tool_publication.close();
                reject_held_agent_controls(&mut held_controls, DELIVERY_REJECTED_CLOSING);
            }
            if actor_native_registrations.load(Ordering::SeqCst) == 0
                && let Some(movement) = project_moves.pending.as_mut()
                && matches!(movement.stage, ProjectMoveStage::Registration)
            {
                let emitter = workspace_emitter.clone();
                let project_id = movement.project_id.clone();
                let roots = movement.roots.clone();
                movement.stage = ProjectMoveStage::Children(Box::pin(async move {
                    emitter
                        .move_native_children(project_id, roots)
                        .await
                        .map_err(|error| {
                            ProjectMoveFailure::Unreconciled(format!(
                                "Native child project state could not be committed: {error}"
                            ))
                        })
                }));
            }
            // Background tool calls stay open until they finish, so a settled
            // turn may still have open calls.
            let turn_settled = !in_turn && !backend_typing && pending_tool_response_ids.is_empty();
            if turn_settled && let Some(reply) = replacement_reply.take() {
                let _ = reply.send(Ok(()));
            }
            let has_background_work = status_handle.snapshot().await.has_background_work;
            if turn_settled
                && has_background_work
                && project_moves.pending.is_none()
                && project_moves.entry_pending.is_none()
                && project_moves.entry_execution.is_none()
                && !project_moves.restart_boundary_reached
                && let Some(movement) = project_moves.scheduled.take()
            {
                drop(movement.guard);
                tracing::info!("Cancelled scheduled project entry blocked by background work");
                append_event(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    FrameKind::AgentError,
                    &AgentErrorPayload {
                        agent_id: current_start.agent_id.clone(),
                        code: AgentErrorCode::Internal,
                        message: BACKGROUND_WORK_MOVE_REJECTION.to_owned(),
                        fatal: false,
                    },
                )
                .await;
                pending_inputs.push_front(AgentInput::SendMessage(SendMessagePayload {
                    message: format!(
                        "Tyde cancelled your scheduled project entry. {BACKGROUND_WORK_MOVE_REJECTION}"
                    ),
                    images: None,
                    origin: Some(MessageOrigin::System),
                    tool_response: None,
                }));
            }
            let project_entry_quiescent =
                turn_settled && open_tool_call_ids.is_empty() && !has_background_work;
            if project_entry_quiescent
                && project_moves
                    .scheduled
                    .as_ref()
                    .is_some_and(|movement| movement.restarts_backend)
            {
                // Native goals may start another turn before the catalog grants
                // entry. The accepted boundary still owns the stop/reopen.
                project_moves.restart_boundary_reached = true;
            }
            let project_entry_ready = project_moves.pending.is_none()
                && project_moves.scheduled.is_some()
                && actor_native_registrations.load(Ordering::SeqCst) == 0
                && !project_move_waiting_for_backend
                && matches!(lifecycle, ActorLifecycle::Running)
                && (project_entry_quiescent || project_moves.restart_boundary_reached)
                && !compaction_blocked
                && active_compaction.is_none()
                && context_compaction.is_none()
                && !resume_replay_gate_pending;
            if project_moves.scheduled.is_some()
                && tracing::enabled!(target: "tyde_project_entry_diagnostic", tracing::Level::INFO)
            {
                let background_work = status_handle.snapshot().await.has_background_work;
                tracing::info!(target: "tyde_project_entry_diagnostic",
                    project_entry_ready, in_turn, backend_typing, idle_transition_armed,
                    project_move_waiting_for_backend,
                    running = matches!(lifecycle, ActorLifecycle::Running),
                    compaction_blocked, active_compaction = active_compaction.is_some(),
                    context_compaction = context_compaction.is_some(), resume_replay_gate_pending,
                    pending_responses = pending_tool_response_ids.len(), open_tools = open_tool_call_ids.len(),
                    background_work,
                    grant_pending = project_moves.entry_pending.is_some(), grant_received = project_moves.entry_execution.is_some(),
                    queue_len = queue.len(), "actor project entry eligibility");
            }
            if project_moves.scheduled.is_none() {
                project_moves.entry_pending = None;
                project_moves.entry_execution = None;
                project_moves.restart_boundary_reached = false;
            }
            if project_entry_ready
                && project_moves.entry_pending.is_none()
                && project_moves.entry_execution.is_none()
                && let Some(movement) = project_moves.scheduled.as_ref()
            {
                match movement.project_store.enter_scheduled_project(
                    current_start.agent_id.clone(),
                    current_start.project_id.clone(),
                    movement.project_id.clone(),
                    current_start.workspace_roots.clone(),
                ) {
                    Ok(pending) => project_moves.entry_pending = Some(pending),
                    Err(error) => project_moves.entry_execution = Some(Err(error)),
                }
            }
            if project_entry_ready && let Some(mut execution) = project_moves.entry_execution.take()
            {
                let movement = project_moves
                    .scheduled
                    .as_ref()
                    .expect("scheduled entry owns its execution");
                let target = match &mut execution {
                    Ok(execution) => Ok((
                        std::mem::take(&mut execution.roots),
                        execution.destination.take().map(|project| *project),
                    )),
                    Err(error) => Err(ProjectMoveFailure::Rejected(error.clone())),
                };
                let (restart_cancel, restart_cancel_requests) =
                    watch::channel(BackendRestartCancel::None);
                let (roots, stage) = match target {
                    Ok((roots, destination)) => {
                        let stage = begin_project_move_stage(AgentProjectMoveRequest {
                            backend: &mut backend,
                            events: &mut events,
                            session_store: &session_store,
                            session_id: current_session_id.as_ref(),
                            current_start: &current_start,
                            native_registrations: &actor_native_registrations,
                            execution_scope: &execution_scope,
                            spawn_config: &compaction_spawn_config,
                            session_settings: &current_session_settings,
                            use_mock_backend,
                            project_id: movement.project_id.clone(),
                            destination,
                            roots: roots.clone(),
                            restart_cancel: restart_cancel_requests,
                            restart_source: &mut project_moves.restart_source,
                            restart_source_drained: &mut project_moves.restart_source_drained,
                        });
                        (roots, stage)
                    }
                    Err(error) => (Vec::new(), rejected_project_move_stage(error)),
                };
                project_moves.pending = Some(PendingAgentProjectMove {
                    project_id: movement.project_id.clone(),
                    roots,
                    stage,
                    origin: ProjectMoveOrigin::Scheduled { execution },
                    readiness_epoch: project_readiness_epoch,
                    restart_typing_published: std::mem::take(&mut project_moves.idle_withheld),
                    restart_cancel,
                });
            }
            if project_moves.idle_withheld
                && project_moves.pending.is_none()
                && !project_entry_ready
            {
                project_moves.idle_withheld = false;
                publish_backend_restart_typing(
                    BackendRestartTypingContext {
                        canonical_stream: &canonical_stream,
                        event_log: &mut event_log,
                        subscribers: &mut subscribers,
                        replay_state: &mut replay_state,
                        status_handle: &status_handle,
                    },
                    false,
                )
                .await;
            }
            latest_output
                .observe_event_log(&event_log)
                .expect("typed agent replay log must project latest output");
            observe_timing_status(&mut event_log).await;
            publish_activity_change(&status_handle, &mut published_activity, &mut subscribers)
                .await;
            // The loop turns whenever a backend event or command lands, which
            // is exactly when this agent's status can have changed, so the
            // supervisor sees every transition without polling anything.
            let mut supervisor_settings = *supervisor_settings_rx.borrow();
            if current_start.swarm_membership.is_some() {
                supervisor_settings.settings.enabled = false;
            }
            if supervisor_settings != last_supervisor_settings {
                supervisor_state.apply_settings_change(
                    last_supervisor_settings.settings,
                    supervisor_settings.settings,
                    Instant::now(),
                );
                last_supervisor_settings = supervisor_settings;
            }
            let usage_signal = usage_limits_rx.borrow().clone();
            let usage_settings = usage_signal.settings;
            let resume_below_percent = usage_settings
                .stop_used_percent
                .min(protocol::usage_resume_below_percent());
            let usage_report = usage_limit_report(&usage_signal, backend_kind);
            let exceeded = usage_report
                .map(|report| {
                    report
                        .buckets
                        .iter()
                        .filter(|bucket| {
                            usage_limit_used(bucket)
                                .is_some_and(|used| used >= usage_settings.stop_used_percent)
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if project_moves.pending.is_none()
                && usage_settings.enabled
                && !exceeded.is_empty()
                && usage_pause.is_none()
                && matches!(lifecycle, ActorLifecycle::Running)
            {
                let resume_turn = in_turn && !resume_replay_gate_pending;
                usage_pause = Some(UsageLimitPause {
                    held_buckets: exceeded.clone(),
                    resume_turn,
                    ..UsageLimitPause::default()
                });
                tracing::info!(agent_id = %current_start.agent_id, ?backend_kind, threshold = usage_settings.stop_used_percent, report = ?usage_report, exceeded = ?exceeded, resume_turn, "pausing agent for usage limit");
                append_chat_event(&canonical_stream, &mut event_log, &mut subscribers,
                    &mut replay_state, &usage_limit_notice(format!(
                        "Usage limit pause: {} (pause threshold {}%). Queued work is held until a fresh report confirms each blocking quota is below {resume_below_percent}%. Cancel continuation in the composer to stop automatic continuation.",
                        exceeded.iter().filter_map(|bucket| usage_limit_used(bucket).map(|used| format!("{} at {used}%", bucket.label))).collect::<Vec<_>>().join(", "),
                        usage_settings.stop_used_percent))).await;
                if resume_turn {
                    backend.as_ref().expect("live backend").interrupt().await;
                }
            }
            if let Some(pause) = usage_pause.as_mut() {
                for bucket in &exceeded {
                    if let Some(held) = pause
                        .held_buckets
                        .iter_mut()
                        .find(|held| held.id == bucket.id)
                    {
                        *held = bucket.clone();
                    } else {
                        pause.held_buckets.push(bucket.clone());
                    }
                }
                if let Some(reply) = pause.compaction_reply.as_mut() {
                    match reply.try_recv() {
                        Ok(Ok(operation)) => {
                            pause.compaction_operation = Some(operation);
                            pause.compaction_reply = None;
                        }
                        Ok(Err(error)) => {
                            pause.compaction_reply = None;
                            pause
                                .record_compaction_failure(&error, CompactionMutation::NotObserved);
                            tracing::warn!(agent_id = %current_start.agent_id, %error, attempts = pause.compaction_attempts, retry_after_ms = ?pause.compaction_retry_after_ms, "usage compaction could not start");
                            append_chat_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &mut replay_state,
                                &usage_limit_notice(pause.compaction_failure_notice(&error)),
                            )
                            .await;
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            pause.compaction_reply = None;
                            pause.compaction_failed = true;
                            append_chat_event(&canonical_stream, &mut event_log, &mut subscribers,
                                &mut replay_state, &usage_limit_notice("Usage limit compaction failed: coordinator closed before confirming admission. Automatic continuation is held.".to_owned())).await;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                if let Some(operation) = pause.compaction_operation.as_ref() {
                    let terminal = event_log
                        .iter()
                        .rev()
                        .filter(|env| env.kind == FrameKind::ContextCompactionNotify)
                        .filter_map(|env| {
                            env.parse_payload::<ContextCompactionNotifyPayload>().ok()
                        })
                        .find(|payload| &payload.operation_id == operation);
                    if let Some(terminal) = terminal {
                        match terminal.status {
                            ContextCompactionStatus::Completed => pause.compaction_operation = None,
                            ContextCompactionStatus::Failed { mutation, .. } => {
                                pause.compaction_operation = None;
                                let message = terminal
                                    .message
                                    .as_deref()
                                    .unwrap_or("Unknown compaction failure");
                                pause.record_compaction_failure(message, mutation);
                                tracing::warn!(agent_id = %current_start.agent_id, message, ?mutation, attempts = pause.compaction_attempts, retry_after_ms = ?pause.compaction_retry_after_ms, "usage compaction failed");
                                append_chat_event(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &mut replay_state,
                                    &usage_limit_notice(pause.compaction_failure_notice(message)),
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                }
                let capacity_available = usage_report.is_some_and(|report| {
                    pause.held_buckets.iter().all(|held| {
                        report.retired_buckets.contains(&held.id)
                            || report.buckets.iter().any(|current| {
                                current.id == held.id
                                    && usage_limit_used(current)
                                        .is_some_and(|used| used < resume_below_percent)
                            })
                    }) && exceeded.is_empty()
                });
                pause.compaction_needed |= usage_settings.compact_enabled
                    && activity_stats
                        .stats
                        .current_context_usage
                        .as_ref()
                        .and_then(protocol::CurrentContextUsage::known)
                        .is_some_and(|(tokens, window)| {
                            window > 0
                                && tokens.saturating_mul(100)
                                    >= window.saturating_mul(u64::from(
                                        usage_settings.compact_context_percent,
                                    ))
                        });
                let compact_due = usage_settings.compact_enabled && pause.compaction_needed;
                let compaction_pending = compact_due
                    && (pause.compaction_attempts == 0
                        || pause.compaction_retry_after_ms.is_some());
                let compaction_headroom = usage_report.is_some_and(|report| {
                    pause.held_buckets.iter().all(|held| {
                        report.retired_buckets.contains(&held.id)
                            || report.buckets.iter().any(|current| {
                                current.id == held.id
                                    && usage_limit_used(current).is_some_and(|used| used < 100)
                            })
                    }) && !report
                        .buckets
                        .iter()
                        .any(|bucket| usage_limit_used(bucket).is_some_and(|used| used >= 100))
                });
                if compaction_pending
                    && !compaction_headroom
                    && pause.compaction_retry_after_ms.is_none()
                {
                    pause.compaction_retry_after_ms = Some(now_ms());
                }
                let retry_ready = pause.compaction_retry_after_ms.is_none_or(|failed_at_ms| {
                    capacity_available
                        && usage_signal.snapshots.iter().any(|snapshot| {
                            snapshot.backend_kind == backend_kind
                                && snapshot.retrieved_at_ms > failed_at_ms
                        })
                        && usage_report.is_some_and(|report| {
                            report
                                .observed_at_ms
                                .is_none_or(|observed| observed > failed_at_ms)
                        })
                });
                pause.phase = if pause.compaction_failed {
                    protocol::UsageLimitPausePhase::RecoveryFailed
                } else if pause.compaction_reply.is_some() || pause.compaction_operation.is_some() {
                    protocol::UsageLimitPausePhase::Compacting
                } else if compaction_pending && (!compaction_headroom || !retry_ready) {
                    protocol::UsageLimitPausePhase::CompactionDeferred
                } else if compaction_pending || capacity_available {
                    protocol::UsageLimitPausePhase::WaitingForIdle
                } else {
                    protocol::UsageLimitPausePhase::WaitingForQuota
                };
                if usage_settings.enabled
                    && compaction_pending
                    && compaction_headroom
                    && retry_ready
                    && !pause.compaction_failed
                    && pause.compaction_reply.is_none()
                    && pause.compaction_operation.is_none()
                    && !in_turn
                    && !resume_replay_gate_pending
                    && context_compaction.is_none()
                    && active_compaction.is_none()
                    && open_tool_call_ids.is_empty()
                    && pending_tool_response_ids.is_empty()
                {
                    pause.compaction_attempts += 1;
                    pause.compaction_retry_after_ms = None;
                    pause.phase = protocol::UsageLimitPausePhase::Compacting;
                    tracing::info!(agent_id = %current_start.agent_id, attempt = pause.compaction_attempts, "starting usage pause compaction");
                    let (reply, result) = oneshot::channel();
                    pause.compaction_reply = Some(result);
                    let _ = actor_tx.send(AgentCommand::RequestContextCompaction {
                        trigger: CompactionTrigger::UsageLimitRequested,
                        focus: Some("Preserve the unfinished task and next steps so work can continue after the usage quota resets.".to_owned()),
                        barrier_timeout: Duration::from_secs(300),
                        inactivity_gate: None,
                        reply,
                    });
                } else if (!usage_settings.enabled
                    || (capacity_available
                        && !compaction_pending
                        && !pause.compaction_failed
                        && pause.compaction_reply.is_none()
                        && pause.compaction_operation.is_none()))
                    && !in_turn
                    && context_compaction.is_none()
                    && active_compaction.is_none()
                    && pause.compaction_reply.is_none()
                    && pause.compaction_operation.is_none()
                    && !resume_replay_gate_pending
                    && backend.is_some()
                {
                    let queued_user_work = queue
                        .iter()
                        .any(|entry| entry.origin != Some(MessageOrigin::Supervisor))
                        || initial_follow_up
                            .as_ref()
                            .is_some_and(|input| input.origin != Some(MessageOrigin::Supervisor))
                        || pending_inputs.iter().any(|input| {
                            matches!(input,
                            AgentInput::SendMessage(message) | AgentInput::SteerMessage(message)
                                if message.origin != Some(MessageOrigin::Supervisor))
                        });
                    let queue_len = queue.len();
                    let mut retained_supervisor = false;
                    queue.retain(|entry| {
                        if entry.origin != Some(MessageOrigin::Supervisor) {
                            return true;
                        }
                        let retain = !queued_user_work && !retained_supervisor;
                        retained_supervisor = true;
                        retain
                    });
                    if queue.len() != queue_len {
                        tracing::info!(agent_id = %current_start.agent_id, removed = queue_len - queue.len(), "coalesced supervisor continuations during usage recovery");
                        update_queued_messages_snapshot(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &queue,
                            &status_handle,
                        )
                        .await;
                    }
                    let resume_turn = pause.resume_turn;
                    let has_held_work = resume_turn
                        || !queue.is_empty()
                        || !pending_inputs.is_empty()
                        || initial_follow_up.is_some();
                    tracing::info!(agent_id = %current_start.agent_id, ?backend_kind, enabled = usage_settings.enabled, threshold = usage_settings.stop_used_percent, report = ?usage_report, held_buckets = ?pause.held_buckets, resume_turn, "releasing usage limit pause");
                    usage_pause = None;
                    append_chat_event(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        &mut replay_state,
                        &usage_limit_notice(
                            if has_held_work {
                                "Usage limit pause ended. Resuming held work."
                            } else {
                                "Usage limit pause ended. No automatic continuation is pending."
                            }
                            .to_owned(),
                        ),
                    )
                    .await;
                    if initial_follow_up
                        .as_ref()
                        .is_some_and(|input| input.origin != Some(MessageOrigin::HostRestart))
                        && let Some(input) = initial_follow_up.take()
                    {
                        pending_inputs.push_front(AgentInput::SendMessage(input));
                    }
                    if !queue.is_empty() && pending_inputs.is_empty() {
                        let dispatch = release_context_compaction_barrier(
                            backend.as_ref().expect("live backend"),
                            &mut queue,
                            &mut in_turn,
                            &mut idle_transition_armed,
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &current_start.agent_id,
                            &status_handle,
                            &review_registry,
                            false,
                        )
                        .await;
                        if dispatch == QueuedMessageDispatchOutcome::Closed {
                            terminalize_closed_queue_dispatch(QueueDispatchTerminalContext {
                                accepting_input: &accepting_input_task,
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                queue: &mut queue,
                                session_store: &session_store,
                                transcript_store: &transcript_store,
                                context_compaction: &mut context_compaction,
                                activity_stats: &mut activity_stats,
                                current_session_id: current_session_id.as_ref(),
                                pending_alias: &mut pending_alias,
                                current_start: &mut current_start,
                                start_tx: &start_tx,
                                latest_output: &mut latest_output,
                                pending_inputs: &mut pending_inputs,
                                held_controls: &mut held_controls,
                                rx: &mut rx,
                                project_moves: &mut project_moves,
                                open_tool_call_ids: &mut open_tool_call_ids,
                                pending_tool_response_ids: &mut pending_tool_response_ids,
                                active_agent_await_ids: &mut active_agent_await_ids,
                                accepted_human_inputs: &accepted_human_inputs,
                            })
                            .await;
                            return;
                        }
                    } else if resume_turn && pending_inputs.is_empty() {
                        pending_inputs.push_back(AgentInput::SendMessage(SendMessagePayload {
                            message: "The usage pause has ended. Continue the interrupted task from where you stopped.".to_owned(),
                            images: None, origin: Some(MessageOrigin::Supervisor), tool_response: None,
                        }));
                    }
                }
            }
            let usage_paused = usage_pause.is_some();
            // A pause holds queued work, never an agent-control caller.
            if usage_paused {
                reject_held_agent_controls(&mut held_controls, DELIVERY_REJECTED_USAGE_PAUSED);
            }
            // The retained restart continuation goes out the first time the
            // agent is idle and unheld; the dispatch barrier keeps the queue
            // behind it until then.
            let restart_continuation_dispatchable = !resume_replay_gate_pending
                && !usage_paused
                && !in_turn
                && context_compaction.is_none()
                && matches!(lifecycle, ActorLifecycle::Running)
                && !status_handle.restarting()
                && initial_follow_up
                    .as_ref()
                    .is_some_and(|input| input.origin == Some(MessageOrigin::HostRestart));
            let pause_snapshot = usage_pause
                .as_ref()
                .map(|pause| protocol::UsageLimitPauseState {
                    resume_interrupted_turn: pause.resume_turn,
                    compaction_failed: pause.compaction_failed,
                    phase: pause.phase,
                    resume_below_percent,
                });
            if activity_stats.stats.usage_limit_pause != pause_snapshot {
                if let Some(snapshot) = &pause_snapshot
                    && activity_stats
                        .stats
                        .usage_limit_pause
                        .as_ref()
                        .is_none_or(|previous| previous.phase != snapshot.phase)
                {
                    tracing::info!(agent_id = %current_start.agent_id, phase = ?snapshot.phase, "usage pause recovery state changed");
                    append_chat_event(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        &mut replay_state,
                        &usage_limit_notice(snapshot.status_message()),
                    )
                    .await;
                }
                activity_stats.stats.usage_limit_pause = pause_snapshot;
                upsert_activity_stats_snapshot(
                    &canonical_stream,
                    &mut event_log,
                    &mut subscribers,
                    &current_start.agent_id,
                    &activity_stats,
                )
                .await;
            }
            let has_background_work =
                replay_state
                    .active_tool_progress
                    .values()
                    .any(|progress| match &progress.update {
                        protocol::ToolProgressUpdate::Workflow(_)
                        | protocol::ToolProgressUpdate::SubAgent(_) => true,
                        protocol::ToolProgressUpdate::Other { .. } => {
                            progress.execution_mode == ToolExecutionMode::Background
                        }
                        protocol::ToolProgressUpdate::AgentControl(_) => false,
                    });
            if status_handle.snapshot().await.has_background_work != has_background_work {
                status_handle
                    .update(|status| status.has_background_work = has_background_work)
                    .await;
            }
            let supervisor_status = status_handle.snapshot().await;
            supervisor_state.observe(
                &supervisor_status,
                supervisor_settings.settings,
                &event_log,
                active_compaction.is_some() || context_compaction.is_some(),
                !replay_state.active_background_progress.is_empty(),
                Instant::now(),
            );
            let supervisor_deadline = if project_moves.pending.is_some()
                || usage_paused
                || supervisor_status.goal.is_some()
            {
                None
            } else {
                supervisor_state
                    .next_deadline(supervisor_settings.settings, supervisor_settings.epoch)
            };
            let stall_timeout = Duration::from_secs(u64::from(
                supervisor_settings.settings.stall_timeout_seconds,
            ));
            // The turn's own start counts as progress, so a backend that goes
            // silent immediately is measured from when it began rather than
            // from an older event. One interrupt per window: a backend that
            // swallows the first gets another a full window later, not a loop.
            let stall_deadline = (project_moves.pending.is_none()
                && !usage_paused
                && supervisor_status.goal.is_none()
                && supervisor_settings.settings.enabled
                && supervisor_settings.settings.stall_timeout_enabled
                && in_turn)
                .then(|| {
                    [
                        supervisor_status.turn_started_at,
                        last_backend_event_at,
                        last_stall_interrupt_at,
                    ]
                    .into_iter()
                    .flatten()
                    .max()
                    .and_then(|at| at.checked_add(stall_timeout))
                })
                .flatten();
            let supervisor_sleep = tokio::time::sleep_until(
                supervisor_deadline
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400))
                    .into(),
            );
            let stall_sleep = tokio::time::sleep_until(
                stall_deadline
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400))
                    .into(),
            );
            tokio::pin!(supervisor_sleep);
            tokio::pin!(stall_sleep);
            let keep_working_lane = lane_keep_working_rx
                .borrow_and_update()
                .values()
                .find_map(|agents| agents.get(&current_start.agent_id).cloned());
            if let Some(lane) = keep_working_lane
                && lane_wake.deadline.is_none()
                && backend.is_some()
                && matches!(lifecycle, ActorLifecycle::Running)
                && !in_turn
                && !supervisor_status.terminated
                && !supervisor_status.is_active()
                && !supervisor_status.is_user_response_pending()
                && !supervisor_status.has_background_work
                && queue.is_empty()
                && pending_inputs.is_empty()
                && held_controls.is_empty()
                && initial_follow_up.is_none()
                && project_moves.pending.is_none()
                && project_moves.scheduled.is_none()
                && project_moves.entry_pending.is_none()
                && !resume_replay_gate_pending
                && !usage_paused
                && context_compaction.is_none()
                && active_compaction.is_none()
                && !compaction_blocked
                && let context = supervisor::supervision_context_snapshot(&event_log)
                && context.last_user_message.is_some()
                && !context.cancelled_since_user_message
            {
                tracing::info!(agent_id = %current_start.agent_id, "waking idle agent in keep-working lane");
                pending_inputs.push_back(AgentInput::SendMessage(SendMessagePayload {
                    message: format!(
                        "Lane \"{lane}\" doesn't allow going idle. Keep working on your task."
                    ),
                    images: None,
                    origin: Some(MessageOrigin::LaneKeepWorking),
                    tool_response: None,
                }));
            }
            let held_control_releasable = held_controls.front().is_some_and(|held| {
                !(in_turn && held.redirect == RunningTurnRedirect::ReplacementOnIdle)
                    && project_moves.pending.is_none()
                    && matches!(lifecycle, ActorLifecycle::Running)
                    && tychat_handoff.is_none()
                    && pending_inputs.is_empty()
                    && initial_follow_up.is_none()
                    && project_moves.scheduled.is_none()
                    && project_moves.entry_pending.is_none()
                    && !resume_replay_gate_pending
                    && !usage_paused
                    && context_compaction.is_none()
                    && active_compaction.is_none()
                    && !compaction_blocked
                    && match held.release {
                        HeldControlRelease::Redirect => true,
                        HeldControlRelease::NextTurn { idle_seen } => idle_seen,
                    }
            });
            let project_move_in_flight = project_moves.pending.is_some();
            let backend_restart_in_flight =
                project_moves.pending.as_ref().is_some_and(|movement| {
                    matches!(movement.stage, ProjectMoveStage::BackendRestart(_))
                });
            if backend_restart_in_flight
                && let Some(movement) = project_moves.pending.as_mut()
                && !movement.restart_typing_published
            {
                // The process is gone until the destination resumes, so this
                // is the only source of working state across the move.
                movement.restart_typing_published = true;
                publish_backend_restart_typing(
                    BackendRestartTypingContext {
                        canonical_stream: &canonical_stream,
                        event_log: &mut event_log,
                        subscribers: &mut subscribers,
                        replay_state: &mut replay_state,
                        status_handle: &status_handle,
                    },
                    true,
                )
                .await;
            }
            tokio::select! {
                result = async {
                        match project_moves.pending.as_mut() {
                            Some(movement) => match &mut movement.stage {
                                ProjectMoveStage::Provider(operation) | ProjectMoveStage::Children(operation) => ProjectMoveStageResult::Plain(operation.as_mut().await),
                                ProjectMoveStage::BackendRestart(restart) => ProjectMoveStageResult::Restart(Box::new(restart.as_mut().await)),
                                ProjectMoveStage::Publication if actor_native_registrations.load(Ordering::SeqCst) == 0 => ProjectMoveStageResult::Plain(Ok(())),
                                ProjectMoveStage::Registration | ProjectMoveStage::Publication => std::future::pending().await,
                            },
                            None => std::future::pending().await,
                        }
                    }, if project_moves.pending.is_some() => {
                        let result = match result {
                            ProjectMoveStageResult::Plain(result) => result,
                            ProjectMoveStageResult::Restart(outcome) => {
                                project_moves.restart_source = None;
                                project_moves.restart_source_drained = None;
                                let (binding, result) = match *outcome {
                                    BackendRestartOutcome::Refused { backend: (running, running_events), error } => {
                                        backend = Some(running);
                                        events = running_events;
                                        (None, Err(ProjectMoveFailure::Rejected(error)))
                                    }
                                    BackendRestartOutcome::Moved(binding) => (Some(binding), Ok(())),
                                    BackendRestartOutcome::Restored { binding, error } => {
                                        (Some(binding), Err(ProjectMoveFailure::Rejected(error)))
                                    }
                                    BackendRestartOutcome::Abandoned => {
                                        relocation_wake = None;
                                        (None, Err(ProjectMoveFailure::Rejected(crate::backend::PROJECT_ENTRY_CANCELLED.to_owned())))
                                    }
                                    BackendRestartOutcome::Lost(error) => {
                                        relocation_wake = None;
                                        (None, Err(ProjectMoveFailure::Unreconciled(error)))
                                    }
                                };
                                if let Some(binding) = binding {
                                    relocation_wake = binding.backend.workspace_relocation_wake();
                                    let capability = binding.backend.compaction_capability();
                                    backend = Some(binding.backend);
                                    events = binding.events;
                                    execution_scope = binding.scope;
                                    if let Some(session_id) = current_session_id.as_ref() {
                                        upsert_context_compaction_capability(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &ContextCompactionCapabilityPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                logical_session_id: session_id.clone(),
                                                availability: crate::host::requested_compaction_availability(
                                                    &capability,
                                                    &crate::host::CompactionRoutingPolicy::default(),
                                                    transcript_is_authoritative(&transcript_store, session_id).await,
                                                ),
                                            },
                                        )
                                        .await;
                                    }
                                }
                                result
                            }
                        };
                        let movement = project_moves.pending.as_mut().expect("project move owns its completion");
                        if result.is_ok() {
                            match movement.stage {
                                ProjectMoveStage::Provider(_) | ProjectMoveStage::BackendRestart(_) => {
                                    current_start.project_id = movement.project_id.clone();
                                    current_start.workspace_roots = movement.roots.clone();
                                    overwrite_agent_start_payload(&mut event_log, &current_start);
                                    start_tx.send_replace(current_start.clone());
                                    movement.stage = ProjectMoveStage::Registration;
                                    continue;
                                }
                                ProjectMoveStage::Children(_) => {
                                    movement.stage = ProjectMoveStage::Publication;
                                    continue;
                                }
                                ProjectMoveStage::Publication => {}
                                ProjectMoveStage::Registration => unreachable!("registration waits for its settled event"),
                            }
                        }
                        let movement_job = project_moves.pending.take().expect("project move owns its completion");
                        let mut result = result.map(|()| current_start.clone());
                        let readiness_changed = movement_job.readiness_epoch != project_readiness_epoch;
                        let cancelled = *movement_job.restart_cancel.borrow() != BackendRestartCancel::None;
                        if cancelled {
                            answer_interrupts_consumed_by_cancelled_restart(&mut project_moves.held_commands);
                        }
                        // A delivered continuation owns the working state from
                        // here; every other ending has nothing left to clear it.
                        if movement_job.restart_typing_published
                            && (!matches!(movement_job.origin, ProjectMoveOrigin::Scheduled { .. })
                                || matches!(&result, Err(ProjectMoveFailure::Unreconciled(_) | ProjectMoveFailure::Busy))
                                || usage_paused
                                || cancelled)
                        {
                            publish_backend_restart_typing(
                                BackendRestartTypingContext {
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    replay_state: &mut replay_state,
                                    status_handle: &status_handle,
                                },
                                false,
                            )
                            .await;
                        }
                        match movement_job.origin {
                            ProjectMoveOrigin::Scheduled { execution } => {
                                let movement = project_moves.scheduled.take().expect("scheduled move retains its reservation");
                                if let Ok(execution) = execution {
                                    use crate::host::lifecycle::ProjectEntryOutcome;
                                    match &mut result {
                                        Ok(_) => execution.complete(ProjectEntryOutcome::Committed),
                                        Err(ProjectMoveFailure::Busy) => {
                                            execution.complete(ProjectEntryOutcome::BackendBusy)
                                        }
                                        Err(ProjectMoveFailure::Rejected(_)) => {
                                            execution.complete(ProjectEntryOutcome::Rejected)
                                        }
                                        Err(ProjectMoveFailure::Unreconciled(message)) => {
                                            if let Err(error) = execution.retire().await {
                                                tracing::error!("Cannot withdraw failed project entry restoration");
                                                *message =
                                                    format!("{message}; conversation retirement failed: {error}");
                                            }
                                        }
                                    }
                                }
                                let fatal = matches!(&result, Err(ProjectMoveFailure::Unreconciled(_)));
                                match result {
                                    Err(ProjectMoveFailure::Busy) => {
                                        tracing::info!(target: "tyde_project_entry_diagnostic", "actor relocation result busy");
                                        tracing::info!(
                                            "Keeping scheduled project entry pending until backend work settles"
                                        );
                                        project_moves.scheduled = Some(movement);
                                        project_move_waiting_for_backend = !readiness_changed;
                                    }
                                    Ok(start) => {
                                        drop(movement.guard);
                                        broadcast_live_event(
                                            &mut subscribers,
                                            FrameKind::AgentProjectChanged,
                                            &start,
                                        )
                                        .await;
                                        if !cancelled { pending_inputs.push_front(AgentInput::SendMessage(SendMessagePayload {
                                            message: format!("Tyde has moved this conversation into project {}. Your workspace roots are now {}. Continue the user's task in this project. Reviews target this project; do not edit another workbench by changing shell directories.",
                                                movement.project_id.as_ref().map_or_else(|| "Home (no project)".to_owned(), ToString::to_string), current_start.workspace_roots.join(", ")),
                                            images: None, origin: Some(MessageOrigin::System), tool_response: None,
                                        })); }
                                    }
                                    Err(
                                        ProjectMoveFailure::Rejected(message)
                                        | ProjectMoveFailure::Unreconciled(message),
                                    ) => {
                                        drop(movement.guard);
                                        tracing::error!(fatal, "Scheduled project entry failed");
                                        if fatal {
                                            // Restart may begin as soon as the fatal error is
                                            // visible, before native shutdown has settled.
                                            status_handle.withdraw_recovery().await;
                                        }
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message,
                                                fatal,
                                            },
                                        )
                                        .await;
                                        if fatal {
                                            accepting_input_task.store(false, Ordering::SeqCst);
                                            lifecycle = ActorLifecycle::Closing;
                                            close_deadline = Some(tokio::time::Instant::now());
                                        } else if !cancelled {
                                            pending_inputs.push_front(AgentInput::SendMessage(
                                                SendMessagePayload {
                                                    message: SCHEDULED_ENTRY_FAILED_MESSAGE.to_owned(),
                                                    images: None,
                                                    origin: Some(MessageOrigin::System),
                                                    tool_response: None,
                                                },
                                            ));
                                        }
                                    }
                                }

                            }
                            ProjectMoveOrigin::Immediate { reply } => {
                                let result = match result {
                                    Ok(start) => {
                                        broadcast_live_event(&mut subscribers, FrameKind::AgentProjectChanged, &start).await;
                                        Ok(start)
                                    }
                                    Err(ProjectMoveFailure::Busy) => Err(crate::backend::WorkspaceRelocationError::Busy.to_string()),
                                    Err(ProjectMoveFailure::Rejected(message)) => Err(message),
                                    Err(ProjectMoveFailure::Unreconciled(message)) => {
                                        accepting_input_task.store(false, Ordering::SeqCst);
                                        lifecycle = ActorLifecycle::Closing;
                                        close_deadline = Some(tokio::time::Instant::now());
                                        Err(message)
                                    }
                                };
                                let _ = reply.send(result);
                            }
                        }
                        if backend.is_none() {
                            // Only a restart that did not resume anywhere gets
                            // here; there is no process left to wait for, and a
                            // Close held behind the restart is answered now.
                            let held_close = project_moves.held_commands.iter()
                                .position(|command| matches!(command, AgentCommand::Close { .. }))
                                .and_then(|index| project_moves.held_commands.remove(index));
                            let reply = close_reply.take().or(match held_close {
                                Some(AgentCommand::Close { reply }) => Some(reply),
                                _ => None,
                            });
                            terminalize_live_activity(
                                LiveActivityTerminalContext {
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    active_agent_await_ids: &mut active_agent_await_ids,
                                },
                                LiveActivityTerminalStatus::Stopped,
                                "agent closed",
                            )
                            .await;
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(&accepting_input_task, &status_handle, reply, ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                    }

                    result = async {
                        match project_moves.entry_pending.as_mut() {
                        Some(pending) => match pending.await {
                            Ok(result) => result,
                            Err(_) => Err("Project lifecycle stopped before entry".to_owned()),
                        },
                        None => std::future::pending().await,
                    }
                    }, if project_moves.entry_pending.is_some() => {
                        project_moves.entry_pending = None;
                        project_moves.entry_execution = Some(result);
                }
                _ = &mut supervisor_sleep, if supervisor_deadline.is_some() => {
                    let now = Instant::now();
                    let action = supervisor_state.due_action(
                        supervisor_settings.settings,
                        supervisor_settings.epoch,
                        now,
                    );
                    // Everything the host used to re-verify over a round trip
                    // — that the agent is still idle, that nothing is queued,
                    // that the actor is not closing — is just local state here.
                    let idle = !supervisor_status.terminated
                        && !supervisor_status.is_active()
                        && !supervisor_status.is_user_response_pending()
                        && !matches!(lifecycle, ActorLifecycle::Closing)
                        && !in_turn
                        && queue.is_empty();
                    if let supervisor::SupervisorAction::LaunchVerdict { attempts_started } = action {
                        let context = supervisor::supervision_context_snapshot(&event_log);
                        let record = match current_session_id.as_ref() {
                            Some(session_id) => session_store.get(session_id).await,
                            None => None,
                        };
                        let allowed = supervisor::supervision_record_allows_action(
                            record.as_ref(),
                            &context,
                            supervisor::SupervisionAction::Verdict,
                        );
                        // Spending a paid call with no follow-up left to send
                        // would buy nothing, so the budget gates the verdict
                        // rather than only the kick it might produce.
                        let kick_budget_left = context.kicks_since_user_message
                            < u32::from(supervisor_settings.settings.max_kicks_per_task.max(1));
                        match context.last_user_message.clone() {
                            Some(last_user_message)
                                if idle
                                    && allowed
                                    && kick_budget_left
                                    && !context.cancelled_since_user_message =>
                            {
                                let task_list = match current_session_id.as_ref() {
                                    Some(session_id) => {
                                        session_store.get_task_list(session_id).await
                                    }
                                    None => None,
                                };
                                let request = supervisor::GenerateSupervisionVerdictRequest {
                                    verdict_agent_id: AgentId(Uuid::new_v4().to_string()),
                                    backend_kind,
                                    last_user_message,
                                    task_list,
                                    last_assistant_message: context.last_assistant_message.clone(),
                                    last_error: context.last_error_since_user_message.clone(),
                                    stall_interrupted: context.last_turn_was_stall_interrupted,
                                    kicks_so_far: context.kicks_since_user_message,
                                    last_kick_message: context.last_kick_message.clone(),
                                    last_reply_to_kick: context.last_reply_to_kick.clone(),
                                    cost_hint: supervisor_settings.settings.cost_tier.as_cost_hint(),
                                    session_settings: crate::backend::helper_session_settings(
                                        backend_kind,
                                        record
                                            .as_ref()
                                            .and_then(|record| record.session_settings.as_ref()),
                                    ),
                                    use_mock_backend: supervisor_use_mock_backend,
                                    capacity_tx: supervisor_capacity_tx.clone(),
                                };
                                supervisor_state
                                    .begin_verdict(supervisor_settings.settings, attempts_started);
                                let verdict_tx = supervisor_verdict_tx.clone();
                                let launched_at = supervisor_status.activity_counter;
                                let scope = execution_scope.clone();
                                crate::backend::subprocess::spawn(async move {
                                    let result = match tokio::time::timeout(
                                        supervisor::SUPERVISION_GENERATION_TIMEOUT,
                                        scope.run(supervisor::generate_supervision_verdict(request)),
                                    )
                                    .await
                                    {
                                        Ok(result) => result,
                                        Err(_) => Err(supervisor::SupervisionFailure {
                                            kind: supervisor::SupervisionFailureKind::Timeout,
                                            message: "supervision verdict timed out".to_owned(),
                                        }),
                                    };
                                    let _ = verdict_tx.send((launched_at, result));
                                });
                            }
                            _ => supervisor_state.settle(now),
                        }
                    }
                    if action == supervisor::SupervisorAction::RequestCompaction {
                        let context = supervisor::supervision_context_snapshot(&event_log);
                        let record = match current_session_id.as_ref() {
                            Some(session_id) => session_store.get(session_id).await,
                            None => None,
                        };
                        let current_context_input_tokens = match activity_stats
                            .stats
                            .current_context_usage
                            .as_ref()
                        {
                            Some(usage) => usage.known().map(|(tokens, _)| tokens),
                            None => context.current_context_input_tokens,
                        };
                        tracing::debug!(
                            agent_id = %current_start.agent_id,
                            ?current_context_input_tokens,
                            minimum_tokens = supervisor_settings.settings.auto_compact_min_context_tokens,
                            "evaluating supervisor auto-compaction context threshold"
                        );
                        let over_threshold =
                            current_context_input_tokens.is_some_and(|current| {
                                current
                                    > supervisor_settings.settings.auto_compact_min_context_tokens
                            });
                        if idle
                            && over_threshold
                            && supervisor::supervision_record_allows_action(
                                record.as_ref(),
                                &context,
                                supervisor::SupervisionAction::AutoCompaction,
                            )
                        {
                            supervisor_state.begin_compaction(now);
                            let _ = supervisor_compaction_tx.send(
                                crate::host::SupervisorCompactionRequest {
                                    agent_id: current_start.agent_id.clone(),
                                    activity_counter: supervisor_status.activity_counter,
                                    settings_epoch: supervisor_settings.epoch,
                                },
                            );
                        } else {
                            // Evaluated for this settings epoch: a threshold that
                            // is not met is checked once, not every tick.
                            supervisor_state.mark_compaction_evaluated(supervisor_settings.epoch);
                        }
                    }
                }
                // A settings edit changes what the next deadline should be, and
                // may arm supervision that was switched off entirely, so it has
                // to wake the loop rather than wait for unrelated traffic.
                Ok(()) = supervisor_settings_rx.changed() => {}
                Ok(()) = lane_keep_working_rx.changed() => {}
                () = deadline_elapsed(&lane_wake.deadline) => lane_wake.deadline = None,
                Ok(()) = usage_limits_rx.changed() => {}
                _ = usage_tick.tick(), if usage_settings.enabled || usage_paused => {}
                Some((launched_at, result)) = supervisor_verdict_rx.recv() => {
                    let now = Instant::now();
                    let launched_settings = supervisor_state.in_flight_verdict(launched_at);
                    if current_start.swarm_membership.is_some() || usage_paused {
                        supervisor_state.settle(now);
                        tracing::info!(swarm_owned = current_start.swarm_membership.is_some(), "Actor execution policy withheld an in-flight supervision verdict");
                    } else if launched_settings.is_none() {
                        tracing::debug!(
                            agent_id = %current_start.agent_id,
                            "dropping a supervision verdict the conversation moved past"
                        );
                    } else if launched_settings
                        != Some(supervisor::VerdictSettingsFingerprint::from(
                            supervisor_settings.settings,
                        ))
                    {
                        // The user edited the question while the call was out,
                        // so this answer is to the old one.
                        supervisor_state.note_verdict_failure(
                            supervisor::SupervisionRetryReason::SettingsChanged,
                            supervisor_settings.settings,
                            now,
                        );
                    } else {
                        match result {
                            Ok(supervisor::SupervisionVerdict::Continue { message }) => {
                                if status_handle.snapshot().await.goal.is_some() { continue; }
                                supervisor_state.settle(now);
                                let payload = SendMessagePayload {
                                    message: format!("{SUPERVISOR_MESSAGE_PREFIX}{message}"),
                                    images: None,
                                    origin: Some(MessageOrigin::Supervisor),
                                    tool_response: None,
                                };
                                let _ = supervisor_kick_tx.send(AgentCommand::SendInput(
                                    AgentInput::SendMessage(payload),
                                ));
                            }
                            Ok(_) => supervisor_state.settle(now),
                            Err(failure) => {
                                let exhausted = if failure.is_retryable() {
                                    supervisor_state.note_verdict_failure(
                                        supervisor::SupervisionRetryReason::Failure(failure.kind),
                                        supervisor_settings.settings,
                                        now,
                                    )
                                } else {
                                    supervisor_state.abandon_verdict(now)
                                };
                                if let Some(attempts_started) = exhausted {
                                    tracing::warn!(
                                        agent_id = %current_start.agent_id,
                                        attempts_started,
                                        failure_kind = ?failure.kind,
                                        error = %failure.message,
                                        "agent supervision gave up on this turn"
                                    );
                                    append_chat_event(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &mut replay_state,
                                        &supervisor_failure_warning_event(attempts_started),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
                _ = std::future::ready(()), if restart_continuation_dispatchable => {
                    wait_for_restart_continuation_dispatch_test_gate(&current_start.name).await;
                    let Some(input) = initial_follow_up.take() else {
                        continue;
                    };
                    match send_initial_follow_up_or_park(
                        input,
                        InitialFollowUpContext {
                            backend: &mut backend,
                            in_turn: &mut in_turn,
                            idle_transition_armed: &mut idle_transition_armed,
                            session_store: &session_store,
                            transcript_store: &transcript_store,
                            current_session_id: current_session_id.as_ref(),
                            pending_alias: &mut pending_alias,
                            current_start: &mut current_start,
                            start_tx: &start_tx,
                            accepting_input: &accepting_input_task,
                            status_handle: &status_handle,
                            canonical_stream: &canonical_stream,
                            event_log: &mut event_log,
                            latest_output: &mut latest_output,
                            latest_slash_commands: latest_slash_commands.as_ref(),
                            pending_attaches: &mut pending_resume_attaches,
                            replay_state: &mut replay_state,
                            subscribers: &mut subscribers,
                            queue: &mut queue,
                            next_queue_sequence: &mut next_queue_sequence,
                            pending_inputs: &mut pending_inputs,
                            held_controls: &mut held_controls,
                            rx: &mut rx,
                                project_moves: &mut project_moves,
                            accepted_human_inputs: &accepted_human_inputs,
                        },
                    )
                    .await
                    {
                        InitialFollowUpDispatch::Sent => {}
                        InitialFollowUpDispatch::Retained(input) => initial_follow_up = Some(input),
                        InitialFollowUpDispatch::Terminated => return,
                    }
                }
                _ = &mut stall_sleep, if stall_deadline.is_some() => {
                    let now = Instant::now();
                    let stalled = backend.is_some()
                        && !supervisor_status.terminated
                        && !matches!(lifecycle, ActorLifecycle::Closing)
                        && supervisor_status.is_active()
                        // Waiting on a person is not stalling.
                        && supervisor_status.activity() != AgentActivity::AwaitingUser
                        && active_compaction.is_none()
                        && !compaction_blocked
                        // Detached background work is real progress that the
                        // stream cannot show.
                        && active_agent_await_ids.is_empty()
                        // Cutting a turn short with no follow-up left to send
                        // would destroy work and offer nothing in return.
                        && supervisor::supervision_context_snapshot(&event_log)
                            .kicks_since_user_message
                            < u32::from(supervisor_settings.settings.max_kicks_per_task.max(1));
                    if stalled {
                        append_chat_event(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &mut replay_state,
                            &supervisor_stall_interrupt_notice_event(
                                supervisor_settings.settings.stall_timeout_seconds,
                            ),
                        )
                        .await;
                        let interrupted = backend
                            .as_ref()
                            .expect("backend must exist while actor is running")
                            .interrupt()
                            .await;
                        last_stall_interrupt_at = Some(now);
                        if interrupted {
                            tracing::warn!(
                                agent_id = %current_start.agent_id,
                                stall_timeout_seconds =
                                    supervisor_settings.settings.stall_timeout_seconds,
                                "supervisor interrupted a turn that stopped making progress"
                            );
                        } else {
                            let payload = AgentErrorPayload {
                                agent_id: current_start.agent_id.clone(),
                                code: AgentErrorCode::Internal,
                                message: "agent backend does not support interrupt".to_owned(),
                                fatal: false,
                            };
                            append_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                FrameKind::AgentError,
                                &payload,
                            )
                            .await;
                        }
                    } else {
                        last_stall_interrupt_at = Some(now);
                    }
                }
                    wake = async {
                        match &mut relocation_wake {
                            Some(wake) => wake.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if wake.is_ok() {
                            project_readiness_epoch = project_readiness_epoch.wrapping_add(1);
                            project_move_waiting_for_backend = false;
                        } else {
                            relocation_wake = None;
                        }
                    }
                maybe_event = async {
                    if let Some(result) = &resume_replay_boundary {
                        Some(BackendRestartSourceEvent::Event(Box::new(match deferred_resume_events.pop_front() {
                            Some(event) => event,
                            None => BackendEvent::ResumeReplayComplete(result.clone()),
                        })))
                    } else if let Some(source) = project_moves.restart_source.as_mut() {
                        source.recv().await
                    } else {
                        events.recv_backend().await.map(|event| BackendRestartSourceEvent::Event(Box::new(event)))
                    }
                }, if !backend_restart_in_flight || project_moves.restart_source.is_some() => {
                    let maybe_event = match maybe_event {
                        Some(BackendRestartSourceEvent::Event(event)) => Some(*event),
                        Some(BackendRestartSourceEvent::Stopped) => {
                            Box::pin(async {
                                if let Some(pending) = replay_state.pending_permission_request.take() {
                                    let _ = pending.reply.send(Err("Backend stopped for project entry".to_owned()));
                                    broadcast_permission_request(&status_handle, &mut subscribers, &pending.agent_id, &replay_state).await;
                                }
                                // A stopped backend owns ending its turn, response
                                // and tools; one that did not is lost, not patched.
                                let settled = if in_turn || backend_typing || !open_tool_call_ids.is_empty() {
                                    tracing::error!(
                                        agent_id = %current_start.agent_id,
                                        in_turn,
                                        backend_typing,
                                        open_tools = open_tool_call_ids.len(),
                                        "Backend stopped for project entry without settling its turn"
                                    );
                                    Err("Backend stopped without settling its turn".to_owned())
                                } else {
                                    active_agent_await_ids.clear();
                                    status_handle.persist_recovery(None).await;
                                    status_handle.update(|status| {
                                        status.pending_user_response = None;
                                        status.blocked_on_user_response = false;
                                    }).await;
                                    Ok(())
                                };
                                project_moves.restart_source = None;
                                if let Some(drained) = project_moves.restart_source_drained.take() {
                                    let _ = drained.send(settled);
                                }
                            }).await;
                            continue;
                        }
                        None if project_moves.restart_source.is_some() => {
                            // Preflight refused before stopping the source. Its
                            // original stream returns with the restart result.
                            project_moves.restart_source = None;
                            project_moves.restart_source_drained = None;
                            continue;
                        }
                        None => None,
                    };
                        project_readiness_epoch = project_readiness_epoch.wrapping_add(1);
                    project_move_waiting_for_backend = false;
                    let Some(event) = maybe_event else {
                        event_log.timing.interrupt();
                        if let Some(reply) = replacement_reply.take() {
                            let _ = reply.send(Ok(()));
                        }
                        if let Some(compaction) = active_compaction.take() {
                            let _ = compaction
                                .reply
                                .send(Err("agent backend closed during compaction".to_owned()));
                        }
                        if let Some(flight) = context_compaction.take() {
                            let accepted = matches!(
                                flight.state,
                                StoredCompactionState::NativeAccepted
                            ) || flight.terminal_taken;
                            let mutation = if accepted {
                                CompactionMutation::MayHaveMutated
                            } else {
                                CompactionMutation::NotObserved
                            };
                            record_context_compaction_terminal(
                                flight,
                                ContextCompactionTerminalRecord {
                                    accepted,
                                    mutation,
                                    method: None,
                                    metrics: CompactionMetrics::default(),
                                    provider_session_id: None,
                                    status: ContextCompactionTimelineStatus::Failed,
                                    message: Some(
                                        "agent backend closed during context compaction"
                                            .to_owned(),
                                    ),
                                    trusted_post_context_tokens:
                                        accepted.then_some(None),
                                },
                                &session_store,
                                current_session_id
                                    .as_ref()
                                    .expect("live agent must have session_id"),
                                &current_start,
                                &canonical_stream,
                                &mut event_log,
                                &mut replay_state,
                                &mut subscribers,
                                &mut activity_stats,
                                Some(&mut activity_event_seq),
                            )
                            .await;
                        }
                        if resume_replay_gate_pending {
                            actor_startup_completion.complete(Err(StartupFailure::ReplayFailed));
                            event_log.clear_chat_events();
                            replay_state = AgentReplayState {
                                journal: replay_state.journal.take(),
                                ..Default::default()
                            };
                            latest_output = AgentControlLatestOutput::default();
                            let payload = AgentErrorPayload {
                                agent_id: current_start.agent_id.clone(),
                                code: AgentErrorCode::BackendFailed,
                                message: "agent backend closed before resume replay completed"
                                    .to_owned(),
                                fatal: true,
                            };
                            terminalize_live_activity(
                                LiveActivityTerminalContext {
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    active_agent_await_ids: &mut active_agent_await_ids,
                                },
                                LiveActivityTerminalStatus::Failed,
                                "agent backend closed before resume replay completed",
                            )
                            .await;
                            actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                            enter_terminal_failure(
                                TerminalFailureContext {
                                    accepting_input: &accepting_input_task,
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    queue: &mut queue,
                                    compaction: Some(TerminalCompactionFailureContext {
                                        flight: &mut context_compaction,
                                        session_store: &session_store,
                                        session_id: current_session_id
                                            .as_ref()
                                            .expect("live agent must have session_id"),
                                        start: &current_start,
                                        activity_stats: &mut activity_stats,
                                    }),
                                },
                                &payload,
                            )
                            .await;
                            flush_pending_agent_attaches(
                                &event_log,
                                &replay_state,
                                &mut latest_output,
                                latest_slash_commands.as_ref(),
                                &mut subscribers,
                                &mut pending_resume_attaches,
                                &status_handle,
                            )
                            .await;
                            if let Some(backend) = backend.take() {
                                backend.shutdown()
                                    .await;
                            }
                            park_terminal_agent(
                                &session_store,
                                &transcript_store,
                                current_session_id.as_ref(),
                                &mut pending_alias,
                                &mut current_start,
                                &start_tx,
                                &mut event_log,
                                &replay_state,
                                &mut latest_output,
                                &mut subscribers,
                                &mut pending_inputs,
                                &mut held_controls,
                                &mut rx,
                                &status_handle,
                                &accepted_human_inputs,

            &mut project_moves,)
                            .await;
                            return;
                        }
                        if matches!(lifecycle, ActorLifecycle::Closing) {
                            let reply = close_reply.take();
                            if let Some(backend) = backend.take() {
                                backend.shutdown().await;
                            }
                            terminalize_live_activity(
                                LiveActivityTerminalContext {
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    active_agent_await_ids: &mut active_agent_await_ids,
                                },
                                LiveActivityTerminalStatus::Stopped,
                                "agent closed",
                            )
                            .await;
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(&accepting_input_task, &status_handle, reply, ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                            tool_publication.close();
                            if let Some(backend) = backend.take() {
                                backend.shutdown().await;
                            }
                        let payload = AgentErrorPayload {
                            agent_id: current_start.agent_id.clone(),
                            code: AgentErrorCode::BackendFailed,
                            message: "agent backend closed".to_owned(),
                            fatal: true,
                        };
                        terminalize_live_activity(
                            LiveActivityTerminalContext {
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                open_tool_call_ids: &mut open_tool_call_ids,
                                pending_tool_response_ids: &mut pending_tool_response_ids,
                                active_agent_await_ids: &mut active_agent_await_ids,
                            },
                            LiveActivityTerminalStatus::Failed,
                            "agent backend closed",
                        )
                        .await;
                        actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                        enter_terminal_failure(
                            TerminalFailureContext {
                                accepting_input: &accepting_input_task,
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                queue: &mut queue,
                                compaction: Some(TerminalCompactionFailureContext {
                                    flight: &mut context_compaction,
                                    session_store: &session_store,
                                    session_id: current_session_id
                                        .as_ref()
                                        .expect("live agent must have session_id"),
                                    start: &current_start,
                                    activity_stats: &mut activity_stats,
                                }),
                            },
                            &payload,
                        )
                        .await;
                        park_terminal_agent(
                            &session_store,
                            &transcript_store,
                            current_session_id.as_ref(),
                            &mut pending_alias,
                            &mut current_start,
                            &start_tx,
                            &mut event_log,
                            &replay_state,
                            &mut latest_output,
                            &mut subscribers,
                            &mut pending_inputs,
                            &mut held_controls,
                            &mut rx,
                            &status_handle,
                            &accepted_human_inputs,

            &mut project_moves,)
                        .await;
                        return;
                    };
                    let event = match event {
                        BackendEvent::Chat(mut event) => {
                            project_native_progress_backend(&mut event, backend_kind);
                            BackendEvent::Chat(event)
                        }
                        event => event,
                    };
                    let mut event = match event {
                        BackendEvent::ResumeReplayComplete(result) => {
                            let result = if resume_replay_gate_pending {
                                result
                            } else {
                                Err("unexpected resume replay boundary".to_owned())
                            };
                            if result.is_ok()
                                && let Some(task_list) = persisted_resume_task_list.take()
                            {
                                if replay_log_latest_task_snapshot_is(&event_log, &task_list) {
                                    // Journal seeding fills the log without reducing live state.
                                    replay_state.task_list = Some(task_list);
                                } else {
                                    let mut event = ChatEvent::TaskUpdate(task_list);
                                    ingest_gated_replay_event(
                                        &mut event,
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut replay_state,
                                        &mut active_stream_text,
                                    );
                                }
                            }
                            if resume_replay_boundary.is_none()
                                && result.is_ok()
                                && !deferred_resume_events.is_empty()
                            {
                                tracing::info!(
                                    deferred_events = deferred_resume_events.len(),
                                    resume_live_turn_seen,
                                    "reducing deferred live resume events before settling replay"
                                );
                                resume_replay_boundary = Some(result);
                                continue;
                            }
                            resume_replay_boundary = None;
                            tracing::info!(
                                origin = ?current_start.origin,
                                succeeded = result.is_ok(),
                                authoritative_history = resume_uses_authoritative_transcript,
                                backend_typing,
                                in_turn,
                                "resume replay boundary reached in backend stream order"
                            );
                            if result.is_ok() && let Some(usage) = replay_model_request_checkpoint.take() {
                                persist_model_request_checkpoint(&session_store, &actor_session_id, usage, &current_start.agent_id, &canonical_stream, &mut event_log, &mut subscribers).await;
                            }
                            resume_replay_gate_pending = false;
                            match result {
                                Ok(()) => {
                                    if let Some(recovery) = resume_recovery {
                                        append_chat_event(
                                            &canonical_stream, &mut event_log, &mut subscribers, &mut replay_state,
                                            &ChatEvent::RestartRecovery { phase: protocol::RestartRecoveryPhase::Interrupted { cause: recovery.cause() } },
                                        ).await;
                                    }
                                    // A provider pursuing an active native goal starts its
                                    // own turn once resumed; prompting it again would
                                    // collide with that turn and stay owed behind it.
                                    let provider_continues_goal = status_handle
                                        .snapshot()
                                        .await
                                        .goal
                                        .is_some_and(|goal| goal.status == protocol::GoalStatus::Active);
                                    if (resume_live_turn_seen || provider_continues_goal)
                                        && status_handle.pending_restart_continuation()
                                    {
                                        initial_follow_up = None;
                                        tracing::info!(
                                            resume_live_turn_seen,
                                            provider_continues_goal,
                                            "adopting the backend's own resumed work as restart continuation"
                                        );
                                        if resume_live_turn_seen {
                                            status_handle
                                                .admit_dispatch(registry::DispatchClass::RestartContinuation)
                                                .await;
                                        } else {
                                            // No turn runs yet; the goal's own turn records
                                            // itself in flight when it starts.
                                            status_handle.persist_recovery(None).await;
                                        }
                                        append_chat_event(&canonical_stream, &mut event_log, &mut subscribers, &mut replay_state,
                                            &ChatEvent::RestartRecovery { phase: protocol::RestartRecoveryPhase::Continuing }).await;
                                        status_handle.restart_continuation_delivered();
                                    } else if resume_recovery.is_some()
                                        && !resume_live_turn_seen
                                        && !status_handle.pending_restart_continuation()
                                    {
                                        // A manual resume reports the interruption once and
                                        // never continues on its own, so the marker is spent.
                                        status_handle.persist_recovery(None).await;
                                    }
                                    for tool_call_id in unanswered_replayed_user_interactions(&event_log) {
                                        tracing::info!(
                                            tool_call_id,
                                            "expiring a user interaction left unanswered before the resume"
                                        );
                                        append_chat_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &mut replay_state,
                                            &ChatEvent::ToolExecutionCompleted(
                                                protocol::ToolExecutionCompletedData {
                                                    tool_call_id: tool_call_id.clone(),
                                                    outcome: protocol::ToolExecutionOutcome::Cancelled {
                                                        message: EXPIRED_USER_INTERACTION_MESSAGE
                                                            .to_owned(),
                                                    },
                                                },
                                            ),
                                        )
                                        .await;
                                        completed_tool_call_ids.insert(tool_call_id);
                                    }
                                    tracing::debug!(
                                        agent_id = %current_start.agent_id,
                                        resume_recovery = ?resume_recovery,
                                        resume_live_turn_seen,
                                        resume_uses_authoritative_transcript,
                                        "reconciling replayed tools at the resume boundary"
                                    );
                                    if (resume_recovery.is_some()
                                        || resume_uses_authoritative_transcript)
                                        && !resume_live_turn_seen
                                    {
                                        for tool_call_id in unfinished_replayed_tool_calls(&event_log) {
                                            append_chat_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                &mut replay_state,
                                                &ChatEvent::ToolExecutionCompleted(
                                                    protocol::ToolExecutionCompletedData {
                                                        tool_call_id: tool_call_id.clone(),
                                                        outcome: protocol::ToolExecutionOutcome::Cancelled {
                                                            message: UNKNOWN_TOOL_OUTCOME_MESSAGE
                                                                .to_owned(),
                                                        },
                                                    },
                                                ),
                                            )
                                            .await;
                                            completed_tool_call_ids.insert(tool_call_id);
                                        }
                                    }
                                    let session_id = current_session_id
                                        .as_ref()
                                        .expect("live agent must have session_id");
                                    mark_transcript_authoritative(&transcript_store, session_id)
                                        .await;
                                    let capability = backend
                                        .as_ref()
                                        .expect(
                                            "backend must exist after replay barrier",
                                        )
                                        .compaction_capability();
                                    upsert_context_compaction_capability(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &ContextCompactionCapabilityPayload {
                                            agent_id:
                                                current_start.agent_id.clone(),
                                            logical_session_id:
                                                session_id.clone(),
                                            availability: crate::host::requested_compaction_availability(
                                                    &capability,
                                                    &crate::host::CompactionRoutingPolicy::default(),
                                                    transcript_is_authoritative(
                                                        &transcript_store,
                                                        session_id,
                                                    )
                                                    .await,
                                                ),
                                        },
                                    )
                                    .await;
                                    #[cfg(feature = "test-support")]
                                    if let Some(gate) = &actor_resume_readiness_test_gate {
                                        gate.settling.cancel();
                                        gate.release.cancelled().await;
                                    }
                                    accepting_input_task.store(true, Ordering::SeqCst);
                                    // Readiness must follow admission, including awaited replay
                                    // reconciliation, or a host waiter can reject a valid resume.
                                    actor_startup_completion.complete(Ok(actor_session_id.clone()));
                                    // Settling the resumed agent to Idle is only
                                    // honest when nothing is waiting to run. An
                                    // initial follow-up already suppressed it;
                                    // a checked delivery accepted behind this
                                    // gate is the same situation — the caller
                                    // was told the message was accepted, so
                                    // publishing Idle here would let its very
                                    // next wait return before the turn starts.
                                    if initial_follow_up.is_none()
                                        && acknowledged_gated_deliveries == 0
                                        && queue.is_empty()
                                    {
                                        publish_resumed_agent_idle(
                                            &status_handle,
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &mut replay_state,
                                        )
                                        .await;
                                    }
                                    if initial_follow_up.is_none()
                                        && !queue.is_empty()
                                        && !in_turn
                                        && !usage_paused
                                        && !compaction_blocked
                                        && context_compaction.as_ref().is_none_or(|flight| {
                                            queue.front().is_some_and(|queued| {
                                                flight.admits_queue_sequence(queued.sequence)
                                            })
                                        })
                                    {
                                        let forced_closed =
                                            hold_resume_queue_dispatch_boundary(
                                                &current_start.name,
                                                &mut backend,
                                                &actor_tx,
                                                &mut rx,
                                            )
                                            .await;
                                        let dispatch = if forced_closed {
                                            QueuedMessageDispatchOutcome::Closed
                                        } else {
                                            dispatch_queued_message(
                                                QueuedMessageDispatchContext {
                                                    backend: backend.as_ref().expect(
                                                        "backend must exist after replay barrier",
                                                    ),
                                                queue: &mut queue,
                                                in_turn: &mut in_turn,
                                                idle_transition_armed:
                                                    &mut idle_transition_armed,
                                                canonical_stream: &canonical_stream,
                                                event_log: &mut event_log,
                                                subscribers: &mut subscribers,
                                                agent_id: &current_start.agent_id,
                                                status_handle: &status_handle,
                                                review_registry: &review_registry,
                                                },
                                            )
                                            .await
                                        };
                                        if dispatch == QueuedMessageDispatchOutcome::Closed {
                                            let payload = AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message: "agent backend closed".to_owned(),
                                                fatal: true,
                                            };
                                            terminalize_live_activity(
                                                LiveActivityTerminalContext {
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    open_tool_call_ids:
                                                        &mut open_tool_call_ids,
                                                    pending_tool_response_ids:
                                                        &mut pending_tool_response_ids,
                                                    active_agent_await_ids:
                                                        &mut active_agent_await_ids,
                                                },
                                                LiveActivityTerminalStatus::Failed,
                                                &payload.message,
                                            )
                                            .await;
                                            actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                                            enter_terminal_failure(
                                                TerminalFailureContext {
                                                    accepting_input: &accepting_input_task,
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    queue: &mut queue,
                                                    compaction: Some(
                                                        TerminalCompactionFailureContext {
                                                            flight: &mut context_compaction,
                                                            session_store: &session_store,
                                                            session_id: current_session_id
                                                                .as_ref()
                                                                .expect(
                                                                    "live agent must have session_id",
                                                                ),
                                                            start: &current_start,
                                                            activity_stats: &mut activity_stats,
                                                        },
                                                    ),
                                                },
                                                &payload,
                                            )
                                            .await;
                                            flush_pending_agent_attaches(
                                                &event_log,
                                                &replay_state,
                                                &mut latest_output,
                                                latest_slash_commands.as_ref(),
                                                &mut subscribers,
                                                &mut pending_resume_attaches,
                                                &status_handle,
                                            )
                                            .await;
                                            park_terminal_agent(
                                                &session_store,
                                                &transcript_store,
                                                current_session_id.as_ref(),
                                                &mut pending_alias,
                                                &mut current_start,
                                                &start_tx,
                                                &mut event_log,
                                                &replay_state,
                                                &mut latest_output,
                                                &mut subscribers,
                                                &mut pending_inputs,
                                                &mut held_controls,
                                                &mut rx,
                                                &status_handle,
                                                &accepted_human_inputs,

            &mut project_moves,)
                                            .await;
                                            return;
                                        }
                                    }
                                    if !usage_paused
                                        && initial_follow_up.as_ref().is_some_and(|input| {
                                            input.origin != Some(MessageOrigin::HostRestart)
                                                || !in_turn
                                        })
                                        && let Some(input) = initial_follow_up.take()
                                    {
                                        match send_initial_follow_up_or_park(
                                            input,
                                            InitialFollowUpContext {
                                                backend: &mut backend,
                                                in_turn: &mut in_turn,
                                                idle_transition_armed: &mut idle_transition_armed,
                                                session_store: &session_store,
                                                transcript_store: &transcript_store,
                                                current_session_id: current_session_id.as_ref(),
                                                pending_alias: &mut pending_alias,
                                                current_start: &mut current_start,
                                                start_tx: &start_tx,
                                                accepting_input: &accepting_input_task,
                                                status_handle: &status_handle,
                                                canonical_stream: &canonical_stream,
                                                event_log: &mut event_log,
                                                latest_output: &mut latest_output,
                                                latest_slash_commands: latest_slash_commands.as_ref(),
                                                pending_attaches: &mut pending_resume_attaches,
                                                replay_state: &mut replay_state,
                                                subscribers: &mut subscribers,
                                                queue: &mut queue,
                                                next_queue_sequence:
                                                    &mut next_queue_sequence,
                                                pending_inputs: &mut pending_inputs,
                                                held_controls: &mut held_controls,
                                                rx: &mut rx,
                                project_moves: &mut project_moves,
                                                accepted_human_inputs: &accepted_human_inputs,
                                            },
                                        )
                                        .await
                                        {
                                            InitialFollowUpDispatch::Sent => {}
                                            InitialFollowUpDispatch::Retained(input) => {
                                                initial_follow_up = Some(input);
                                            }
                                            InitialFollowUpDispatch::Terminated => return,
                                        }
                                    }
                                    // This agent's one continuation attempt is
                                    // made; its parent may activate even if the
                                    // continuation is held behind a usage pause
                                    // or a provider turn.
                                    status_handle.settle_restoration();
                                    flush_pending_agent_attaches(
                                        &event_log,
                                        &replay_state,
                                        &mut latest_output,
                                        latest_slash_commands.as_ref(),
                                        &mut subscribers,
                                        &mut pending_resume_attaches,
                                        &status_handle,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        deferred_events = deferred_resume_events.len(),
                                        deferred_live_events = deferred_resume_events.iter().skip_while(|event| {
                                            !matches!(event, BackendEvent::Chat(ChatEvent::TypingStatusChanged(true)))
                                        }).count(),
                                        "resume replay failed before deferred live events could be reduced"
                                    );
                                    accepting_input_task.store(false, Ordering::SeqCst);
                                    actor_startup_completion.complete(Err(StartupFailure::ReplayFailed));
                                    let payload = AgentErrorPayload {
                                        agent_id: current_start.agent_id.clone(),
                                        code: AgentErrorCode::BackendFailed,
                                        message: format!(
                                            "failed to resume agent history before live replay boundary: {err}"
                                        ),
                                        fatal: true,
                                    };
                                    terminalize_live_activity(
                                        LiveActivityTerminalContext {
                                            status_handle: &status_handle,
                                            canonical_stream: &canonical_stream,
                                            event_log: &mut event_log,
                                            replay_state: &mut replay_state,
                                            subscribers: &mut subscribers,
                                            open_tool_call_ids: &mut open_tool_call_ids,
                                            pending_tool_response_ids: &mut pending_tool_response_ids,
                                            active_agent_await_ids: &mut active_agent_await_ids,
                                        },
                                        LiveActivityTerminalStatus::Failed,
                                        &payload.message,
                                    )
                                    .await;
                                    actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                                    enter_terminal_failure(
                                        TerminalFailureContext {
                                            accepting_input: &accepting_input_task,
                                            status_handle: &status_handle,
                                            canonical_stream: &canonical_stream,
                                            event_log: &mut event_log,
                                            replay_state: &mut replay_state,
                                            subscribers: &mut subscribers,
                                            queue: &mut queue,
                                            compaction: Some(TerminalCompactionFailureContext {
                                                flight: &mut context_compaction,
                                                session_store: &session_store,
                                                session_id: current_session_id
                                                    .as_ref()
                                                    .expect("live agent must have session_id"),
                                                start: &current_start,
                                                activity_stats: &mut activity_stats,
                                            }),
                                        },
                                        &payload,
                                    )
                                    .await;
                                    flush_pending_agent_attaches(
                                        &event_log,
                                        &replay_state,
                                        &mut latest_output,
                                        latest_slash_commands.as_ref(),
                                        &mut subscribers,
                                        &mut pending_resume_attaches,
                                        &status_handle,
                                    )
                                    .await;
                                    if let Some(backend) = backend.take() {
                                        backend.shutdown()
                                        .await;
                                    }
                                    park_terminal_agent(
                                        &session_store,
                                        &transcript_store,
                                        current_session_id.as_ref(),
                                        &mut pending_alias,
                                        &mut current_start,
                                        &start_tx,
                                        &mut event_log,
                                        &replay_state,
                                        &mut latest_output,
                                        &mut subscribers,
                                        &mut pending_inputs,
                                        &mut held_controls,
                                        &mut rx,
                                        &status_handle,
                                        &accepted_human_inputs,

            &mut project_moves,)
                                    .await;
                                    return;
                                }
                            }
                            continue;
                        }
                        event if resume_replay_gate_pending
                            && resume_replay_boundary.is_none()
                            && (resume_live_turn_seen || matches!(
                                event,
                                BackendEvent::Chat(ChatEvent::TypingStatusChanged(true))
                            )) =>
                        {
                            // Typing(true) is a live turn edge, never history.
                            // Keep its ordered suffix, including a possible end,
                            // out of replay and reduce it before attaching clients.
                            resume_live_turn_seen = true;
                            deferred_resume_events.push_back(event);
                            continue;
                        }
                        event if resume_replay_gate_pending
                            && resume_replay_boundary.is_none()
                            && restore_native_goal_snapshot(&event, &status_handle).await =>
                        {
                            if let BackendEvent::Chat(event) = event {
                                remember_slash_commands(&mut latest_slash_commands, &event);
                                append_chat_event(&canonical_stream, &mut event_log, &mut subscribers, &mut replay_state, &event).await;
                            }
                            continue;
                        }
                        event if resume_replay_gate_pending
                            && resume_replay_boundary.is_none()
                            && resume_uses_authoritative_transcript => {
                            // No live turn has started: provider history and
                            // compaction observations must not duplicate the
                            // authoritative journal with provider-local ids.
                            if matches!(event, BackendEvent::ModelRequestTokenUsage(_)) {
                                deferred_resume_events.push_back(event);
                            }
                            continue;
                        }
                        BackendEvent::Chat(event) => event,
                        BackendEvent::ModelRequestTokenUsage(usage) => {
                            let source_seq = activity_event_seq;
                            activity_event_seq = activity_event_seq.saturating_add(1);
                            if observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| stats.observe_model_request_token_usage(usage.clone(), source_seq)) {
                                if activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
                                    if resume_replay_gate_pending {
                                        replay_model_request_checkpoint = Some(usage);
                                    } else {
                                        persist_model_request_checkpoint(&session_store, &actor_session_id, usage, &current_start.agent_id, &canonical_stream, &mut event_log, &mut subscribers).await;
                                    }
                                }
                                status_handle.update(|status| status.activity_counter = status.activity_counter.saturating_add(1)).await;
                                upsert_activity_stats_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &activity_stats,
                                )
                                .await;
                            }
                            continue;
                        }
                        BackendEvent::Compaction(
                            crate::backend::BackendCompactionEvent::Progress(progress),
                        ) => {
                            if context_compaction.as_ref().is_some_and(|flight| {
                                flight.operation_id == progress.operation_id
                            }) {
                                let session_id = current_session_id
                                    .as_ref()
                                    .expect("live agent must have session_id");
                                let flight = context_compaction
                                    .as_ref()
                                    .expect("matching compaction flight disappeared");
                                if flight.method == Some(CompactionMethod::InlineFallback)
                                    && matches!(
                                        flight.state,
                                        StoredCompactionState::FallbackPreparing
                                            | StoredCompactionState::FallbackCommitPending
                                    )
                                {
                                    continue;
                                }
                                upsert_context_compaction_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    session_id,
                                    &ContextCompactionNotifyPayload {
                                        operation_id: flight.operation_id.clone(),
                                        agent_id: current_start.agent_id.clone(),
                                        logical_session_id: session_id.clone(),
                                        backend_kind,
                                        trigger: flight.trigger,
                                        method: None,
                                        status: ContextCompactionStatus::Progress {
                                            stage: progress.stage,
                                        },
                                        provider_version: flight.provider_version.clone(),
                                        metrics: CompactionMetrics {
                                            duration_ms: progress.elapsed_ms,
                                            ..CompactionMetrics::default()
                                        },
                                        message: None,
                                    },
                                )
                                .await;
                            }
                            continue;
                        }
                        BackendEvent::Compaction(
                            crate::backend::BackendCompactionEvent::Observed(observed),
                        ) => {
                            let already_correlated = correlated_compaction_observations
                                .iter()
                                .position(|candidate| *candidate == observed.observation_id)
                                .map(|index| correlated_compaction_observations.remove(index))
                                .is_some();
                            let belongs_to_requested_operation = observed.trigger
                                == CompactionTrigger::BackendObservedManual
                                && (already_correlated
                                    || context_compaction.as_ref().is_some_and(|flight| {
                                        matches!(
                                            flight.state,
                                            StoredCompactionState::NativeDispatchPossible
                                                | StoredCompactionState::NativeAccepted
                                        )
                                    }));
                            let post_tokens = observed.metrics.after_tokens;
                            if let Some(session_id) = current_session_id.as_ref() {
                                let session_id = session_id.clone();
                                if let Err(error) = run_session_store_io(
                                    &session_store,
                                    move |store| {
                                        store.update(&session_id, |record| {
                                            record.token_count = post_tokens
                                        })
                                    },
                                )
                                .await
                                {
                                    tracing::warn!(
                                        %error,
                                        "failed to persist observed compaction token count"
                                    );
                                }
                            }
                            let activity_stats_changed =
                                activity_stats.clear_current_context_usage(activity_event_seq);
                            activity_event_seq = activity_event_seq.saturating_add(1);
                            if activity_stats_changed {
                                upsert_activity_stats_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &activity_stats,
                                )
                                .await;
                            }
                            if belongs_to_requested_operation {
                                tracing::debug!(
                                    agent_id = %current_start.agent_id,
                                    observation_id = %observed.observation_id.0,
                                    // Absent once the terminal result has taken
                                    // the flight, which is the ordering this
                                    // correlation exists to survive.
                                    operation_id = context_compaction
                                        .as_ref()
                                        .map(|flight| flight.operation_id.0.as_str()),
                                    after_terminal = already_correlated,
                                    "correlated a backend compaction observation with a requested operation"
                                );
                                continue;
                            }
                            let marker = ContextCompactionTimelineEvent {
                                marker_id: observed.observation_id,
                                operation_id: None,
                                trigger: observed.trigger,
                                method: observed.method,
                                backend_kind,
                                provider_session_id: observed.provider_session_id,
                                status: ContextCompactionTimelineStatus::Completed,
                                mutation: CompactionMutation::Completed,
                                metrics: observed.metrics,
                                message: None,
                                timestamp: now_ms(),
                            };
                            if let Some(sequence) = append_compaction_marker_once(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &mut replay_state,
                                &marker,
                            )
                            .await
                            {
                                persist_compaction_marker(
                                    replay_state.journal.as_ref(),
                                    current_session_id
                                        .as_ref()
                                        .expect("live agent must have session_id"),
                                    sequence,
                                    &marker,
                                )
                                .await;
                            }
                            continue;
                        }
                    };
                    if resume_replay_gate_pending && resume_replay_boundary.is_none() {
                        if !resume_uses_authoritative_transcript {
                            ingest_gated_replay_event(
                                    &mut event,
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut replay_state,
                                    &mut active_stream_text,
                                );
                        }
                        continue;
                    }
                    if current_start.origin == protocol::AgentOrigin::Tychat {
                        if matches!(event, ChatEvent::TypingStatusChanged(true)) && tychat_turn.is_none() {
                            match tychat.begin_turn().await {
                                Ok(turn) => tychat_turn = Some(turn),
                                Err(error) => tychat.fail(error).await,
                            }
                        }
                        match &mut event {
                            ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::Assistant { .. }) => tychat_final = Some(message.content.clone()),
                            ChatEvent::StreamEnd(data) => tychat_final = Some(data.message.content.clone()),
                            ChatEvent::ToolRequest(request) => {
                                if !crate::backend::agent_control_progress::is_tychat_send_tool_name(&request.tool_name) {
                                    tychat_final_covered = false;
                                }
                                if let Some(text) = crate::tychat::question_text(request) && let Some(turn) = tychat_turn
                                    && let Err(error) = tychat.append(&current_start.agent_id, turn, crate::tychat::TychatPart::Question(&request.tool_call_id), text).await { tychat.fail(error).await; }
                            }
                            _ => {}
                        }
                    }
                    // Any live backend event is observable turn progress, so it
                    // restarts the supervisor's stall clock. Stream deltas
                    // count and never reach the status watch, which is why the
                    // authoritative clock lives here and not in the scheduler.
                    last_backend_event_at = Some(Instant::now());
                    if matches!(event, ChatEvent::TypingStatusChanged(true))
                        && let Some(sampler) = event_log.response_sampler.as_mut()
                    {
                        sampler.set_labels(&current_start, Some(&current_session_settings));
                    }
                    let mut real_idle_transition = false;
                    let mut withhold_idle = backend_restart_in_flight
                        && matches!(event, ChatEvent::TypingStatusChanged(false));
                    inline_images::snapshot(&mut event, &current_start.workspace_roots).await;
                    snapshot_viewed_image(
                        &mut event,
                        &open_tool_requests,
                        &current_start.workspace_roots,
                    ).await;
                    match &event {
                        ChatEvent::MessageAdded(message) => {
                            if let Some(compaction) = active_compaction.as_mut() {
                                match &message.sender {
                                    MessageSender::Error => {
                                        compaction.error = Some(message.content.clone());
                                    }
                                    MessageSender::Assistant { .. } if compaction.summary.is_empty() => {
                                        push_summary_capped(
                                            &mut compaction.summary,
                                            &message.content,
                                            compaction.max_summary_bytes,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            if matches!(message.sender, MessageSender::Error) {
                                lane_wake.turn_had_error |= in_turn;
                                let msg = message.content.clone();
                                status_handle.update(|s| {
                                    s.last_error = Some(msg);
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            } else {
                                status_handle.update(|s| {
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            }
                        }
                        ChatEvent::StreamStart(_) => {
                            active_stream_text.clear();
                            status_handle.update(|s| {
                                s.last_error = None;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::StreamDelta(delta) => {
                            if let Some(compaction) = active_compaction.as_mut() {
                                push_summary_capped(
                                    &mut compaction.summary,
                                    &delta.text,
                                    compaction.max_summary_bytes,
                                );
                            }
                            active_stream_text.push_str(&delta.text);
                        }
                        ChatEvent::StreamEnd(data) => {
                            if let Some(compaction) = active_compaction.as_mut()
                                && compaction.summary.is_empty()
                            {
                                push_summary_capped(
                                    &mut compaction.summary,
                                    &data.message.content,
                                    compaction.max_summary_bytes,
                                );
                            }
                            active_stream_text.clear();
                            status_handle.update(|s| {
                                s.last_error = None;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::GoalCapabilities(capabilities) => {
                            status_handle.update(|s| s.goal_capabilities = Some(capabilities.clone())).await;
                        }
                        ChatEvent::GoalChanged(goal) => {
                            status_handle.update(|s| s.goal = goal.clone()).await;
                        }
                        ChatEvent::GoalCompleted(_) => {}
                        ChatEvent::TypingStatusChanged(typing) => {
                            let typing = *typing;
                            backend_typing = typing;
                            tracing::info!(target: "tyde_project_entry_diagnostic", typing, in_turn,
                                pending_responses = pending_tool_response_ids.len(), open_tools = open_tool_call_ids.len(),
                                queue_len = queue.len(), "actor received Backend typing");
                            if !typing && !pending_tool_response_ids.is_empty() {
                                tracing::info!(
                                    pending_responses = pending_tool_response_ids.len(),
                                    in_turn,
                                    idle_transition_armed,
                                    "Backend idle received with pending user responses"
                                );
                            }
                            let blocked_on_user = pending_tool_response_ids.iter().any(|id| {
                                open_tool_requests.get(id).is_some_and(|request| {
                                    user_response_blocks_turn(&request.tool_type)
                                })
                            });
                            let mut completed_by_idle = false;
                            if typing {
                                if !in_turn {
                                    mark_agent_turn_active(&status_handle).await;
                                }
                                in_turn = true;
                                idle_transition_armed = true;
                            } else if blocked_on_user {
                                idle_transition_armed = false;
                            } else if in_turn && idle_transition_armed {
                                // A continuation the provider refused as busy is
                                // still owed; its marker must survive this turn.
                                if !status_handle.pending_restart_continuation() {
                                    status_handle.persist_recovery(None).await;
                                }
                                lane_wake.finish_turn();
                                real_idle_transition = true;
                                completed_by_idle = true;
                                in_turn = false;
                                idle_transition_armed = false;
                                withhold_idle = backend_restart_in_flight || project_moves.scheduled.as_ref()
                                    .is_some_and(|movement| movement.restarts_backend);
                                if !backend_restart_in_flight {
                                    project_moves.idle_withheld = withhold_idle;
                                }
                            } else if in_turn {
                                tracing::warn!(
                                    agent_id = %current_start.agent_id,
                                    "ignoring backend idle marker before idle was armed"
                                );
                            }
                            let visibly_busy = backend_turn_visibly_busy(
                                typing,
                                blocked_on_user,
                            );
                            if !withhold_idle {
                                status_handle.update(|s| {
                                    s.is_thinking = visibly_busy;
                                    if typing {
                                        s.turn_completed = false;
                                    } else if completed_by_idle {
                                        s.turn_completed = true;
                                    }
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            }
                        }
                        ChatEvent::OperationCancelled(_) => {
                            retire_cancelled_user_interactions(
                                CancelledUserInteractions {
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    open_tool_requests: &mut open_tool_requests,
                                    completed_tool_call_ids: &mut completed_tool_call_ids,
                                },
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &mut replay_state,
                            )
                            .await;
                            active_agent_await_ids.clear();
                            // Re-arm, rather than ending the turn here. Arming
                            // otherwise happens only on typing-true or on
                            // answering the last pending tool, and a cancelled
                            // interactive tool produces neither — so without
                            // this the backend's own idle marker is discarded as
                            // unarmed, the turn never closes, and every later
                            // message queues behind it with no cancel able to
                            // clear it. Ending the turn *here* instead would
                            // drain that queue before the idle marker the client
                            // is still owed, starting the next turn's response
                            // ahead of the previous turn's end.
                            idle_transition_armed = in_turn;
                            if let Some(compaction) = active_compaction.as_mut() {
                                compaction.error = Some("compaction summary turn was cancelled".to_owned());
                            }
                            status_handle.update(|s| {
                                // Clearing a blocking wait exposes the last
                                // backend activity, not newly started work.
                                if s.blocked_on_user_response && !backend_restart_in_flight {
                                    s.is_thinking = backend_typing;
                                    s.turn_completed = !backend_typing;
                                }
                                s.pending_user_response = None;
                                s.blocked_on_user_response = false;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::ToolRequest(request) => {
                            open_tool_call_ids.insert(request.tool_call_id.clone());
                            open_tool_requests
                                .insert(request.tool_call_id.clone(), request.clone());
                            if matches!(
                                &request.tool_type,
                                protocol::ToolRequestType::TydeAwaitAgents { .. }
                            ) {
                                active_agent_await_ids.insert(request.tool_call_id.clone());
                            }
                            let pending_response_kind = match &request.tool_type {
                                protocol::ToolRequestType::AskUserQuestion { .. } => {
                                    Some(registry::PendingUserResponseKind::UserQuestion)
                                }
                                protocol::ToolRequestType::ExitPlanMode { .. } => {
                                    Some(registry::PendingUserResponseKind::PlanApproval)
                                }
                                _ => None,
                            };
                            if pending_response_kind.is_some() {
                                tracing::info!(target: "tyde_project_entry_diagnostic",
                                    blocking = user_response_blocks_turn(&request.tool_type),
                                    "actor registered user response request");
                                pending_tool_response_ids.insert(request.tool_call_id.clone());
                                if user_response_blocks_turn(&request.tool_type) {
                                    in_turn = true;
                                    idle_transition_armed = false;
                                }
                            }
                            status_handle.update(|s| {
                                if let Some(pending_response_kind) = pending_response_kind {
                                    s.pending_user_response = Some(pending_response_kind);
                                    s.blocked_on_user_response = pending_tool_response_ids.iter().any(|id| {
                                        open_tool_requests.get(id).is_some_and(|request| {
                                            user_response_blocks_turn(&request.tool_type)
                                        })
                                    });
                                    if user_response_blocks_turn(&request.tool_type) {
                                        s.is_thinking = true;
                                        s.turn_completed = false;
                                    }
                                }
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::ToolExecutionCompleted(completion) => {
                            if completed_tool_call_ids.contains(&completion.tool_call_id) {
                                #[cfg(feature = "test-support")]
                                record_duplicate_tool_completion(&current_start.agent_id);
                                eprintln!(
                                    "TYDE DUPLICATE TOOL COMPLETION DROPPED agent={} tool_call_id={}",
                                    current_start.agent_id,
                                    completion.tool_call_id,
                                );
                                continue;
                            }
                            completed_tool_call_ids.insert(completion.tool_call_id.clone());
                            open_tool_call_ids.remove(&completion.tool_call_id);
                            let completed_response_blocks_turn = open_tool_requests
                                .remove(&completion.tool_call_id)
                                .is_some_and(|request| user_response_blocks_turn(&request.tool_type));
                            active_agent_await_ids.remove(&completion.tool_call_id);
                            let completed_pending_response =
                                pending_tool_response_ids.remove(&completion.tool_call_id);
                            if completed_pending_response {
                                tracing::info!(target: "tyde_project_entry_diagnostic", remaining = pending_tool_response_ids.len(),
                                    cancelled = matches!(completion.outcome, protocol::ToolExecutionOutcome::Cancelled { .. }),
                                    "actor retired user response request");
                            }
                            let blocked_on_user = pending_tool_response_ids.iter().any(|id| {
                                open_tool_requests.get(id).is_some_and(|request| {
                                    user_response_blocks_turn(&request.tool_type)
                                })
                            });
                            if completed_pending_response && !blocked_on_user && in_turn {
                                idle_transition_armed = true;
                            }
                            status_handle.update(|s| {
                                s.blocked_on_user_response = blocked_on_user;
                                if completed_pending_response && pending_tool_response_ids.is_empty() {
                                    s.pending_user_response = None;
                                }
                                if completed_pending_response && in_turn {
                                    s.turn_completed = false;
                                    s.is_thinking = backend_typing || completed_response_blocks_turn;
                                }
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::SlashCommandsChanged(catalog) => {
                            latest_slash_commands = Some(catalog.clone());
                        }
                        _ => {
                            status_handle.update(|s| {
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                    }
                    if let Some(update) = apply_runtime_session_updates(
                        &session_store,
                        current_session_id
                            .as_ref()
                            .expect("live agent must have session_id"),
                        &event,
                    )
                    .await
                    {
                        let _ = session_summary_count_tx.send(
                            HostSessionSummaryCountEvent::Update(
                                HostSessionSummaryCountUpdate {
                                    agent_id: agent_id.clone(),
                                    payload: update,
                                },
                            ),
                        );
                    }
                    let source_seq = activity_event_seq;
                    activity_event_seq = activity_event_seq.saturating_add(1);
                    if observe_actor_chat(&mut activity_stats, &mut event_log, &mut event, source_seq, &active_stream_text) {
                        upsert_activity_stats_snapshot(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &current_start.agent_id,
                            &activity_stats,
                        )
                        .await;
                    }
                    if !withhold_idle {
                        append_backend_chat_event(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &mut replay_state,
                            backend_kind,
                            &events,
                            &event,
                        )
                        .await;
                    }
                        tool_publication.observe(&event);
                    if current_start.origin == protocol::AgentOrigin::Tychat && real_idle_transition
                        && let Some(turn) = tychat_turn.take()
                    {
                        let final_text = tychat_final.take();
                        tychat_sends = 0;
                        if !std::mem::take(&mut tychat_final_covered)
                            && let Some(text) = final_text
                            && let Err(error) = tychat.append(&current_start.agent_id, turn, crate::tychat::TychatPart::Final, text).await
                        {
                            tychat.fail(error).await;
                        }
                    }
                    // A restart publishes the destination capability after its
                    // replay settles; the source backend is owned by shutdown.
                    if real_idle_transition && !backend_restart_in_flight {
                        let session_id = current_session_id
                            .as_ref()
                            .expect("live agent must have session_id");
                        mark_transcript_authoritative(&transcript_store, session_id).await;
                        let capability = backend
                            .as_ref()
                            .expect("backend must exist while actor is running")
                            .compaction_capability();
                        upsert_context_compaction_capability(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &ContextCompactionCapabilityPayload {
                                agent_id: current_start.agent_id.clone(),
                                logical_session_id: session_id.clone(),
                                availability:
                                    crate::host::requested_compaction_availability(
                                        &capability,
                                        &crate::host::CompactionRoutingPolicy::default(),
                                        transcript_is_authoritative(&transcript_store, session_id)
                                            .await,
                                    ),
                            },
                        )
                        .await;
                    }

                    if real_idle_transition
                        && let Some(compaction) = active_compaction.take()
                    {
                        let session_id = current_session_id
                            .as_ref()
                            .expect("live agent must have session_id");
                        let (reply, result) = complete_compaction(compaction, session_id);
                        if result.is_err() {
                            compaction_blocked = false;
                        }
                        if let Err(error) = &result {
                            status_handle
                                .update(|s| {
                                    s.last_error = Some(error.clone());
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                })
                                .await;
                        }
                        // Keep normal input blocked after success until the host
                        // either rotates successfully and closes this actor or
                        // explicitly releases it.
                        let _ = reply.send(result);
                    }

                    if real_idle_transition
                        && matches!(lifecycle, ActorLifecycle::Closing)
                    {
                        let reply = close_reply.take();
                        let backend = backend
                            .take()
                            .expect("backend must exist while closing a live actor");
                        backend.shutdown().await;
                        terminalize_live_activity(
                            LiveActivityTerminalContext {
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                open_tool_call_ids: &mut open_tool_call_ids,
                                pending_tool_response_ids: &mut pending_tool_response_ids,
                                active_agent_await_ids: &mut active_agent_await_ids,
                            },
                            LiveActivityTerminalStatus::Stopped,
                            "agent closed",
                        )
                        .await;
                        let close_actor = event_log.accounting_actor;
                        finish_actor_close(&accepting_input_task, &status_handle, reply, ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                        tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                        return;
                    }

                    if matches!(lifecycle, ActorLifecycle::Running)
                        && !backend_restart_in_flight
                        && context_compaction.is_some()
                    {
                        try_dispatch_context_compaction(
                            ContextCompactionDispatchContext {
                                actor_tx: &actor_tx,
                                backend: backend
                                    .as_ref()
                                    .expect("backend must exist while actor is running")
                                    .as_ref(),
                                session_store: &session_store,
                                transcript_store: &transcript_store,
                                session_id: current_session_id
                                    .as_ref()
                                    .expect("live agent must have session_id"),
                                start: &current_start,
                                status_handle: &status_handle,
                                current_session_settings: &current_session_settings,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                subscribers: &mut subscribers,
                                spawn_config: &compaction_spawn_config,
                                use_mock_backend,
                                capacity_tx: &compaction_capacity_tx,
                                backend_storage:
                                    &compaction_backend_storage,
                                execution_scope: &execution_scope,
                            },
                            &mut context_compaction,
                            ContextCompactionDispatchReadiness {
                                queue: &queue,
                                in_turn,
                                replay_pending: resume_replay_gate_pending,
                                open_tool_call_ids: &open_tool_call_ids,
                                pending_tool_response_ids: &pending_tool_response_ids,
                                background_mutation_active: !replay_state
                                    .active_background_progress
                                    .is_empty(),
                            },
                        )
                        .await;
                    }

                    // A held agent-control redirect goes out at the backend's
                    // idle for the turn it redirected, ahead of the queue.
                    if real_idle_transition
                        || (matches!(&event, ChatEvent::TypingStatusChanged(false))
                            && !in_turn
                            && pending_tool_response_ids.is_empty()
                            && open_tool_call_ids.is_empty())
                    {
                        for held in held_controls.iter_mut() {
                            if let HeldControlRelease::NextTurn { idle_seen } = &mut held.release {
                                *idle_seen = true;
                            }
                        }
                    }
                    // Cancelling an interaction after foreground idle owes an
                    // idle marker too, but must not invent a foreground turn.
                    if (real_idle_transition
                        || (matches!(&event, ChatEvent::TypingStatusChanged(false))
                            && !in_turn
                            && pending_inputs.is_empty()
                            && initial_follow_up.is_none()
                            && pending_tool_response_ids.is_empty()
                            && open_tool_call_ids.is_empty()))
                        && !backend_restart_in_flight
                        && held_controls.is_empty()
                        && tychat_handoff.is_none()
                        && !resume_replay_gate_pending
                        && !usage_paused
                        && matches!(lifecycle, ActorLifecycle::Running)
                        && !compaction_blocked
                            && project_moves.scheduled.is_none()
                        && !queue.is_empty()
                        && context_compaction.as_ref().is_none_or(|flight| {
                            queue.front().is_some_and(|queued| {
                                flight.admits_queue_sequence(queued.sequence)
                            })
                        })
                        && status_handle
                            .admit_dispatch(registry::DispatchClass::Turn)
                            .await
                            == registry::DispatchAdmission::Admitted
                    {
                        let queued = queue
                            .pop_front()
                            .expect("queue reported non-empty but pop_front returned None");

                        let review_origin = queued.origin.as_ref().and_then(MessageOrigin::review_id).cloned();
                        if let Some(review_id) = review_origin.as_ref() {
                            tracing::info!(
                                review_id = %review_id,
                                agent_id = %current_start.agent_id,
                                session_id = current_session_id
                                    .as_ref()
                                    .map(|id| id.0.as_str())
                                    .unwrap_or("<none>"),
                                queued_message_id = %queued.id,
                                queue_len = queue.len(),
                                message_len = queued.message.len(),
                                images_count = queued.images.len(),
                                "dequeued review-origin bundle"
                            );
                        }
                        update_queued_messages_snapshot(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &queue,
                            &status_handle,)
                        .await;
                        in_turn = true;
                        idle_transition_armed = false;
                        let outcome = backend
                            .as_ref()
                            .expect("backend must exist while actor is running")
                            .submit_with_accounting(AgentInput::SendMessage(
                                queued.clone().into_send_payload(),
                            ), &mut event_log.accounting)
                            .await;
                        match outcome {
                            SendOutcome::Busy(_) => {
                                // The backend opened a turn on its own initiative
                                // before this dispatch landed. Keep the message at
                                // the front of the queue; the self-started turn's
                                // idle marker re-triggers this drain.
                                tracing::info!(
                                    agent_id = %current_start.agent_id,
                                    queued_message_id = %queued.id,
                                    "backend busy with a self-started turn; requeued message at front"
                                );
                                queue.push_front(queued);
                                update_queued_messages_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &queue,
                                    &status_handle,)
                                .await;
                            }
                            SendOutcome::Closed => {
                                if let Some(review_id) = review_origin.as_ref() {
                                    tracing::warn!(
                                        review_id = %review_id,
                                        agent_id = %current_start.agent_id,
                                        queued_message_id = %queued.id,
                                        "failed to send dequeued review-origin bundle to backend"
                                    );
                                }
                                let payload = AgentErrorPayload {
                                    agent_id: current_start.agent_id.clone(),
                                    code: AgentErrorCode::Internal,
                                    message: "agent backend closed".to_owned(),
                                    fatal: true,
                                };
                                terminalize_live_activity(
                                    LiveActivityTerminalContext {
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        active_agent_await_ids: &mut active_agent_await_ids,
                                    },
                                    LiveActivityTerminalStatus::Failed,
                                    &payload.message,
                                )
                                .await;
                                actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                                enter_terminal_failure(
                                    TerminalFailureContext {
                                        accepting_input: &accepting_input_task,
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        queue: &mut queue,
                                        compaction: Some(TerminalCompactionFailureContext {
                                            flight: &mut context_compaction,
                                            session_store: &session_store,
                                            session_id: current_session_id
                                                .as_ref()
                                                .expect("live agent must have session_id"),
                                            start: &current_start,
                                            activity_stats: &mut activity_stats,
                                        }),
                                    },
                                    &payload,
                                )
                                .await;
                                park_terminal_agent(
                                    &session_store,
                                    &transcript_store,
                                    current_session_id.as_ref(),
                                    &mut pending_alias,
                                    &mut current_start,
                                    &start_tx,
                                    &mut event_log,
                                    &replay_state,
                                    &mut latest_output,
                                    &mut subscribers,
                                    &mut pending_inputs,
                                    &mut held_controls,
                                    &mut rx,
                                    &status_handle,
                                    &accepted_human_inputs,

            &mut project_moves,)
                                .await;
                                return;
                            }
                            SendOutcome::Accepted => {
                                mark_agent_turn_active(&status_handle).await;
                                if let Some(review_id) = review_origin.as_ref() {
                                    tracing::info!(
                                        review_id = %review_id,
                                        agent_id = %current_start.agent_id,
                                        queued_message_id = %queued.id,
                                        "sent dequeued review-origin bundle to backend"
                                    );
                                }
                                if let Some(review_id) = review_origin {
                                    tracing::debug!(
                                        review_id = %review_id,
                                        agent_id = %current_start.agent_id,
                                        queued_message_id = %queued.id,
                                        "dequeued review-origin bundle sent; notifying consumed"
                                    );
                                    notify_review_bundle_consumed(
                                        &review_registry,
                                        review_id,
                                        &current_start.agent_id,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
                maybe_command = async {
                    if !in_turn && let Some((message, reply)) = tychat_handoff.take() {
                        Some(AgentCommand::TychatDeliver { message, after_interrupt: true, reply })
                    } else if held_control_releasable && let Some(held) = held_controls.pop_front() {
                        tracing::info!(target: "tyde_project_entry_diagnostic", redirect = ?held.redirect,
                            release = ?held.release, in_turn, "actor releasing held agent-control delivery");
                        Some(AgentCommand::DeliverMessage {
                            input: AgentInput::SteerMessage(held.payload),
                            review_project: None,
                            redirect: held.redirect,
                            human: held.human,
                            reply: held.reply,
                        })
                        } else if !project_move_in_flight
                            && (pending_inputs.is_empty() || resume_replay_gate_pending || usage_paused)
                            && let Some(command) = project_moves.held_commands.pop_front()
                        {
                            Some(command)
                    } else {
                        next_agent_command(&mut pending_inputs, &mut rx,
                                !project_move_in_flight && !resume_replay_gate_pending && !usage_paused).await
                    }
                } => {
                    let Some(command) = maybe_command else {
                        break;
                    };
                        if project_moves.pending.is_some() && !matches!(&command,
                            AgentCommand::AwaitToolPublication { .. } | AgentCommand::NativeRegistrationSettled)
                        {
                            if let Some(movement) = project_moves.pending.as_ref() {
                                request_backend_restart_cancel(movement, &command);
                            }
                            project_moves.held_commands.push_back(command);
                            #[cfg(feature = "test-support")]
                            notify_project_move_delivery_test_gate(&current_start.name, project_moves.held_commands.back().expect("buffered project command"));
                            continue;
                        }

                    // The two input-bearing commands share one delivery path.
                    // Normalizing here keeps that path single-sourced;
                    // `delivery_ack` is the only difference between them, and
                    // the `SendInput` arm below must resolve it on every exit.
                    // An unresolved acknowledgement drops with this iteration,
                    // which the caller reads as a failed delivery.
                    let mut delivery_ack: Option<DeliveryAcknowledgement<'_>> = None;
                    let mut redirect = RunningTurnRedirect::SteerElseInterrupt;
                    // An agent-control steer or interrupt: it is steered, sent,
                    // held for its turn boundary, or refused — never queued.
                    let mut control_redirect = false;
                    let command = match command {
                        AgentCommand::DeliverMessage {
                            input,
                            review_project,
                            redirect: delivery_redirect,
                            human,
                            reply,
                        } => {

                            if let Some(project) = review_project.as_ref()
                                && (current_start.project_id.as_ref() != Some(project)
                                    || project_moves.scheduled.as_ref().is_some_and(|movement| movement.project_id.as_ref() != Some(project)))
                            {
                                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                                    "The recipient is leaving or has left the reviewed project.".to_owned(),
                                )));
                                continue;
                            }
                            control_redirect = is_agent_control_redirect(&input, delivery_redirect, &human);
                            if delivery_redirect == RunningTurnRedirect::Interrupt
                                && let Some(human) = human.as_ref()
                            {
                                if let Some(held) = held_controls.iter().find_map(|held| held.human.as_ref()) {
                                    let error = if held.id == human.id {
                                        AgentDeliveryFailure::Unconfirmed(
                                            "This replacement is still waiting for the previous turn to stop.".into(),
                                        )
                                    } else {
                                        AgentDeliveryFailure::Rejected(
                                            "Another replacement is already waiting for the previous turn to stop.".into(),
                                        )
                                    };
                                    let _ = reply.send(Err(error));
                                    continue;
                                }
                                if let Some(session) = current_session_id.as_ref()
                                    && !accepted_human_inputs.contains_key(&human.id)
                                    && !human.config.human_was_seen(&human.id)
                                {
                                    let saved_session = session.clone();
                                    let id = human.id.clone();
                                    match run_session_store_io(&session_store, move |store| {
                                        store.update_replacement(&saved_session, |records| {
                                            Ok((records.get(&id).cloned(), false))
                                        })
                                    }).await {
                                        Ok(Some(crate::store::session::StoredReplacement::Dispatching(_))) => {
                                            let _ = reply.send(Err(AgentDeliveryFailure::Unconfirmed(
                                                "Tyde could not confirm whether the replacement reached the backend. Check the conversation before sending again.".into(),
                                            )));
                                            continue;
                                        }
                                        Ok(Some(crate::store::session::StoredReplacement::Sent)) => {
                                            let _ = reply.send(Ok(()));
                                            continue;
                                        }
                                        Ok(Some(crate::store::session::StoredReplacement::Held(_))) => {
                                            let reason = match remove_saved_replacement(&session_store, session, &human.id).await {
                                                Ok(()) => "The previous replacement stopped before delivery. The prompt was not sent.".into(),
                                                Err(error) => format!("The previous replacement was not sent, and Tyde could not clear its recovery record: {error}"),
                                            };
                                            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(reason)));
                                            continue;
                                        }
                                        Ok(None) => {}
                                        Err(error) => {
                                            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(format!(
                                                "Could not check for an earlier replacement; the running turn was left alone: {error}"
                                            ))));
                                            continue;
                                        }
                                    }
                                }
                            }
                            // A retried human input that was already admitted settles
                            // as admitted before any idle-only busy refusal.
                            let Some(reply) = prepare_delivery_ack(reply, human, &input, &current_start, latest_output.output(), &mut accepted_human_inputs) else { continue; };
                            let refused = match delivery_redirect {
                                RunningTurnRedirect::IdleOnly => in_turn || resume_replay_gate_pending || usage_paused || !queue.is_empty(),
                                RunningTurnRedirect::SwarmWake => resume_replay_gate_pending || usage_paused || !queue.is_empty(),
                                _ => false,
                            };
                            if refused {
                                let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                continue;
                            }
                            delivery_ack = Some(reply);
                            redirect = delivery_redirect;
                            tracing::info!(target: "tyde_project_entry_diagnostic", ?redirect, in_turn, control_redirect,
                                    pending_move = project_moves.scheduled.is_some(), "actor received acknowledged delivery");
                            AgentCommand::SendInput(input)
                        }
                        AgentCommand::HumanInputAccepted { id, config, reply } => {
                            let _ = reply.send(Ok(accepted_human_inputs.contains_key(&id) || config.human_was_seen(&id)));
                            continue;
                        }
                        command => command,
                    };
                    match command {
                        AgentCommand::HumanInputAccepted { reply, .. } => {
                            // Answered during normalization above; fail closed.
                            let _ = reply.send(Err("Human input acceptance was not answered".to_owned()));
                        }
                        AgentCommand::TychatSend { text, reply } => {
                            let result = async {
                                if current_start.origin != protocol::AgentOrigin::Tychat {
                                    return Err("Only the Tychat agent can message the owner".to_owned());
                                }
                                if text.trim().is_empty() {
                                    return Err("Message text must not be empty".to_owned());
                                }
                                if !in_turn {
                                    return Err("tychat_send_message is only available during a turn".to_owned());
                                }
                                let turn = match tychat_turn {
                                    Some(turn) => turn,
                                    None => {
                                        let turn = tychat.begin_turn().await?;
                                        tychat_turn = Some(turn);
                                        turn
                                    }
                                };
                                let index = tychat_sends;
                                tychat
                                    .append(
                                        &current_start.agent_id,
                                        turn,
                                        crate::tychat::TychatPart::Send(index),
                                        text,
                                    )
                                    .await?;
                                tychat_sends = index + 1;
                                tychat_final_covered = true;
                                Ok(())
                            }
                            .await;
                            let _ = reply.send(result);
                        }
                        AgentCommand::TychatSettings { values, reply } => {
                            let result = async {
                                let Some(schema) = session_schema.as_ref() else {
                                    return Ok(false);
                                };
                                let mut update = values.clone();
                                for key in current_session_settings.0.keys() {
                                    if !update.0.contains_key(key) {
                                        update
                                            .0
                                            .insert(key.clone(), protocol::SessionSettingValue::Null);
                                    }
                                }
                                validate_session_settings_values(schema, &values)?;
                                if validate_runtime_session_settings_update(
                                    current_start.backend_kind,
                                    &current_session_settings,
                                    &update,
                                )
                                .is_err()
                                {
                                    return Ok(false);
                                }
                                backend
                                    .as_mut()
                                    .ok_or("Tychat backend is unavailable")?
                                    .update_session_settings(protocol::SetSessionSettingsPayload {
                                        values: update,
                                    })
                                    .await?;
                                session_store
                                    .set_session_settings(
                                        current_session_id
                                            .as_ref()
                                            .ok_or("Tychat session missing")?,
                                        values.clone(),
                                    )
                                    .await?;
                                current_session_settings = values;
                                append_event(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    FrameKind::SessionSettings,
                                    &SessionSettingsPayload {
                                        values: current_session_settings.clone(),
                                        schema: Some(schema.clone()),
                                    },
                                )
                                .await;
                                Ok(true)
                            }
                            .await;
                            let _ = reply.send(result);
                        }
                        AgentCommand::TychatDeliver {
                            message,
                            after_interrupt,
                            reply,
                        } => {
                            if current_start.origin != protocol::AgentOrigin::Tychat
                                || !matches!(lifecycle, ActorLifecycle::Running)
                                || active_compaction.is_some()
                                || compaction_blocked
                                || context_compaction.is_some()
                                || resume_replay_gate_pending
                                || usage_paused
                                || tychat_handoff.is_some()
                            {
                                let _ = reply.send(Err(
                                    "Tychat agent cannot accept input at this lifecycle boundary".into(),
                                ));
                                continue;
                            }
                            let mut payload = SendMessagePayload {
                                message: message.text.clone(),
                                images: None,
                                origin: Some(MessageOrigin::Tychat {
                                    message_id: message.message_id.clone(),
                                }),
                                tool_response: None,
                            };
                            if pending_tool_response_ids.len() > 1 {
                                let _ = reply.send(Err(
                                    "Multiple pending questions require a response in Tyde".into(),
                                ));
                                continue;
                            }
                            if let Some(id) = pending_tool_response_ids.iter().next() {
                                let result = open_tool_requests
                                    .get(id)
                                    .ok_or_else(|| "Pending Tychat question missing".to_owned())
                                    .and_then(|request| crate::tychat::answer(request, &message.text));
                                match result {
                                    Ok(answer) => payload.tool_response = Some(answer),
                                    Err(error) => {
                                        let _ = reply.send(Err(error));
                                        continue;
                                    }
                                }
                            }
                            let answering = payload.tool_response.is_some();
                            let class = if answering {
                                registry::DispatchClass::ToolResponse
                            } else if in_turn {
                                registry::DispatchClass::Redirect
                            } else {
                                registry::DispatchClass::Turn
                            };
                            if status_handle.admit_dispatch(class).await
                                != registry::DispatchAdmission::Admitted
                            {
                                let _ = reply.send(Err(
                                    "Tychat delivery admission refused; message was not queued".into(),
                                ));
                                continue;
                            }
                            let mut path = if answering {
                                protocol::TychatDeliveryPath::Answered
                            } else if after_interrupt {
                                protocol::TychatDeliveryPath::InterruptedThenStarted
                            } else {
                                protocol::TychatDeliveryPath::Started
                            };
                            let backend = backend.as_ref().expect("live actor owns a backend");
                            if in_turn && !answering {
                                match backend.steer(payload.clone()).await {
                                    SteerOutcome::Accepted => {
                                        mark_agent_turn_active(&status_handle).await;
                                        let _ = reply.send(Ok(protocol::TychatDeliveryReceipt {
                                            message_id: message.message_id,
                                            path: protocol::TychatDeliveryPath::Steered,
                                        }));
                                        continue;
                                    }
                                    SteerOutcome::Unsupported(_) => {
                                        if backend.interrupt().await {
                                            tychat_handoff = Some((message, reply));
                                        } else {
                                            let _ = reply.send(Err(
                                                "Tychat backend refused interrupt; message was not queued"
                                                    .into(),
                                            ));
                                        }
                                        continue;
                                    }
                                    SteerOutcome::NoActiveTurn(_) => {
                                        path = protocol::TychatDeliveryPath::StartedAfterRace;
                                        // The provider, not a delayed idle event, authoritatively closed this turn.
                                        if let Some(turn) = tychat_turn.take() {
                                            let final_text = tychat_final.take();
                                            tychat_sends = 0;
                                            if !std::mem::take(&mut tychat_final_covered)
                                                && let Some(text) = final_text
                                                && let Err(error) = tychat
                                                    .append(
                                                        &current_start.agent_id,
                                                        turn,
                                                        crate::tychat::TychatPart::Final,
                                                        text,
                                                    )
                                                    .await
                                            {
                                                tychat.fail(error).await;
                                            }
                                        }
                                    }
                                    SteerOutcome::Closed => {
                                        let _ = reply.send(Err("Tychat backend closed".into()));
                                        continue;
                                    }
                                }
                            }
                            match backend
                                .submit_with_accounting(AgentInput::SendMessage(payload.clone()), &mut event_log.accounting)
                                .await
                            {
                                SendOutcome::Accepted => {
                                    if answering {
                                        append_chat_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &mut replay_state,
                                            &ChatEvent::MessageAdded(ChatMessage {
                                                inline_images: Vec::new(),
                                                origin: payload.origin,
                                                message_id: None,
                                                timestamp: now_ms(),
                                                sender: MessageSender::User,
                                                content: message.text,
                                                reasoning: None,
                                                tool_calls: Vec::new(),
                                                model_info: None,
                                                token_usage: None,
                                                context_breakdown: None,
                                                images: None,
                                            }),
                                        )
                                        .await;
                                        status_handle
                                            .update(|status| {
                                                status.blocked_on_user_response = false;
                                                status.pending_user_response = None;
                                            })
                                            .await;
                                    }
                                    in_turn = true;
                                    idle_transition_armed = false;
                                    mark_agent_turn_active(&status_handle).await;
                                    let _ = reply.send(Ok(protocol::TychatDeliveryReceipt {
                                        message_id: message.message_id,
                                        path,
                                    }));
                                }
                                SendOutcome::Busy(_) => {
                                    let _ = reply.send(Err(
                                        "Tychat backend became busy before start; message was not queued"
                                            .into(),
                                    ));
                                }
                                SendOutcome::Closed => {
                                    let _ = reply.send(Err("Tychat backend closed".into()));
                                }
                            }
                        }
                        AgentCommand::DeliverMessage { reply, .. } => {
                            // Normalization above rewrites every delivery into
                            // `SendInput`, so this is unreachable. Fail closed
                            // rather than assert: a caller must never read an
                            // unhandled command as a delivered message.
                            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(DELIVERY_NOT_ACKNOWLEDGED.to_owned())));
                        }
                        AgentCommand::SendInput(input) => {
                            let hold_for_replacement = replacing
                                && matches!(&input, AgentInput::SendMessage(message) | AgentInput::SteerMessage(message)
                                    if message.tool_response.is_none());
                            if resume_replay_gate_pending || hold_for_replacement {
                                if resume_replay_gate_pending && (control_redirect || redirect == RunningTurnRedirect::Interrupt
                                    || matches!(input, AgentInput::EditQueuedMessage(_)))
                                {
                                    if let Some(reply) = delivery_ack.take() {
                                        let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                                            DELIVERY_REJECTED_REPLAY.to_owned(),
                                        )));
                                    }
                                    continue;
                                }
                                // Accepted, not rejected: the resume barrier is
                                // transient and the message is dispatched once
                                // it lifts. Mark the queued work active before
                                // acknowledging so the caller cannot read Idle,
                                // and record the acceptance so completing the
                                // barrier cannot publish Idle back over it.
                                // A message that cannot be held durably is
                                // refused, since a restart would lose it.
                                let held = match hold_gated_input(
                                    input,
                                    &mut queue,
                                    &mut next_queue_sequence,
                                    &status_handle,
                                )
                                .await
                                {
                                    Ok(held) => held,
                                    Err(error) => {
                                        if !reject_agent_delivery(delivery_ack.take(), &error) {
                                            let payload = AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message: error,
                                                fatal: false,
                                            };
                                            append_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                FrameKind::AgentError,
                                                &payload,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                };
                                if delivery_ack.is_some() {
                                    mark_agent_work_pending(&status_handle).await;
                                    acknowledged_gated_deliveries =
                                        acknowledged_gated_deliveries.saturating_add(1);
                                }
                                if let Some(input) = held {
                                    pending_inputs.push_back(input);
                                } else {
                                    update_queued_messages_snapshot(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &queue,
                                        &status_handle,)
                                    .await;
                                }
                                if let Some(reply) = delivery_ack.take() {
                                    let _ = reply.send(Ok(()));
                                }
                                continue;
                            }
                            if matches!(lifecycle, ActorLifecycle::Closing) {
                                // An acknowledged delivery has a caller to
                                // answer. Fire-and-forget input has a human
                                // watching the chat instead, so it needs a
                                // transcript rejection — dropping it silently
                                // left a typed message with no trace at all.
                                if !reject_agent_delivery(
                                    delivery_ack.take(),
                                    DELIVERY_REJECTED_CLOSING,
                                ) {
                                    let payload = closing_input_rejected_payload(
                                        &current_start.agent_id,
                                    );
                                    append_event(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        FrameKind::AgentError,
                                        &payload,
                                    )
                                    .await;
                                }
                                continue;
                            }
                            if active_compaction.is_some() || compaction_blocked {
                                if reject_agent_delivery(
                                    delivery_ack.take(),
                                    DELIVERY_REJECTED_COMPACTING,
                                ) {
                                    continue;
                                }
                                let payload =
                                    compaction_input_rejected_payload(&current_start.agent_id);
                                append_event(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    FrameKind::AgentError,
                                    &payload,
                                )
                                .await;
                                continue;
                            }
                            // Explicit cancellation also applies to unanswered
                            // interactions that outlive the foreground turn.
                            let input = match input {
                                AgentInput::SteerMessage(payload)
                                    if redirect == RunningTurnRedirect::ReplacementOnIdle
                                        || payload.tool_response.is_some()
                                        || (!in_turn
                                            && !(redirect == RunningTurnRedirect::Interrupt
                                                && !pending_tool_response_ids.is_empty()))
                                        || usage_paused
                                        || (context_compaction.is_some()
                                            && !control_redirect
                                            && redirect != RunningTurnRedirect::Interrupt) =>
                                {
                                    tracing::info!(target: "tyde_project_entry_diagnostic", ?redirect, in_turn,
                                        usage_paused, context_compaction = context_compaction.is_some(),
                                        tool_response = payload.tool_response.is_some(), "actor normalized steer to send");
                                    AgentInput::SendMessage(payload)
                                }
                                input => input,
                            };
                            if usage_paused && matches!(&input, AgentInput::SendMessage(msg) if msg.tool_response.is_some()) {
                                pending_inputs.push_back(input);
                                if let Some(reply) = delivery_ack.take() { let _ = reply.send(Ok(())); }
                                continue;
                            }
                            match input {
                                AgentInput::SendMessage(msg) => {
                                    let admitted_tool_response = msg.tool_response.clone();
                                    let admitted_message = msg.message.clone();
                                    let required_continuation = matches!(msg.origin, Some(MessageOrigin::System | MessageOrigin::HostRestart));
                                    let admitted_images = msg.images.clone();
                                    let review_origin = msg.origin.as_ref().and_then(MessageOrigin::review_id).cloned();
                                    let message_len = msg.message.len();
                                    let images_count = msg.images.as_ref().map_or(0, Vec::len);
                                    let stale_tool_response = matches!(
                                        msg.tool_response.as_ref(),
                                        Some(
                                            protocol::SendMessageToolResponse::ExitPlanMode {
                                                tool_call_id,
                                                ..
                                            }
                                            | protocol::SendMessageToolResponse::AskUserQuestion {
                                                tool_call_id,
                                                ..
                                            }
                                        ) if !pending_tool_response_ids.contains(tool_call_id)
                                    );
                                    if stale_tool_response {
                                        if !reject_agent_delivery(
                                            delivery_ack.take(),
                                            "tool response does not match a pending interaction",
                                        ) {
                                            let event = stale_tool_response_rejected_event();
                                            append_chat_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                &mut replay_state,
                                                &event,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                    let invalid_tool_response = msg
                                        .tool_response
                                        .as_ref()
                                        .and_then(|response| {
                                            let tool_call_id = match response {
                                                protocol::SendMessageToolResponse::ExitPlanMode {
                                                    tool_call_id,
                                                    ..
                                                }
                                                | protocol::SendMessageToolResponse::AskUserQuestion {
                                                    tool_call_id,
                                                    ..
                                                } => tool_call_id,
                                            };
                                            let request = open_tool_requests.get(tool_call_id)?;
                                            match (response, &request.tool_type) {
                                                (
                                                    protocol::SendMessageToolResponse::AskUserQuestion {
                                                        answer,
                                                        structured_answers: None,
                                                        ..
                                                    },
                                                    protocol::ToolRequestType::AskUserQuestion { .. },
                                                ) if answer.trim().is_empty() => Some(
                                                    "A question response must contain an answer",
                                                ),
                                                (
                                                    protocol::SendMessageToolResponse::ExitPlanMode {
                                                        decision: protocol::ExitPlanModeDecision::Approve,
                                                        feedback: Some(_),
                                                        ..
                                                    },
                                                    protocol::ToolRequestType::ExitPlanMode { .. },
                                                ) => Some(
                                                    "Plan approval cannot include rejection feedback",
                                                ),
                                                (
                                                    protocol::SendMessageToolResponse::AskUserQuestion { structured_answers: Some(answers), .. },
                                                    protocol::ToolRequestType::AskUserQuestion { questions, .. },
                                                ) => {
                                                    let valid = answers.len() == questions.len() && questions.iter().all(|question| {
                                                        let matches = answers.iter().filter(|answer| question.id.as_ref() == Some(&answer.question_id)).collect::<Vec<_>>();
                                                        matches.len() == 1 && question.validate_structured_answer(matches[0]).is_ok()
                                                    });
                                                    (!valid).then_some("Structured answer does not satisfy the pending questions")
                                                },
                                                (
                                                    protocol::SendMessageToolResponse::AskUserQuestion { .. },
                                                    protocol::ToolRequestType::AskUserQuestion { .. },
                                                )
                                                | (
                                                    protocol::SendMessageToolResponse::ExitPlanMode { .. },
                                                    protocol::ToolRequestType::ExitPlanMode { .. },
                                                ) => None,
                                                _ => Some(
                                                    "Tool response kind does not match the pending request",
                                                ),
                                            }
                                        });
                                    if let Some(message) = invalid_tool_response {
                                        if !reject_agent_delivery(
                                            delivery_ack.take(),
                                            message,
                                        ) {
                                            let event = tool_response_rejected_event(message);
                                            append_chat_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                &mut replay_state,
                                                &event,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                    let is_tool_response = msg.tool_response.is_some();
                                    let supersedes_blocking_question = !is_tool_response
                                        && matches!(msg.origin, None | Some(MessageOrigin::User))
                                        && !usage_paused
                                        && context_compaction.is_none()
                                        && pending_tool_response_ids.iter().any(|id| {
                                            open_tool_requests.get(id).is_some_and(|request| matches!(
                                                request.tool_type,
                                                protocol::ToolRequestType::AskUserQuestion {
                                                    mode: protocol::UserQuestionMode::Blocking,
                                                    ..
                                                }
                                            ))
                                        });
                                    let clear_pending_response = match msg.tool_response.as_ref() {
                                        Some(protocol::SendMessageToolResponse::ExitPlanMode {
                                            tool_call_id,
                                            ..
                                        }
                                        | protocol::SendMessageToolResponse::AskUserQuestion {
                                            tool_call_id,
                                            ..
                                        }) if pending_tool_response_ids.contains(tool_call_id) => {
                                            Some((
                                                pending_tool_response_ids.len() == 1,
                                                pending_tool_response_ids.iter().any(|id| {
                                                    id != tool_call_id && open_tool_requests.get(id).is_some_and(|request| {
                                                        user_response_blocks_turn(&request.tool_type)
                                                    })
                                                }),
                                            ))
                                        }
                                        _ => None,
                                    };
                                    if !is_tool_response && !pending_tool_response_ids.is_empty() {
                                        tracing::info!(
                                            pending_responses = pending_tool_response_ids.len(),
                                            in_turn,
                                            usage_paused,
                                            compacting = context_compaction.is_some(),
                                            human_input = matches!(msg.origin, None | Some(MessageOrigin::User)),
                                            supersedes_blocking_question,
                                            "Routing input while a user response is pending"
                                        );
                                    }
                                    if !is_tool_response {
                                        status_handle
                                            .update(|status| {
                                                status.activity_counter =
                                                    status.activity_counter.saturating_add(1);
                                            })
                                            .await;
                                    }
                                    let admission = if (usage_paused
                                        || in_turn
                                        || context_compaction.is_some()
                                            || project_moves.scheduled.is_some())
                                        && !is_tool_response
                                    {
                                        None
                                    } else {
                                        Some(
                                            status_handle
                                                .admit_dispatch(if is_tool_response {
                                                    registry::DispatchClass::ToolResponse
                                                } else {
                                                    registry::DispatchClass::Turn
                                                })
                                                .await,
                                        )
                                    };
                                    tracing::info!(target: "tyde_project_entry_diagnostic", ?admission, ?redirect, in_turn,
                                            pending_move = project_moves.scheduled.is_some(), is_tool_response,
                                        "actor ordinary send admission");
                                    if is_tool_response
                                        && admission
                                            == Some(registry::DispatchAdmission::HostStopping)
                                    {
                                        if !reject_agent_delivery(
                                            delivery_ack.take(),
                                            DELIVERY_REJECTED_HOST_STOPPING,
                                        ) {
                                            let event = tool_response_rejected_event(
                                                DELIVERY_REJECTED_HOST_STOPPING,
                                            );
                                            append_chat_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                &mut replay_state,
                                                &event,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                    if admission == Some(registry::DispatchAdmission::Unrecorded) {
                                        if !reject_agent_delivery(
                                            delivery_ack.take(),
                                            DELIVERY_REJECTED_UNRECORDED,
                                        ) {
                                            let payload = unrecorded_input_rejected_payload(
                                                &current_start.agent_id,
                                            );
                                            append_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                FrameKind::AgentError,
                                                &payload,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                    if admission != Some(registry::DispatchAdmission::Admitted) {
                                        if redirect == RunningTurnRedirect::ReplacementOnIdle {
                                            reject_agent_delivery(delivery_ack.take(), "The replacement could not start; the prompt was not sent.");
                                            continue;
                                        }
                                        if matches!(
                                            redirect,
                                            RunningTurnRedirect::IdleOnly
                                                | RunningTurnRedirect::SwarmWake
                                        ) {
                                            if let Some(reply) = delivery_ack.take() {
                                                let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                            }
                                            continue;
                                        }
                                        if control_redirect
                                            && let Some(reply) = delivery_ack.take()
                                        {
                                            let release = match admission {
                                                Some(registry::DispatchAdmission::HostStopping) => {
                                                    reject_agent_delivery(Some(reply), DELIVERY_REJECTED_HOST_STOPPING);
                                                    continue;
                                                }
                                                None if usage_paused => {
                                                    reject_agent_delivery(Some(reply), DELIVERY_REJECTED_USAGE_PAUSED);
                                                    continue;
                                                }
                                                Some(_) => {
                                                    reject_agent_delivery(Some(reply), DELIVERY_REJECTED_RECOVERY_PENDING);
                                                    continue;
                                                }
                                                None if in_turn => HeldControlRelease::Redirect,
                                                None => HeldControlRelease::NextTurn { idle_seen: true },
                                            };
                                            hold_agent_control(&mut held_controls, reply, msg, redirect, release);
                                            continue;
                                        }
                                        let queued_message_id =
                                            QueuedMessageId(Uuid::new_v4().to_string());
                                        let sequence = next_queue_sequence;
                                        next_queue_sequence =
                                            next_queue_sequence.saturating_add(1);
                                        queue.push_back(SequencedQueuedMessage {
                                            sequence,
                                            entry: QueuedMessageEntry {
                                                queued_for_project_move: project_moves.scheduled.is_some(),
                                                id: queued_message_id.clone(),
                                                message: msg.message,
                                                images: msg.images.unwrap_or_default(),
                                                origin: msg.origin,
                                            },
                                        });
                                        if let Some(review_id) = review_origin.as_ref() {
                                            tracing::info!(
                                                review_id = %review_id,
                                                agent_id = %current_start.agent_id,
                                                session_id = current_session_id
                                                    .as_ref()
                                                    .map(|id| id.0.as_str())
                                                    .unwrap_or("<none>"),
                                                queued_message_id = %queued_message_id,
                                                queue_len = queue.len(),
                                                message_len,
                                                images_count,
                                                "queued review-origin bundle"
                                            );
                                        }
                                        if !(QueueAdmission {
                                            stream: &canonical_stream,
                                            log: &mut event_log,
                                            subscribers: &mut subscribers,
                                            queue: &mut queue,
                                            status: &status_handle,
                                        }).accept(&queued_message_id, &mut delivery_ack).await {
                                            continue;
                                        }
                                        if let Some(reply) = delivery_ack.take() {
                                            // Queued behind the open turn counts
                                            // as accepted. Mark active first:
                                            // between a cancellation and the
                                            // backend's idle marker the status
                                            // reads completed while `in_turn` is
                                            // still true, so acknowledging
                                            // without this would leave the agent
                                            // Idle with a message it never ran.
                                            if reply.is_control() && in_turn { mark_agent_work_pending(&status_handle).await; }
                                            let _ = reply.send(Ok(()));
                                        }
                                        if supersedes_blocking_question {
                                            tracing::info!("Withdrawing a blocking question superseded by user input");
                                            if !backend.as_ref().expect("backend must exist while actor is running").interrupt().await {
                                                let payload = AgentErrorPayload {
                                                    agent_id: current_start.agent_id.clone(),
                                                    code: AgentErrorCode::Internal,
                                                    message: "agent backend could not cancel the superseded question".to_owned(),
                                                    fatal: false,
                                                };
                                                append_event(&canonical_stream, &mut event_log, &mut subscribers, FrameKind::AgentError, &payload).await;
                                            }
                                        }
                                    } else {
                                        if let Some(review_id) = review_origin.as_ref() {
                                            tracing::info!(
                                                review_id = %review_id,
                                                agent_id = %current_start.agent_id,
                                                session_id = current_session_id
                                                    .as_ref()
                                                    .map(|id| id.0.as_str())
                                                    .unwrap_or("<none>"),
                                                queue_len = queue.len(),
                                                message_len,
                                                images_count,
                                                "sending review-origin bundle to backend"
                                            );
                                        }
                                        let backend_ref = backend
                                            .as_ref()
                                            .expect("backend must exist while actor is running");
                                        let replacement = if redirect == RunningTurnRedirect::ReplacementOnIdle {
                                            let Some(human) = delivery_ack.as_ref().and_then(|ack| ack.human.as_ref()) else {
                                                tracing::error!("released replacement lacks human input custody");
                                                if let Some(reply) = delivery_ack.take() {
                                                    let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                                                        "Tyde lost custody of the held replacement; the prompt was not sent.".into(),
                                                    )));
                                                }
                                                continue;
                                            };
                                            let Some(session) = current_session_id.clone() else {
                                                reject_agent_delivery(delivery_ack.take(), DELIVERY_REJECTED_UNRECORDED);
                                                continue;
                                            };
                                            let id = human.input.id.clone();
                                            let key = id.clone();
                                            let saved = msg.clone();
                                            if let Err(error) = run_session_store_io(&session_store, {
                                                let session = session.clone();
                                                move |store| store.update_replacement(&session, |records| {
                                                    records.insert(key, crate::store::session::StoredReplacement::Dispatching(saved));
                                                    Ok(((), true))
                                                })
                                            }).await {
                                                if let Some(reply) = delivery_ack.take() {
                                                    let _ = reply.send(Err(AgentDeliveryFailure::Rejected(format!(
                                                        "The replacement was not sent: {error}"
                                                    ))));
                                                }
                                                continue;
                                            }
                                            Some((session, id))
                                        } else {
                                            None
                                        };
                                        if !in_turn {
                                            in_turn = true;
                                            idle_transition_armed = false;
                                        }
                                        let outcome = backend_ref
                                            .submit_with_accounting(AgentInput::SendMessage(msg), &mut event_log.accounting)
                                            .await;
                                        if let SendOutcome::Busy(input) = outcome {
                                            if matches!(redirect, RunningTurnRedirect::Interrupt | RunningTurnRedirect::ReplacementOnIdle) && !control_redirect {
                                                // Busy hands back an unconsumed input. A provider turn
                                                // won the idle edge; keep custody until its own idle.
                                                mark_agent_turn_active(&status_handle).await;
                                                let Some(ack) = delivery_ack.take() else {
                                                    tracing::error!("busy replacement missing acknowledgement");
                                                    continue;
                                                };
                                                let (AgentInput::SendMessage(payload), Some(human), Some(session)) =
                                                    (input, ack.human.as_ref(), current_session_id.as_ref())
                                                else {
                                                    reject_agent_delivery(Some(ack), DELIVERY_REJECTED_UNRECORDED);
                                                    continue;
                                                };
                                                match save_held_replacement(&session_store, session, human, &payload).await {
                                                    Ok(human) => {
                                                        tracing::info!(?redirect, "holding replacement across a self-started backend turn");
                                                        held_controls.push_front(HeldControlDelivery {
                                                            payload,
                                                            redirect: RunningTurnRedirect::ReplacementOnIdle,
                                                            release: HeldControlRelease::NextTurn { idle_seen: false },
                                                            reply: ack.reply,
                                                            human: Some(human),
                                                        });
                                                    }
                                                    Err(error) => {
                                                        let mut reason = format!("The replacement was not sent and could not be saved: {error}");
                                                        if let Some((session, id)) = &replacement
                                                            && let Err(error) = remove_saved_replacement(&session_store, session, id).await
                                                        {
                                                            reason.push_str(&format!(". Tyde could not clear the recovery record: {error}"));
                                                        }
                                                        let _ = ack.send(Err(AgentDeliveryFailure::Rejected(reason)));
                                                    }
                                                }
                                                continue;
                                            }
                                            if matches!(
                                                redirect,
                                                RunningTurnRedirect::IdleOnly
                                                    | RunningTurnRedirect::SwarmWake
                                            ) {
                                                tracing::info!("Swarm native admission deferred: backend is busy; no ordinary message queued");
                                                mark_agent_turn_active(&status_handle).await;
                                                if let Some(reply) = delivery_ack.take() {
                                                    let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                                }
                                                continue;
                                            }
                                            match input {
                                                AgentInput::SendMessage(payload)
                                                    if payload.tool_response.is_none() =>
                                                {
                                                    if control_redirect
                                                        && let Some(reply) = delivery_ack.take()
                                                    {
                                                        // Redirects the turn the
                                                        // backend started itself.
                                                        hold_agent_control(&mut held_controls, reply, payload, redirect, HeldControlRelease::Redirect);
                                                        continue;
                                                    }
                                                    tracing::info!(
                                                        agent_id = %current_start.agent_id,
                                                        "backend busy with a self-started turn; queued message at front"
                                                    );
                                                    let sequence = next_queue_sequence;
                                                    next_queue_sequence =
                                                        next_queue_sequence.saturating_add(1);
                                                    let entry = queued_entry_from_send_payload(payload);
                                                    let id = entry.id.clone();
                                                    queue.push_front(SequencedQueuedMessage { sequence, entry });
                                                    if !(QueueAdmission {
                                                        stream: &canonical_stream,
                                                        log: &mut event_log,
                                                        subscribers: &mut subscribers,
                                                        queue: &mut queue,
                                                        status: &status_handle,
                                                    }).accept(&id, &mut delivery_ack).await {
                                                        continue;
                                                    }
                                                    if let Some(reply) = delivery_ack.take() {
                                                        // A Busy hand-back is a
                                                        // requeue, not a refusal:
                                                        // the actor still owns
                                                        // the message and will
                                                        // send it when the
                                                        // self-started turn ends.
                                                        if reply.is_control() { mark_agent_turn_active(&status_handle)
                                                            .await; }
                                                        let _ = reply.send(Ok(()));
                                                    }
                                                }
                                                _ => {
                                                    // Tool responses answer the
                                                    // backend's active turn, so a
                                                    // busy hand-back for one is a
                                                    // backend contract violation.
                                                    tracing::error!(
                                                        agent_id = %current_start.agent_id,
                                                        "backend handed back a non-requeueable input as Busy"
                                                    );
                                                    reject_agent_delivery(
                                                        delivery_ack.take(),
                                                        DELIVERY_NOT_ACKNOWLEDGED,
                                                    );
                                                }
                                            }
                                            // The requeued (or rejected) input was
                                            // not delivered: skip the post-send
                                            // bookkeeping below so e.g. a review
                                            // bundle is not marked consumed.
                                            continue;
                                        } else if matches!(outcome, SendOutcome::Closed) {
                                            if let Some(review_id) = review_origin.as_ref() {
                                                tracing::warn!(
                                                    review_id = %review_id,
                                                    agent_id = %current_start.agent_id,
                                                    session_id = current_session_id
                                                        .as_ref()
                                                        .map(|id| id.0.as_str())
                                                        .unwrap_or("<none>"),
                                                    "failed to send review-origin bundle to backend"
                                                );
                                            }
                                            // Report the refusal before the
                                            // terminal transition so the caller
                                            // learns its message was never
                                            // delivered, not merely that the
                                            // agent later died.
                                            if replacement.is_some() {
                                                if let Some(reply) = delivery_ack.take() {
                                                    let _ = reply.send(Err(AgentDeliveryFailure::Unconfirmed(
                                                        "The backend closed before Tyde could confirm the replacement was sent.".into(),
                                                    )));
                                                }
                                            } else {
                                                reject_agent_delivery(
                                                    delivery_ack.take(),
                                                    DELIVERY_REJECTED_BACKEND_CLOSED,
                                                );
                                            }
                                            let payload = AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message: "agent backend closed".to_owned(),
                                                fatal: true,
                                            };
                                            terminalize_live_activity(
                                                LiveActivityTerminalContext {
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    open_tool_call_ids: &mut open_tool_call_ids,
                                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                                    active_agent_await_ids: &mut active_agent_await_ids,
                                                },
                                                LiveActivityTerminalStatus::Failed,
                                                &payload.message,
                                            )
                                            .await;
                                            actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                                            enter_terminal_failure(
                                                TerminalFailureContext {
                                                    accepting_input: &accepting_input_task,
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    queue: &mut queue,
                                                    compaction: Some(TerminalCompactionFailureContext {
                                                        flight: &mut context_compaction,
                                                        session_store: &session_store,
                                                        session_id: current_session_id
                                                            .as_ref()
                                                            .expect("live agent must have session_id"),
                                                        start: &current_start,
                                                        activity_stats: &mut activity_stats,
                                                    }),
                                                },
                                                &payload,
                                            )
                                            .await;
                                            park_terminal_agent(
                                                &session_store,
                                                &transcript_store,
                                                current_session_id.as_ref(),
                                                &mut pending_alias,
                                                &mut current_start,
                                                &start_tx,
                                                &mut event_log,
                                                &replay_state,
                                                &mut latest_output,
                                                &mut subscribers,
                                                &mut pending_inputs,
                                                &mut held_controls,
                                                &mut rx,
                                                &status_handle,
                                                &accepted_human_inputs,

            &mut project_moves,)
                                            .await;
                                            return;
                                        }
                                        if required_continuation {
                                            for held in held_controls.iter_mut() {
                                                held.release = HeldControlRelease::NextTurn { idle_seen: false };
                                            }
                                            tracing::info!(target: "tyde_project_entry_diagnostic", held_controls = held_controls.len(), "held controls fenced behind required continuation");
                                        }
                                        if !is_tool_response {
                                            mark_agent_turn_active(&status_handle).await;
                                        }
                                        if let Some(tool_response) = admitted_tool_response {
                                            let tool_call_id = match &tool_response {
                                                protocol::SendMessageToolResponse::AskUserQuestion {
                                                    tool_call_id,
                                                    ..
                                                }
                                                | protocol::SendMessageToolResponse::ExitPlanMode {
                                                    tool_call_id,
                                                    ..
                                                } => tool_call_id.clone(),
                                            };
                                            let has_message_content = !admitted_message.trim().is_empty()
                                                || admitted_images.as_ref().is_some_and(|images| !images.is_empty());
                                            tracing::debug!(
                                                has_message_content,
                                                message_len,
                                                images_count,
                                                "committing tool response transcript content"
                                            );
                                            if has_message_content {
                                                append_chat_event(
                                                    &canonical_stream,
                                                    &mut event_log,
                                                    &mut subscribers,
                                                    &mut replay_state,
                                                    &ChatEvent::MessageAdded(ChatMessage {
                                                        inline_images: Vec::new(),
                                                        origin: None,
                                                        message_id: None,
                                                        timestamp: now_ms(),
                                                        sender: MessageSender::User,
                                                        content: admitted_message,
                                                        reasoning: None,
                                                        tool_calls: Vec::new(),
                                                        model_info: None,
                                                        token_usage: None,
                                                        context_breakdown: None,
                                                        images: admitted_images,
                                                    }),
                                                )
                                                .await;
                                            }
                                            mark_transcript_authoritative(
                                                &transcript_store,
                                                current_session_id.as_ref().expect(
                                                    "live agent must have session_id",
                                                ),
                                            )
                                            .await;
                                            eprintln!(
                                                "TYDE TOOL RESPONSE COMMIT tool_call_id={} event_log_len={}",
                                                tool_call_id,
                                                event_log.len(),
                                            );
                                        }
                                        if let Some((clear_pending_response, blocked_on_user_response)) = clear_pending_response {
                                            status_handle
                                                .update(|s| {
                                                    if clear_pending_response {
                                                        s.pending_user_response = None;
                                                    }
                                                    s.blocked_on_user_response = blocked_on_user_response;
                                                    s.turn_completed = false;
                                                    s.is_thinking = true;
                                                    s.activity_counter =
                                                        s.activity_counter.saturating_add(1);
                                                })
                                                .await;
                                        }
                                        if let Some(reply) = delivery_ack.take() {
                                            if is_tool_response {
                                                // Agent-control delivery carries
                                                // a plain follow-up, never a tool
                                                // response, but the active-before-
                                                // acknowledge contract has to hold
                                                // for whatever reaches here.
                                                if reply.is_control() { mark_agent_turn_active(&status_handle).await; }
                                            }
                                            if let Some((session, id)) = replacement {
                                                settle_sent_replacement(reply, &session_store, session, id).await;
                                            } else {
                                                let _ = reply.send(Ok(()));
                                            }
                                        }
                                        if let Some(review_id) = review_origin {
                                            tracing::debug!(
                                                review_id = %review_id,
                                                agent_id = %current_start.agent_id,
                                                "review-origin bundle sent; notifying consumed"
                                            );
                                            notify_review_bundle_consumed(
                                                &review_registry,
                                                review_id,
                                                &current_start.agent_id,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                AgentInput::SteerMessage(msg) => {
                                    let review_origin = msg.origin.as_ref().and_then(MessageOrigin::review_id).cloned();
                                    status_handle
                                        .update(|status| {
                                            status.activity_counter =
                                                status.activity_counter.saturating_add(1);
                                        })
                                        .await;
                                    let redirect_admission = status_handle
                                        .admit_dispatch(registry::DispatchClass::Redirect)
                                        .await;
                                    if redirect_admission != registry::DispatchAdmission::Admitted {
                                        if redirect == RunningTurnRedirect::SwarmWake {
                                            if let Some(reply) = delivery_ack.take() {
                                                let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                            }
                                            continue;
                                        }
                                        if (control_redirect || redirect == RunningTurnRedirect::Interrupt)
                                            && let Some(reply) = delivery_ack.take()
                                        {
                                            let reason = match redirect_admission {
                                                registry::DispatchAdmission::RecoveryPending => DELIVERY_REJECTED_RECOVERY_PENDING,
                                                registry::DispatchAdmission::HostStopping => DELIVERY_REJECTED_HOST_STOPPING,
                                                registry::DispatchAdmission::Admitted
                                                | registry::DispatchAdmission::Unrecorded => DELIVERY_REJECTED_UNRECORDED,
                                            };
                                            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(reason.to_owned())));
                                            continue;
                                        }
                                        let sequence = next_queue_sequence;
                                        next_queue_sequence = next_queue_sequence.saturating_add(1);
                                        let entry = queued_entry_from_send_payload(msg);
                                        let id = entry.id.clone();
                                        queue.push_back(SequencedQueuedMessage { sequence, entry });
                                        if !(QueueAdmission {
                                            stream: &canonical_stream,
                                            log: &mut event_log,
                                            subscribers: &mut subscribers,
                                            queue: &mut queue,
                                            status: &status_handle,
                                        }).accept(&id, &mut delivery_ack).await {
                                            continue;
                                        }
                                        if let Some(reply) = delivery_ack.take() {
                                            if reply.is_control() && in_turn { mark_agent_work_pending(&status_handle).await; }
                                            let _ = reply.send(Ok(()));
                                        }
                                        continue;
                                    }
                                    tracing::info!(target: "tyde_project_entry_diagnostic", ?redirect, "actor redirect admitted");
                                    let (payload, interrupt_turn) = if redirect
                                        == RunningTurnRedirect::Interrupt
                                    {
                                        (msg, true)
                                    } else {
                                        match backend
                                            .as_ref()
                                            .expect("backend must exist while actor is running")
                                            .steer(msg)
                                            .await
                                        {
                                        SteerOutcome::Accepted => {
                                            if let Some(reply) = delivery_ack.take() {
                                                if reply.is_control() { mark_agent_turn_active(&status_handle).await; }
                                                let _ = reply.send(Ok(()));
                                            }
                                            if let Some(review_id) = review_origin {
                                                notify_review_bundle_consumed(
                                                    &review_registry,
                                                    review_id,
                                                    &current_start.agent_id,
                                                )
                                                .await;
                                            }
                                            continue;
                                        }
                                        SteerOutcome::Closed => {
                                            // The closed event stream drives the
                                            // terminal transition; only the
                                            // caller's refusal is owed here.
                                            reject_agent_delivery(
                                                delivery_ack.take(),
                                                DELIVERY_REJECTED_BACKEND_CLOSED,
                                            );
                                            continue;
                                        }
                                        // The turn ended under the steer: the
                                        // idle drain sends it next.
                                        SteerOutcome::NoActiveTurn(payload) => (payload, false),
                                        SteerOutcome::Unsupported(payload) => {
                                            tracing::info!(
                                                backend = ?current_start.backend_kind,
                                                redirect = ?redirect,
                                                "native steering unavailable; interrupting active turn"
                                            );
                                            (payload, true)
                                        },
                                        }
                                    };
                                    if (control_redirect || redirect == RunningTurnRedirect::Interrupt)
                                        && let Some(reply) = delivery_ack.take()
                                    {
                                        let blocked_on_user = pending_tool_response_ids.iter().any(|id| {
                                            open_tool_requests.get(id).is_some_and(|request| {
                                                user_response_blocks_turn(&request.tool_type)
                                            })
                                        });
                                        let interrupt_turn = interrupt_turn || blocked_on_user;
                                        let release = HeldControlRelease::NextTurn { idle_seen: false };
                                        tracing::info!(target: "tyde_project_entry_diagnostic", ?redirect, interrupt_turn,
                                            in_turn, idle_transition_armed, ?release, "actor agent-control redirect decision");
                                        let human = if let Some(human) = reply.human.as_ref() {
                                            let Some(session) = current_session_id.clone() else {
                                                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(DELIVERY_REJECTED_UNRECORDED.into())));
                                                continue;
                                            };
                                            match save_held_replacement(&session_store, &session, human, &payload).await {
                                                Ok(human) => Some(human),
                                                Err(error) => {
                                                    let _ = reply.send(Err(AgentDeliveryFailure::Rejected(format!(
                                                        "The new prompt was not saved, and the running turn was left alone: {error}"
                                                    ))));
                                                    continue;
                                                }
                                            }
                                        } else {
                                            None
                                        };
                                        if interrupt_turn
                                            && !backend
                                                .as_ref()
                                                .expect("backend must exist while actor is running")
                                                .interrupt()
                                                .await
                                        {
                                            if let (Some(human), Some(session)) = (&human, current_session_id.as_ref())
                                                && let Err(error) = remove_saved_replacement(&session_store, session, &human.id).await
                                            {
                                                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(format!(
                                                    "{DELIVERY_REJECTED_INTERRUPT_FAILED}. Tyde could not clear the recovery record: {error}"
                                                ))));
                                                continue;
                                            }
                                            // Checked human delivery has a typed outcome; the tool
                                            // caller still gets the established transcript error.
                                            if human.is_none() {
                                                let payload = AgentErrorPayload {
                                                    agent_id: current_start.agent_id.clone(),
                                                    code: AgentErrorCode::Internal,
                                                    message: "agent backend could not interrupt".to_owned(),
                                                    fatal: false,
                                                };
                                                append_event(
                                                    &canonical_stream,
                                                    &mut event_log,
                                                    &mut subscribers,
                                                    FrameKind::AgentError,
                                                    &payload,
                                                )
                                                .await;
                                            }
                                            reject_agent_delivery(Some(reply), DELIVERY_REJECTED_INTERRUPT_FAILED);
                                            continue;
                                        }
                                        if human.is_some() {
                                            held_controls.push_back(HeldControlDelivery {
                                                payload,
                                                redirect: RunningTurnRedirect::ReplacementOnIdle,
                                                release,
                                                reply: reply.reply,
                                                human,
                                            });
                                            continue;
                                        }
                                        hold_agent_control(
                                            &mut held_controls,
                                            reply,
                                            payload,
                                            redirect,
                                            release,
                                        );
                                        continue;
                                    }
                                    let (payload, interrupt_turn) = if redirect
                                        == RunningTurnRedirect::SwarmWake
                                    {
                                        if let Some(reply) = delivery_ack.take() {
                                            let _ = reply.send(Err(AgentDeliveryFailure::Busy));
                                        }
                                        if !interrupt_turn {
                                            continue;
                                        }
                                        (None, true)
                                    } else {
                                        (Some(payload), interrupt_turn)
                                    };
                                    if let Some(payload) = payload {
                                        let sequence = next_queue_sequence;
                                        next_queue_sequence = next_queue_sequence.saturating_add(1);
                                        let queued = SequencedQueuedMessage {
                                            sequence,
                                            entry: queued_entry_from_send_payload(payload),
                                        };
                                        let id = queued.id.clone();
                                        queue.push_front(queued);
                                        if !(QueueAdmission {
                                            stream: &canonical_stream,
                                            log: &mut event_log,
                                            subscribers: &mut subscribers,
                                            queue: &mut queue,
                                            status: &status_handle,
                                        }).accept(&id, &mut delivery_ack).await {
                                            continue;
                                        }
                                        if let Some(reply) = delivery_ack.take() {
                                            if reply.is_control() && in_turn { mark_agent_turn_active(&status_handle).await; }
                                            let _ = reply.send(Ok(()));
                                        }
                                    }
                                    tracing::info!(target: "tyde_project_entry_diagnostic", interrupt_turn,
                                        "actor redirect backend interrupt decision after receipt");
                                    if interrupt_turn
                                        && !backend
                                            .as_ref()
                                            .expect("backend must exist while actor is running")
                                            .interrupt()
                                            .await
                                    {
                                        let payload = AgentErrorPayload {
                                            agent_id: current_start.agent_id.clone(),
                                            code: AgentErrorCode::Internal,
                                            message: "agent backend could not interrupt"
                                                .to_owned(),
                                            fatal: false,
                                        };
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &payload,
                                        )
                                        .await;
                                    }
                                }
                                AgentInput::EditQueuedMessage(payload) => {
                                    let Some(index) =
                                        queue.iter().position(|entry| entry.id == payload.id)
                                    else {
                                        reject_agent_delivery(delivery_ack.take(), "The queued message is no longer available.");
                                        emit_unknown_queued_message_error(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &current_start.agent_id,
                                            &payload.id,
                                        )
                                        .await;
                                        continue;
                                    };
                                    if matches!(
                                        queue[index].origin.as_ref(),
                                        Some(MessageOrigin::Supervisor | MessageOrigin::LaneKeepWorking)
                                    ) {
                                        reject_agent_delivery(delivery_ack.take(), "This system message cannot be edited.");
                                        emit_uneditable_queued_message_error(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &current_start.agent_id,
                                            &payload.id,
                                        )
                                        .await;
                                        continue;
                                    }
                                    let original = queue[index].entry.clone();
                                    let entry = &mut queue[index];
                                    if entry.message != payload.message
                                        && let Some(MessageOrigin::Review { feedback, .. }) = &mut entry.origin
                                    {
                                        // A free-form edit is no longer the submitted snapshot.
                                        *feedback = None;
                                    }
                                    entry.message = payload.message;
                                    entry.images = payload.images;
                                    if let Err(error) = persist_admitted_queue(&queue, &status_handle).await {
                                        queue[index].entry = original;
                                        reject_agent_delivery(delivery_ack.take(), &error);
                                        continue;
                                    }
                                    publish_queued_messages_snapshot(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &queue,
                                        &status_handle,
                                    )
                                    .await;
                                    if let Some(reply) = delivery_ack.take() {
                                        let _ = reply.send(Ok(()));
                                    }
                                }
                                AgentInput::CancelQueuedMessage(payload) => {
                                    let Some(index) =
                                        queue.iter().position(|entry| entry.id == payload.id)
                                    else {
                                        emit_unknown_queued_message_error(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &current_start.agent_id,
                                            &payload.id,
                                        )
                                        .await;
                                        continue;
                                    };
                                    let removed = queue.remove(index);
                                    assert!(
                                        removed.is_some(),
                                        "queue remove failed for index {index} after position()"
                                    );
                                    update_queued_messages_snapshot(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &queue,
                                        &status_handle,)
                                    .await;
                                }
                                AgentInput::SendQueuedMessageNow(payload) => {
                                    tracing::info!(target: "tyde_project_entry_diagnostic", in_turn,
                                            pending_move = project_moves.scheduled.is_some(), "actor received UI send-now");
                                    let Some(index) =
                                        queue.iter().position(|entry| entry.id == payload.id)
                                    else {
                                        emit_unknown_queued_message_error(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            &current_start.agent_id,
                                            &payload.id,
                                        )
                                        .await;
                                        continue;
                                    };
                                    let queued = queue
                                        .remove(index)
                                        .expect("queue remove failed after position()");
                                    if let Some(review_id) = queued.origin.as_ref().and_then(MessageOrigin::review_id)
                                    {
                                        tracing::info!(
                                            review_id = %review_id,
                                            agent_id = %current_start.agent_id,
                                            session_id = current_session_id
                                                .as_ref()
                                                .map(|id| id.0.as_str())
                                                .unwrap_or("<none>"),
                                            queued_message_id = %queued.id,
                                            queue_len = queue.len(),
                                            message_len = queued.message.len(),
                                            images_count = queued.images.len(),
                                            "moved review-origin bundle to front of queue"
                                        );
                                    }
                                    tracing::debug!(
                                        in_turn,
                                        usage_paused,
                                        queue_len = queue.len(),
                                        "processing queued send-now request"
                                    );
                                    queue.push_front(queued);
                                    update_queued_messages_snapshot(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &queue,
                                        &status_handle,)
                                    .await;

                                    if usage_paused { continue; }
                                    if in_turn || !pending_tool_response_ids.is_empty() {
                                        if status_handle
                                            .admit_dispatch(registry::DispatchClass::Redirect)
                                            .await
                                            != registry::DispatchAdmission::Admitted
                                        {
                                            continue;
                                        }
                                        if !backend
                                            .as_ref()
                                            .expect("backend must exist while actor is running")
                                            .interrupt()
                                            .await
                                        {
                                            let payload = AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message: "agent backend could not interrupt"
                                                    .to_owned(),
                                                fatal: false,
                                            };
                                            append_event(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                FrameKind::AgentError,
                                                &payload,
                                            )
                                            .await;
                                        }
                                        continue;
                                    }
                                    if status_handle
                                        .admit_dispatch(registry::DispatchClass::Turn)
                                        .await
                                        != registry::DispatchAdmission::Admitted
                                    {
                                        continue;
                                    }

                                    tracing::info!(target: "tyde_project_entry_diagnostic", in_turn,
                                            pending_move = project_moves.scheduled.is_some(), "actor UI send-now dispatch admitted");
                                    let queued = queue
                                        .pop_front()
                                        .expect("queue front must exist after push_front");
                                    let review_origin = queued.origin.as_ref().and_then(MessageOrigin::review_id).cloned();
                                    if let Some(review_id) = review_origin.as_ref() {
                                        tracing::info!(
                                            review_id = %review_id,
                                            agent_id = %current_start.agent_id,
                                            session_id = current_session_id
                                                .as_ref()
                                                .map(|id| id.0.as_str())
                                                .unwrap_or("<none>"),
                                            queued_message_id = %queued.id,
                                            queue_len = queue.len(),
                                            message_len = queued.message.len(),
                                            images_count = queued.images.len(),
                                            "dequeued review-origin bundle for immediate send"
                                        );
                                    }
                                    update_queued_messages_snapshot(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &queue,
                                        &status_handle,)
                                    .await;
                                    in_turn = true;
                                    idle_transition_armed = false;
                                    let outcome = backend
                                        .as_ref()
                                        .expect("backend must exist while actor is running")
                                        .submit_with_accounting(AgentInput::SendMessage(
                                            queued.clone().into_send_payload(),
                                        ), &mut event_log.accounting)
                                        .await;
                                    match outcome {
                                        SendOutcome::Busy(_) => {
                                            tracing::info!(
                                                agent_id = %current_start.agent_id,
                                                queued_message_id = %queued.id,
                                                "backend busy with a self-started turn; send-now message requeued at front"
                                            );
                                            queue.push_front(queued);
                                            update_queued_messages_snapshot(
                                                &canonical_stream,
                                                &mut event_log,
                                                &mut subscribers,
                                                &queue,
                                                &status_handle,)
                                            .await;
                                        }
                                        SendOutcome::Closed => {
                                            if let Some(review_id) = review_origin.as_ref() {
                                                tracing::warn!(
                                                    review_id = %review_id,
                                                    agent_id = %current_start.agent_id,
                                                    queued_message_id = %queued.id,
                                                    "failed to send immediate review-origin bundle to backend"
                                                );
                                            }
                                            let payload = AgentErrorPayload {
                                                agent_id: current_start.agent_id.clone(),
                                                code: AgentErrorCode::Internal,
                                                message: "agent backend closed".to_owned(),
                                                fatal: true,
                                            };
                                            terminalize_live_activity(
                                                LiveActivityTerminalContext {
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    open_tool_call_ids: &mut open_tool_call_ids,
                                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                                    active_agent_await_ids: &mut active_agent_await_ids,
                                                },
                                                LiveActivityTerminalStatus::Failed,
                                                &payload.message,
                                            )
                                            .await;
                                            actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                                            enter_terminal_failure(
                                                TerminalFailureContext {
                                                    accepting_input: &accepting_input_task,
                                                    status_handle: &status_handle,
                                                    canonical_stream: &canonical_stream,
                                                    event_log: &mut event_log,
                                                    replay_state: &mut replay_state,
                                                    subscribers: &mut subscribers,
                                                    queue: &mut queue,
                                                    compaction: Some(TerminalCompactionFailureContext {
                                                        flight: &mut context_compaction,
                                                        session_store: &session_store,
                                                        session_id: current_session_id
                                                            .as_ref()
                                                            .expect("live agent must have session_id"),
                                                        start: &current_start,
                                                        activity_stats: &mut activity_stats,
                                                    }),
                                                },
                                                &payload,
                                            )
                                            .await;
                                            park_terminal_agent(
                                                &session_store,
                                                &transcript_store,
                                                current_session_id.as_ref(),
                                                &mut pending_alias,
                                                &mut current_start,
                                                &start_tx,
                                                &mut event_log,
                                                &replay_state,
                                                &mut latest_output,
                                                &mut subscribers,
                                                &mut pending_inputs,
                                                &mut held_controls,
                                                &mut rx,
                                                &status_handle,
                                                &accepted_human_inputs,

            &mut project_moves,)
                                            .await;
                                            return;
                                        }
                                        SendOutcome::Accepted => {
                                            if let Some(review_id) = review_origin.as_ref() {
                                                tracing::info!(
                                                    review_id = %review_id,
                                                    agent_id = %current_start.agent_id,
                                                    queued_message_id = %queued.id,
                                                    "sent immediate review-origin bundle to backend"
                                                );
                                            }
                                            if let Some(review_id) = review_origin {
                                                tracing::debug!(
                                                    review_id = %review_id,
                                                    agent_id = %current_start.agent_id,
                                                    queued_message_id = %queued.id,
                                                    "immediate review-origin bundle sent; notifying consumed"
                                                );
                                                notify_review_bundle_consumed(
                                                    &review_registry,
                                                    review_id,
                                                    &current_start.agent_id,
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                                AgentInput::GoalControl(control) => {
                                    let status = status_handle.snapshot().await;
                                    let supported = status.goal_capabilities.as_ref().is_some_and(|caps| match &control {
                                        protocol::GoalControl::Set { .. } => caps.set,
                                        protocol::GoalControl::Pause => caps.pause,
                                        protocol::GoalControl::Resume => caps.resume,
                                        protocol::GoalControl::Clear => caps.clear,
                                    });
                                    let error = if usage_paused && matches!(control, protocol::GoalControl::Set { .. } | protocol::GoalControl::Resume) {
                                        Some("Usage limit pause blocks starting or resuming a native goal until fresh usage is below the pause threshold".to_owned())
                                    } else if !supported {
                                        Some("This session does not support that native goal control".to_owned())
                                    } else if matches!(control, protocol::GoalControl::Set { .. } | protocol::GoalControl::Resume)
                                        && let Some(error) = restart_barrier_rejection(&status_handle, registry::DispatchClass::Turn).await
                                    {
                                        Some(error)
                                    } else {
                                        match backend.as_ref().expect("running actor has backend").submit_with_accounting(AgentInput::GoalControl(control), &mut event_log.accounting).await {
                                            SendOutcome::Accepted => None,
                                            SendOutcome::Busy(_) => Some("Native goal control could not be delivered while busy".to_owned()),
                                            SendOutcome::Closed => Some("Backend closed before accepting native goal control".to_owned()),
                                        }
                                    };
                                    if let Some(message) = error {
                                        let payload = AgentErrorPayload { agent_id: current_start.agent_id.clone(), code: AgentErrorCode::Unsupported, message, fatal: false };
                                        append_event(&canonical_stream, &mut event_log, &mut subscribers, FrameKind::AgentError, &payload).await;
                                    }
                                }
                                AgentInput::UpdateSessionSettings(update) => {
                                    let Some(session_schema) = session_schema.as_ref() else {
                                        let payload = AgentErrorPayload {
                                            agent_id: current_start.agent_id.clone(),
                                            code: AgentErrorCode::Internal,
                                            message: "session settings schema unavailable".to_owned(),
                                            fatal: false,
                                        };
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &payload,
                                        )
                                        .await;
                                        continue;
                                    };
                                    let mut updated_session_settings =
                                        current_session_settings.clone();
                                    apply_session_settings_update(
                                        &mut updated_session_settings,
                                        &update.values,
                                    );
                                    if let Err(err) = validate_session_settings_values(
                                        session_schema,
                                        &updated_session_settings,
                                    ) {
                                        let payload = AgentErrorPayload {
                                            agent_id: current_start.agent_id.clone(),
                                            code: AgentErrorCode::Internal,
                                            message: err,
                                            fatal: false,
                                        };
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &payload,
                                        )
                                        .await;
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::SessionSettings,
                                            &SessionSettingsPayload {
                                                values: current_session_settings.clone(),
                                                schema: Some(session_schema.clone()),
                                            },
                                        )
                                        .await;
                                        continue;
                                    }
                                    if let Err(err) = validate_runtime_session_settings_update(
                                        current_start.backend_kind,
                                        &current_session_settings,
                                        &update.values,
                                    ) {
                                        let payload = AgentErrorPayload {
                                            agent_id: current_start.agent_id.clone(),
                                            code: AgentErrorCode::Internal,
                                            message: err,
                                            fatal: false,
                                        };
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &payload,
                                        )
                                        .await;
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::SessionSettings,
                                            &SessionSettingsPayload {
                                                values: current_session_settings.clone(),
                                                schema: Some(session_schema.clone()),
                                            },
                                        )
                                        .await;
                                        continue;
                                    }
                                    if let Err(err) = backend
                                        .as_mut()
                                        .expect("backend must exist while actor is running")
                                        .update_session_settings(update.clone())
                                        .await
                                    {
                                        let payload = AgentErrorPayload {
                                            agent_id: current_start.agent_id.clone(),
                                            code: AgentErrorCode::BackendFailed,
                                            message: format!(
                                                "failed to apply session settings: {err}"
                                            ),
                                            fatal: false,
                                        };
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::AgentError,
                                            &payload,
                                        )
                                        .await;
                                        append_event(
                                            &canonical_stream,
                                            &mut event_log,
                                            &mut subscribers,
                                            FrameKind::SessionSettings,
                                            &SessionSettingsPayload {
                                                values: current_session_settings.clone(),
                                                schema: Some(session_schema.clone()),
                                            },
                                        )
                                        .await;
                                        continue;
                                    }
                                    current_session_settings = updated_session_settings;
                                    if let Err(err) = session_store.set_session_settings(
                                            current_session_id
                                                .as_ref()
                                                .expect("live agent must have session_id"),
                                            current_session_settings.clone(),
                                        ).await
                                    {
                                        tracing::error!(
                                            "failed to persist session settings for {}: {}",
                                            current_session_id
                                                .as_ref()
                                                .expect("live agent must have session_id"),
                                            err
                                        );
                                    }
                                    append_event(
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        FrameKind::SessionSettings,
                                        &SessionSettingsPayload {
                                            values: current_session_settings.clone(),
                                            schema: Some(session_schema.clone()),
                                        },
                                    )
                                    .await;
                                }
                            }
                        }
                        AgentCommand::ReadCompactionCapability { reply } => {
                            let capability = backend
                                .as_ref()
                                .expect("backend must exist while actor is running")
                                .compaction_capability();
                            let _ = reply.send(capability);
                        }
                        AgentCommand::ReadRequestedCompactionRoute { trigger, reply } => {
                            let result = match current_session_id.as_ref() {
                                Some(session_id) => {
                                    let capability = backend
                                        .as_ref()
                                        .expect("backend must exist while actor is running")
                                        .compaction_capability();
                                    crate::host::requested_context_compaction_route(
                                        &capability,
                                        trigger,
                                        transcript_is_authoritative(
                                            &transcript_store,
                                            session_id,
                                        )
                                        .await,
                                    )
                                }
                                None => Err(
                                    "agent has no logical session to compact".to_owned(),
                                ),
                            };
                            let _ = reply.send(result);
                        }
                        AgentCommand::RequestContextCompaction {
                            trigger,
                            focus,
                            barrier_timeout,
                            inactivity_gate,
                            reply,
                        } => {
                            let Some(session_id) = current_session_id.as_ref() else {
                                let _ = reply.send(Err(
                                    "agent has no logical session to compact".to_owned(),
                                ));
                                continue;
                            };
                            if matches!(lifecycle, ActorLifecycle::Closing) {
                                let _ = reply.send(Err("agent is closing".to_owned()));
                                continue;
                            }
                            if usage_paused && trigger == CompactionTrigger::SupervisorRequested {
                                let _ = reply.send(Err("usage recovery owns automatic compaction while paused".to_owned()));
                                continue;
                            }
                            if inactivity_gate.is_some() {
                                wait_for_compact_if_inactive_test_gate(
                                    &current_start.agent_id,
                                )
                                .await;
                            }
                            if let Some((
                                expected_activity_counter,
                                expected_supervisor_settings_epoch,
                                supervisor_settings_rx,
                            )) = inactivity_gate
                            {
                                let live_activity_counter =
                                    status_handle.snapshot().await.activity_counter;
                                let live_settings = *supervisor_settings_rx.borrow();
                                if live_activity_counter != expected_activity_counter
                                    || live_settings.epoch
                                        != expected_supervisor_settings_epoch
                                    || in_turn
                                    || !queue.is_empty()
                                {
                                    let _ = reply.send(Err(
                                        "supervisor compaction admission became stale"
                                            .to_owned(),
                                    ));
                                    continue;
                                }
                            }
                            if active_compaction.is_some()
                                || compaction_blocked
                            {
                                let _ = reply.send(Err(
                                    "agent compaction is already in progress".to_owned(),
                                ));
                                continue;
                            }
                            if let Some(existing) = context_compaction.as_ref() {
                                if trigger
                                    == CompactionTrigger::SupervisorRequested
                                {
                                    let _ = reply.send(Ok(
                                        existing.operation_id.clone(),
                                    ));
                                } else {
                                    let _ = reply.send(Err(
                                        "agent compaction is already in progress"
                                            .to_owned(),
                                    ));
                                }
                                continue;
                            }
                            let capability = backend
                                .as_ref()
                                .expect("backend must exist while actor is running")
                                .compaction_capability();
                            let route = match crate::host::requested_context_compaction_route(
                                &capability,
                                trigger,
                                transcript_is_authoritative(
                                    &transcript_store,
                                    session_id,
                                )
                                .await,
                            ) {
                                Ok(route) => route,
                                Err(error) => {
                                    let _ = reply.send(Err(error));
                                    continue;
                                }
                            };
                            let operation_id =
                                CompactionOperationId(Uuid::new_v4().to_string());
                            let session_id_for_read = session_id.clone();
                            let session_snapshot = run_session_store_io(
                                &session_store,
                                move |store| {
                                    Ok(store
                                        .get(&session_id_for_read)
                                        .map(|record| record.active_backend_binding_generation))
                                },
                            )
                            .await;
                            let binding_generation = match session_snapshot {
                                Ok(Some(snapshot)) => snapshot,
                                Ok(None) => {
                                    let _ = reply.send(Err(
                                        "agent session metadata is missing".to_owned(),
                                    ));
                                    continue;
                                }
                                Err(error) => {
                                    let _ = reply.send(Err(format!(
                                        "failed to read agent session metadata: {error}"
                                    )));
                                    continue;
                                }
                            };
                            let transcript_high_water = event_log.len() as u64;
                            let operation = CompactionOperationRecord {
                                operation_id: operation_id.clone(),
                                logical_session_id: session_id.clone(),
                                trigger,
                                state: StoredCompactionState::Deferred,
                                method: None,
                                accepted: false,
                                mutation: CompactionMutation::NotObserved,
                                binding_generation_before: binding_generation,
                                binding_generation_after: None,
                                transcript_high_water,
                                metrics: CompactionMetrics::default(),
                                message: None,
                                started_at_ms: now_ms(),
                                finished_at_ms: None,
                            };
                            let session_id_for_write = session_id.clone();
                            if let Err(error) = run_session_store_io(
                                &session_store,
                                move |store| {
                                    store.put_compaction_operation(
                                        &session_id_for_write,
                                        operation,
                                    )
                                },
                            )
                            .await
                            {
                                let _ = reply.send(Err(format!(
                                    "failed to persist compaction operation: {error}"
                                )));
                                continue;
                            }
                            let queue_watermark = if usage_paused { 0 } else { next_queue_sequence.saturating_sub(1) };
                            context_compaction = Some(CompactionFlight {
                                operation_id: operation_id.clone(),
                                route,
                                trigger,
                                focus,
                                queue_watermark,
                                state: StoredCompactionState::Deferred,
                                binding_generation_before: binding_generation,
                                fallback_transcript_high_water: None,
                                fallback_activity_counter: None,
                                fallback_settings: None,
                                fallback_task: None,
                                retry_armed: false,
                                retry_attempt: 0,
                                method: None,
                                provider_version: capability.provider_version.clone(),
                                terminal_taken: false,
                            });
                            upsert_context_compaction_snapshot(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                session_id,
                                &ContextCompactionNotifyPayload {
                                    operation_id: operation_id.clone(),
                                    agent_id: current_start.agent_id.clone(),
                                    logical_session_id: session_id.clone(),
                                    backend_kind,
                                    trigger,
                                    method: None,
                                    status: ContextCompactionStatus::Deferred {
                                        stage: CompactionStage::WaitingForIdle,
                                    },
                                    provider_version: capability.provider_version,
                                    metrics: CompactionMetrics::default(),
                                    message: None,
                                },
                            )
                            .await;
                            let deadline_operation_id = operation_id.clone();
                            let deadline_tx = actor_tx.clone();
                            crate::backend::subprocess::spawn(async move {
                                tokio::time::sleep(barrier_timeout).await;
                                let _ = deadline_tx.send(
                                    AgentCommand::ContextCompactionBarrierExpired {
                                        operation_id: deadline_operation_id,
                                    },
                                );
                            });
                            let _ = reply.send(Ok(operation_id));
                            try_dispatch_context_compaction(
                                ContextCompactionDispatchContext {
                                    actor_tx: &actor_tx,
                                    backend: backend
                                        .as_ref()
                                        .expect("backend must exist while actor is running")
                                        .as_ref(),
                                    session_store: &session_store,
                                    transcript_store: &transcript_store,
                                    session_id,
                                    start: &current_start,
                                    status_handle: &status_handle,
                                    current_session_settings: &current_session_settings,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    spawn_config: &compaction_spawn_config,
                                    use_mock_backend,
                                    capacity_tx: &compaction_capacity_tx,
                                    backend_storage:
                                        &compaction_backend_storage,
                                    execution_scope: &execution_scope,
                                },
                                &mut context_compaction,
                                ContextCompactionDispatchReadiness {
                                    queue: &queue,
                                    in_turn,
                                    replay_pending: resume_replay_gate_pending,
                                    open_tool_call_ids: &open_tool_call_ids,
                                    pending_tool_response_ids: &pending_tool_response_ids,
                                    background_mutation_active: !replay_state
                                        .active_background_progress
                                        .is_empty(),
                                },
                            )
                            .await;
                        }
                        AgentCommand::ContextCompactionBarrierExpired { operation_id } => {
                            if context_compaction.as_ref().is_some_and(|flight| {
                                flight.operation_id == operation_id
                                    && matches!(
                                        flight.state,
                                        StoredCompactionState::Deferred
                                            | StoredCompactionState::FallbackPreparing
                                            | StoredCompactionState::FallbackCommitPending
                                    )
                            }) {
                                let _ = actor_tx.send(
                                    AgentCommand::ContextCompactionTerminal {
                                        operation_id,
                                        result: Err(
                                            "compaction did not reach a safe point before its barrier deadline"
                                                .to_owned(),
                                        ),
                                    },
                                );
                            }
                        }
                        AgentCommand::RetryContextCompaction { operation_id } => {
                            let Some(active) = context_compaction.as_mut() else {
                                continue;
                            };
                            if active.operation_id != operation_id
                                || active.state != StoredCompactionState::Deferred
                            {
                                continue;
                            }
                            active.retry_armed = false;
                            try_dispatch_context_compaction(
                                ContextCompactionDispatchContext {
                                    actor_tx: &actor_tx,
                                    backend: backend
                                        .as_ref()
                                        .expect("backend must exist while actor is running")
                                        .as_ref(),
                                    session_store: &session_store,
                                    transcript_store: &transcript_store,
                                    session_id: current_session_id
                                        .as_ref()
                                        .expect("live agent must have session_id"),
                                    start: &current_start,
                                    status_handle: &status_handle,
                                    current_session_settings: &current_session_settings,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    spawn_config: &compaction_spawn_config,
                                    use_mock_backend,
                                    capacity_tx: &compaction_capacity_tx,
                                    backend_storage:
                                        &compaction_backend_storage,
                                    execution_scope: &execution_scope,
                                },
                                &mut context_compaction,
                                ContextCompactionDispatchReadiness {
                                    queue: &queue,
                                    in_turn,
                                    replay_pending: resume_replay_gate_pending,
                                    open_tool_call_ids: &open_tool_call_ids,
                                    pending_tool_response_ids: &pending_tool_response_ids,
                                    background_mutation_active: !replay_state
                                        .active_background_progress
                                        .is_empty(),
                                },
                            )
                            .await;
                            if let Some(active) = context_compaction.as_mut().filter(|flight| {
                                flight.operation_id == operation_id
                                    && flight.state == StoredCompactionState::Deferred
                            }) {
                                arm_context_compaction_retry(active, &actor_tx);
                            }
                        }
                        AgentCommand::ContextCompactionFallbackPrepared {
                            operation_id,
                            result,
                        } => {
                            let Some(active) = context_compaction.as_mut() else {
                                if let Ok(prepared) = result {
                                    prepared.binding.backend.shutdown().await;
                                }
                                continue;
                            };
                            if active.operation_id != operation_id
                                || active.state != StoredCompactionState::FallbackPreparing
                            {
                                if let Ok(prepared) = result {
                                    prepared.binding.backend.shutdown().await;
                                }
                                continue;
                            }
                            active.fallback_task.take();
                            let live_activity_counter =
                                status_handle.snapshot().await.activity_counter;
                            let prepared = match result {
                                Ok(prepared) => prepared,
                                Err(error) => {
                                    let _ = actor_tx.send(
                                        AgentCommand::ContextCompactionTerminal {
                                            operation_id,
                                            result: Err(format!(
                                                "inline fallback preparation failed: {error}"
                                            )),
                                        },
                                    );
                                    continue;
                                }
                            };
                            let activity_matches = active
                                .fallback_activity_counter
                                .is_some_and(|counter| counter == live_activity_counter);
                            let transcript_matches = active
                                .fallback_transcript_high_water
                                .is_some_and(|high_water| {
                                    high_water == event_log.len() as u64
                                });
                            let settings_match = active
                                .fallback_settings
                                .as_ref()
                                .is_some_and(|settings| {
                                    settings == &current_session_settings
                                });
                            let revalidation_forced = false;
                            if !activity_matches
                                || !transcript_matches
                                || !settings_match
                                || revalidation_forced
                            {
                                prepared.binding.backend.shutdown().await;
                                let _ = actor_tx.send(
                                    AgentCommand::ContextCompactionTerminal {
                                        operation_id,
                                        result: Err(
                                            "inline fallback commit revalidation rejected changed actor state"
                                                .to_owned(),
                                        ),
                                    },
                                );
                                continue;
                            }
                            active.state = StoredCompactionState::FallbackCommitPending;
                            let session_id = current_session_id
                                .as_ref()
                                .expect("live agent must have session_id");
                            let session_id_for_frontier = session_id.clone();
                            let operation_id_for_frontier = operation_id.clone();
                            if let Err(error) = run_session_store_io(
                                &session_store,
                                move |store| {
                                    let mut record = store
                                        .compaction_operation(
                                            &session_id_for_frontier,
                                            &operation_id_for_frontier,
                                        )
                                        .ok_or_else(|| {
                                            format!(
                                                "missing compaction operation {} before fallback commit",
                                                operation_id_for_frontier.0
                                            )
                                        })?;
                                    record.state =
                                        StoredCompactionState::FallbackCommitPending;
                                    store.put_compaction_operation(
                                        &session_id_for_frontier,
                                        record,
                                    )
                                },
                            )
                            .await
                            {
                                prepared.binding.backend.shutdown().await;
                                let _ = actor_tx.send(
                                    AgentCommand::ContextCompactionTerminal {
                                        operation_id,
                                        result: Err(format!(
                                            "failed to persist fallback commit frontier: {error}"
                                        )),
                                    },
                                );
                                continue;
                            }
                            let crate::backend::PreparedBackendBinding {
                                backend: prepared_handle,
                                events: prepared_events,
                                provider_session_id,
                                ..
                            } = prepared.binding;
                            let prepared_backend =
                                prepared_handle;
                            let expected_generation =
                                active.binding_generation_before;
                            let session_id_for_commit = session_id.clone();
                            let operation_id_for_commit = operation_id.clone();
                            let commit_metrics = prepared.metrics.clone();
                            let provider_session_id_for_commit =
                                provider_session_id.clone();
                            if let Err(error) = run_session_store_io(
                                &session_store,
                                move |store| {
                                    store
                                        .commit_compacted_binding(
                                            &session_id_for_commit,
                                            CommitCompactedBinding {
                                                operation_id: operation_id_for_commit,
                                                expected_generation,
                                                backend_kind,
                                                provider_session_id:
                                                    provider_session_id_for_commit,
                                                metrics: commit_metrics,
                                                message: None,
                                            },
                                        )
                                        .map(|_| ())
                                },
                            )
                            .await
                            {
                                prepared_backend.shutdown()
                                .await;
                                let _ = actor_tx.send(
                                    AgentCommand::ContextCompactionTerminal {
                                        operation_id,
                                        result: Err(format!(
                                            "failed to commit prepared fallback binding: {error}"
                                        )),
                                    },
                                );
                                continue;
                            }
                            let old_backend = backend
                                .replace(crate::backend::handle::ScopedBackendHandle::bind(
                                    prepared_backend,
                                    execution_scope.clone(),
                                ))
                                .expect("live actor must have old backend during fallback");
                            events = prepared_events;
                            let adopted_capability = backend
                                .as_ref()
                                .expect("prepared backend must be adopted")
                                .compaction_capability();
                            upsert_context_compaction_capability(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &ContextCompactionCapabilityPayload {
                                    agent_id: current_start.agent_id.clone(),
                                    logical_session_id: session_id.clone(),
                                    availability:
                                        crate::host::requested_compaction_availability(
                                            &adopted_capability,
                                            &crate::host::CompactionRoutingPolicy::default(),
                                            transcript_is_authoritative(
                                                &transcript_store,
                                                session_id,
                                            )
                                            .await,
                                        ),
                                },
                            )
                            .await;
                            let flight = context_compaction
                                .take()
                                .expect("fallback flight disappeared after durable commit");
                            record_context_compaction_terminal(
                                flight,
                                ContextCompactionTerminalRecord {
                                    accepted: false,
                                    mutation: CompactionMutation::Completed,
                                    method: Some(CompactionMethod::InlineFallback),
                                    metrics: prepared.metrics,
                                    provider_session_id: Some(provider_session_id),
                                    status:
                                        ContextCompactionTimelineStatus::Completed,
                                    message: None,
                                    trusted_post_context_tokens: Some(None),
                                },
                                &session_store,
                                session_id,
                                &current_start,
                                &canonical_stream,
                                &mut event_log,
                                &mut replay_state,
                                &mut subscribers,
                                &mut activity_stats,
                                Some(&mut activity_event_seq),
                            )
                            .await;
                            old_backend.shutdown()
                            .await;
                            let dispatch = release_context_compaction_barrier(
                                backend
                                    .as_ref()
                                    .expect("prepared backend must be adopted"),
                                &mut queue,
                                &mut in_turn,
                                &mut idle_transition_armed,
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &current_start.agent_id,
                                &status_handle,
                                &review_registry,
                                usage_paused || !held_controls.is_empty(),)
                            .await;
                            if dispatch == QueuedMessageDispatchOutcome::Closed {
                                terminalize_closed_queue_dispatch(
                                    QueueDispatchTerminalContext {
                                        accepting_input: &accepting_input_task,
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        queue: &mut queue,
                                        session_store: &session_store,
                                        transcript_store: &transcript_store,
                                        context_compaction: &mut context_compaction,
                                        activity_stats: &mut activity_stats,
                                        current_session_id: current_session_id.as_ref(),
                                        pending_alias: &mut pending_alias,
                                        current_start: &mut current_start,
                                        start_tx: &start_tx,
                                        latest_output: &mut latest_output,
                                        pending_inputs: &mut pending_inputs,
                                        held_controls: &mut held_controls,
                                        rx: &mut rx,
                                project_moves: &mut project_moves,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        active_agent_await_ids: &mut active_agent_await_ids,
                                        accepted_human_inputs: &accepted_human_inputs,
                                    },
                                )
                                .await;
                                return;
                            }
                        }
                        AgentCommand::ContextCompactionTerminal {
                            operation_id,
                            result,
                        } => {
                            let Some(flight) = context_compaction.take() else {
                                continue;
                            };
                            if flight.operation_id != operation_id {
                                context_compaction = Some(flight);
                                continue;
                            }
                            // Taking the flight above is what breaks the
                            // correlation the observation handler relies on, so
                            // name the observation before that matters.
                            if let Ok(result) = result.as_ref()
                                && let Some(observation_id) = result.evidence.observation_id()
                            {
                                correlated_compaction_observations.push_back(observation_id);
                                while correlated_compaction_observations.len() > 8 {
                                    correlated_compaction_observations.pop_front();
                                }
                            }
                            let session_id = current_session_id
                                .as_ref()
                                .expect("live agent must have session_id");
                            let accepted_before_terminal = matches!(
                                flight.state,
                                StoredCompactionState::NativeAccepted
                            ) || flight.terminal_taken;
                            let terminal = match result {
                                Ok(result) => {
                                    if result.operation_id != operation_id {
                                        ContextCompactionTerminalRecord {
                                            accepted: accepted_before_terminal,
                                            mutation: if accepted_before_terminal {
                                                CompactionMutation::MayHaveMutated
                                            } else {
                                                CompactionMutation::NotObserved
                                            },
                                            method: flight.method,
                                            metrics: CompactionMetrics::default(),
                                            provider_session_id: None,
                                            status: ContextCompactionTimelineStatus::Failed,
                                            message: Some(format!(
                                                "backend returned terminal result for operation {}",
                                                result.operation_id.0
                                            )),
                                            trusted_post_context_tokens:
                                                accepted_before_terminal.then_some(None),
                                        }
                                    } else {
                                    let mutation: CompactionMutation =
                                        result.mutation.into();
                                    let mut metrics = result.metrics;
                                    let method = result
                                        .outcome
                                        .as_ref()
                                        .ok()
                                        .map(|success| success.mechanism);
                                    let accepted = matches!(
                                        result.dispatch,
                                        crate::backend::BackendCompactionDispatchState::Accepted
                                            | crate::backend::BackendCompactionDispatchState::MayHaveReachedProvider
                                    );
                                    let (status, message) = match result.outcome {
                                        Ok(_) if mutation == CompactionMutation::Completed => {
                                            (ContextCompactionTimelineStatus::Completed, None)
                                        }
                                        Ok(_) => (
                                            ContextCompactionTimelineStatus::Failed,
                                            Some(
                                                "backend reported success without a confirmed compaction boundary"
                                                    .to_owned(),
                                            ),
                                        ),
                                        Err(failure) => (
                                            ContextCompactionTimelineStatus::Failed,
                                            Some(failure.message),
                                        ),
                                    };
                                    let trusted_post_context_tokens = if matches!(
                                        mutation,
                                        CompactionMutation::Completed
                                            | CompactionMutation::MayHaveMutated
                                    ) {
                                        match result.post_context_tokens {
                                            crate::backend::PostCompactionTokenCount::Trusted(
                                                tokens,
                                            ) => {
                                                metrics.after_tokens.get_or_insert(tokens);
                                                Some(Some(tokens))
                                            }
                                            crate::backend::PostCompactionTokenCount::Unknown => {
                                                metrics.after_tokens = None;
                                                Some(None)
                                            }
                                        }
                                    } else {
                                        None
                                    };
                                    ContextCompactionTerminalRecord {
                                        accepted,
                                        mutation,
                                        method,
                                        metrics,
                                        provider_session_id: result.provider_session_id,
                                        status,
                                        message,
                                        trusted_post_context_tokens,
                                    }
                                    }
                                }
                                Err(error) => ContextCompactionTerminalRecord {
                                    accepted: accepted_before_terminal,
                                    mutation: if accepted_before_terminal {
                                        CompactionMutation::MayHaveMutated
                                    } else {
                                        CompactionMutation::NotObserved
                                    },
                                    method: flight.method,
                                    metrics: CompactionMetrics::default(),
                                    provider_session_id: None,
                                    status: ContextCompactionTimelineStatus::Failed,
                                    message: Some(error),
                                    trusted_post_context_tokens:
                                        accepted_before_terminal.then_some(None),
                                },
                            };
                            record_context_compaction_terminal(
                                flight,
                                terminal,
                                &session_store,
                                session_id,
                                &current_start,
                                &canonical_stream,
                                &mut event_log,
                                &mut replay_state,
                                &mut subscribers,
                                &mut activity_stats,
                                Some(&mut activity_event_seq),
                            )
                            .await;
                            if accepted_before_terminal {
                                in_turn = false;
                                idle_transition_armed = false;
                            }
                            if matches!(lifecycle, ActorLifecycle::Running) {
                                let dispatch = release_context_compaction_barrier(
                                    backend
                                        .as_ref()
                                        .expect("backend must exist while releasing compaction"),
                                    &mut queue,
                                    &mut in_turn,
                                    &mut idle_transition_armed,
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &status_handle,
                                    &review_registry,
                                    usage_paused || !held_controls.is_empty(),)
                                .await;
                                if dispatch == QueuedMessageDispatchOutcome::Closed {
                                    terminalize_closed_queue_dispatch(
                                        QueueDispatchTerminalContext {
                                            accepting_input: &accepting_input_task,
                                            status_handle: &status_handle,
                                            canonical_stream: &canonical_stream,
                                            event_log: &mut event_log,
                                            replay_state: &mut replay_state,
                                            subscribers: &mut subscribers,
                                            queue: &mut queue,
                                            session_store: &session_store,
                                            transcript_store: &transcript_store,
                                            context_compaction: &mut context_compaction,
                                            activity_stats: &mut activity_stats,
                                            current_session_id: current_session_id.as_ref(),
                                            pending_alias: &mut pending_alias,
                                            current_start: &mut current_start,
                                            start_tx: &start_tx,
                                            latest_output: &mut latest_output,
                                            pending_inputs: &mut pending_inputs,
                                            held_controls: &mut held_controls,
                                            rx: &mut rx,
                                project_moves: &mut project_moves,
                                            open_tool_call_ids: &mut open_tool_call_ids,
                                            pending_tool_response_ids:
                                                &mut pending_tool_response_ids,
                                            active_agent_await_ids: &mut active_agent_await_ids,
                                            accepted_human_inputs: &accepted_human_inputs,
                                        },
                                    )
                                    .await;
                                    return;
                                }
                            }
                        }
                        AgentCommand::CompactIfInactive {
                            expected_activity_counter,
                            expected_supervisor_settings_epoch,
                            supervisor_settings_rx,
                            summary_prompt,
                            max_summary_bytes,
                            accepted,
                            reply,
                        } => {
                            wait_for_compact_if_inactive_test_gate(&current_start.agent_id).await;
                            let live_activity_counter =
                                status_handle.snapshot().await.activity_counter;
                            let live_settings = *supervisor_settings_rx.borrow();
                            let reject = if usage_paused {
                                Some("usage recovery owns automatic compaction while paused".to_owned())
                            } else if live_settings.epoch
                                != expected_supervisor_settings_epoch
                            {
                                Some(format!(
                                    "supervisor settings changed before automatic compaction (expected epoch {expected_supervisor_settings_epoch}, current {})",
                                    live_settings.epoch
                                ))
                            } else if live_activity_counter != expected_activity_counter {
                                Some(format!(
                                    "agent activity changed before automatic compaction (expected {expected_activity_counter}, current {live_activity_counter})"
                                ))
                            } else if matches!(lifecycle, ActorLifecycle::Closing) {
                                Some("agent is closing".to_owned())
                            } else if current_start.origin == AgentOrigin::BackendNative {
                                Some("backend-native agents cannot be compacted".to_owned())
                            } else if active_compaction.is_some() || compaction_blocked {
                                Some("agent compaction is already in progress".to_owned())
                            } else if current_session_id.is_none() {
                                Some("agent has no session to compact".to_owned())
                            } else if in_turn {
                                Some("agent is busy".to_owned())
                            } else if !queue.is_empty() {
                                Some("agent has queued work".to_owned())
                            } else {
                                restart_barrier_rejection(
                                    &status_handle,
                                    registry::DispatchClass::Internal,
                                )
                                .await
                            };
                            if let Some(error) = reject {
                                let _ = accepted.send(Err(error.clone()));
                                let _ = reply.send(Err(error));
                                continue;
                            }

                            compaction_blocked = true;
                            in_turn = true;
                            idle_transition_armed = false;
                            active_compaction = Some(ActiveCompaction {
                                reply,
                                summary: String::new(),
                                max_summary_bytes: max_summary_bytes
                                    .clamp(1, MAX_COMPACTION_SUMMARY_BYTES),
                                error: None,
                            });
                            status_handle
                                .update(|s| {
                                    s.is_thinking = true;
                                    s.turn_completed = false;
                                    s.last_error = None;
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                })
                                .await;
                            let _ = accepted.send(Ok(()));
                            let outcome = backend
                                .as_ref()
                                .expect("backend must exist while actor is running")
                                .submit_with_accounting(AgentInput::SendMessage(
                                    internal_compaction_input(summary_prompt),
                                ), &mut event_log.accounting)
                                .await;
                            if !matches!(outcome, SendOutcome::Accepted) {
                                let backend_busy = matches!(outcome, SendOutcome::Busy(_));
                                let error = if backend_busy {
                                    "agent backend rejected the compaction summary because it is busy"
                                        .to_owned()
                                } else {
                                    "agent backend closed before compaction could start".to_owned()
                                };
                                let compaction = active_compaction
                                    .take()
                                    .expect("active compaction disappeared after backend send failed");
                                compaction_blocked = false;
                                // Busy means the backend has a live self-started
                                // turn, so its typing events remain responsible
                                // for the next idle transition.
                                if !backend_busy {
                                    in_turn = false;
                                }
                                idle_transition_armed = false;
                                let last_error = error.clone();
                                status_handle
                                    .update(move |s| {
                                        s.is_thinking = backend_busy;
                                        s.turn_completed = !backend_busy;
                                        s.last_error = Some(last_error);
                                        s.activity_counter = s.activity_counter.saturating_add(1);
                                    })
                                    .await;
                                let _ = compaction.reply.send(Err(error));
                            }
                        }
                        AgentCommand::Compact {
                            summary_prompt,
                            max_summary_bytes,
                            reply,
                        } => {
                            let reject = if matches!(lifecycle, ActorLifecycle::Closing) {
                                Some("agent is closing".to_owned())
                            } else if current_start.origin == AgentOrigin::BackendNative {
                                Some("backend-native agents cannot be compacted".to_owned())
                            } else if active_compaction.is_some() || compaction_blocked {
                                Some("agent compaction is already in progress".to_owned())
                            } else if current_session_id.is_none() {
                                Some("agent has no session to compact".to_owned())
                            } else if in_turn {
                                Some("agent is busy".to_owned())
                            } else if !queue.is_empty() {
                                Some("agent has queued work".to_owned())
                            } else {
                                restart_barrier_rejection(
                                    &status_handle,
                                    registry::DispatchClass::Internal,
                                )
                                .await
                            };
                            if let Some(error) = reject {
                                let _ = reply.send(Err(error));
                                continue;
                            }

                            compaction_blocked = true;
                            in_turn = true;
                            idle_transition_armed = false;
                            active_compaction = Some(ActiveCompaction {
                                reply,
                                summary: String::new(),
                                max_summary_bytes: max_summary_bytes
                                    .clamp(1, MAX_COMPACTION_SUMMARY_BYTES),
                                error: None,
                            });
                            status_handle
                                .update(|s| {
                                    s.is_thinking = true;
                                    s.turn_completed = false;
                                    s.last_error = None;
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                })
                                .await;
                            let outcome = backend
                                .as_ref()
                                .expect("backend must exist while actor is running")
                                .submit_with_accounting(AgentInput::SendMessage(
                                    internal_compaction_input(summary_prompt),
                                ), &mut event_log.accounting)
                                .await;
                            if !matches!(outcome, SendOutcome::Accepted) {
                                // A compaction prompt is not a user message: on a
                                // busy hand-back it is abandoned with an error
                                // reply (mirroring the pre-send busy rejection),
                                // never queued as conversation input.
                                let backend_busy = matches!(outcome, SendOutcome::Busy(_));
                                let error = if backend_busy {
                                    "agent is busy".to_owned()
                                } else {
                                    "agent backend closed".to_owned()
                                };
                                let compaction = active_compaction
                                    .take()
                                    .expect("active compaction disappeared after backend send failed");
                                compaction_blocked = false;
                                // Busy means the backend has a live self-started
                                // turn: stay in_turn (its typing events arm the
                                // idle transition) instead of declaring idle
                                // against a backend known to be working.
                                if !backend_busy {
                                    in_turn = false;
                                }
                                idle_transition_armed = false;
                                let last_error = error.clone();
                                status_handle
                                    .update(move |s| {
                                        s.is_thinking = backend_busy;
                                        s.turn_completed = !backend_busy;
                                        s.last_error = Some(last_error);
                                        s.activity_counter = s.activity_counter.saturating_add(1);
                                    })
                                    .await;
                                let _ = compaction.reply.send(Err(error));
                            }
                        }
                        AgentCommand::ReleaseCompaction { reply } => {
                            if active_compaction.is_none() {
                                compaction_blocked = false;
                                if matches!(lifecycle, ActorLifecycle::Running) {
                                    accepting_input_task.store(true, Ordering::SeqCst);
                                }
                            }
                            let resume_queue = std::mem::take(&mut replacing)
                                && matches!(lifecycle, ActorLifecycle::Running)
                                && pending_tool_response_ids.is_empty();
                            replacement_reply = None;
                            let _ = reply.send(());
                            if resume_queue
                                && let Some(live) = backend.as_ref()
                                && release_context_compaction_barrier(
                                    live,
                                    &mut queue,
                                    &mut in_turn,
                                    &mut idle_transition_armed,
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &status_handle,
                                    &review_registry,
                                    usage_paused || !held_controls.is_empty(),
                                )
                                .await
                                    == QueuedMessageDispatchOutcome::Closed
                            {
                                terminalize_closed_queue_dispatch(
                                    QueueDispatchTerminalContext {
                                        accepting_input: &accepting_input_task,
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        queue: &mut queue,
                                        session_store: &session_store,
                                        transcript_store: &transcript_store,
                                        context_compaction: &mut context_compaction,
                                        activity_stats: &mut activity_stats,
                                        current_session_id: current_session_id.as_ref(),
                                        pending_alias: &mut pending_alias,
                                        current_start: &mut current_start,
                                        start_tx: &start_tx,
                                        latest_output: &mut latest_output,
                                        pending_inputs: &mut pending_inputs,
                                        held_controls: &mut held_controls,
                                        rx: &mut rx,
                                        project_moves: &mut project_moves,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        active_agent_await_ids: &mut active_agent_await_ids,
                                        accepted_human_inputs: &accepted_human_inputs,
                                    },
                                )
                                .await;
                                return;
                            }
                        }
                        AgentCommand::BeginReplacement { reply } => {
                            let reject = if matches!(lifecycle, ActorLifecycle::Closing) {
                                Some("The agent is closing")
                            } else if replacing {
                                Some("This chat is already switching backends")
                            } else if active_compaction.is_some()
                                || compaction_blocked
                                || context_compaction.is_some()
                            {
                                Some("Wait until compaction finishes")
                            } else if project_moves.scheduled.is_some()
                                || project_moves.pending.is_some()
                            {
                                Some("Wait until the agent has moved projects")
                            } else if resume_replay_gate_pending {
                                Some("Wait until the chat has finished loading")
                            } else {
                                None
                            };
                            if let Some(reason) = reject {
                                let _ = reply.send(Err(reason.to_owned()));
                                continue;
                            }
                            let turn_open = in_turn || backend_typing;
                            if turn_open || !pending_tool_response_ids.is_empty() {
                                let interrupted = match backend.as_ref() {
                                    Some(live) => live.interrupt().await,
                                    None => false,
                                };
                                if !interrupted {
                                    let _ = reply.send(Err(
                                        "The running turn could not be stopped".to_owned(),
                                    ));
                                    continue;
                                }
                                if !turn_open {
                                    retire_cancelled_user_interactions(
                                        CancelledUserInteractions {
                                            pending_tool_response_ids: &mut pending_tool_response_ids,
                                            open_tool_call_ids: &mut open_tool_call_ids,
                                            open_tool_requests: &mut open_tool_requests,
                                            completed_tool_call_ids: &mut completed_tool_call_ids,
                                        },
                                        &canonical_stream,
                                        &mut event_log,
                                        &mut subscribers,
                                        &mut replay_state,
                                    )
                                    .await;
                                    status_handle.update(|s| {
                                        s.pending_user_response = None;
                                        s.blocked_on_user_response = false;
                                        s.activity_counter = s.activity_counter.saturating_add(1);
                                    }).await;
                                }
                            }
                            compaction_blocked = true;
                            replacing = true;
                            replacement_reply = Some(reply);
                        }
                        AgentCommand::TakeReplacementQueue { reply } => {
                            replacing = false;
                            let messages = std::mem::take(&mut queue)
                                .into_iter()
                                .map(|queued| queued.entry)
                                .filter(|entry| entry.origin != Some(MessageOrigin::Supervisor))
                                .collect::<Vec<_>>();
                            if !messages.is_empty() {
                                update_queued_messages_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &queue,
                                    &status_handle,
                                )
                                .await;
                            }
                            let _ = reply.send(messages);
                        }
                        AgentCommand::SetParent { parent } => {
                            apply_agent_parent(
                                AgentStartChangeContext {
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    session_store: &session_store,
                                },
                                parent,
                            )
                            .await;
                        }
                            AgentCommand::MoveNativeProject { reply, .. } => { let _ = reply.send(Err("Only a live native relay follows its owner project".to_owned())); }

                            AgentCommand::AwaitToolPublication { tool_id, reply } => { tool_publication.wait(tool_id, reply); }
                            AgentCommand::NativeRegistrationSettled => { project_readiness_epoch = project_readiness_epoch.wrapping_add(1); project_move_waiting_for_backend = false; }
                        AgentCommand::ScheduleProjectMove { movement, reply } => {
                                if !matches!(lifecycle, ActorLifecycle::Running) || project_moves.scheduled.is_some()
                                || compaction_blocked || active_compaction.is_some() || context_compaction.is_some()
                                    || resume_replay_gate_pending {
                                    let _ = reply.send(Err("Finish compaction before entering another project".to_owned()));
                            } else if status_handle.snapshot().await.has_background_work {
                                let _ = reply.send(Err(BACKGROUND_WORK_MOVE_REJECTION.to_owned()));
                            } else {
                                if movement.project_id != current_start.project_id
                                    && has_queued_review(&queue)
                                {
                                    let _ = reply.send(Err("Send or cancel queued review feedback before leaving this project.".to_owned()));
                                    continue;
                                }
                                tracing::info!(in_turn, "Scheduled agent project entry at the next turn boundary");
                                    project_moves.scheduled = Some(movement);
                                project_move_waiting_for_backend = false;
                                let _ = reply.send(Ok(()));
                            }
                        }
                        AgentCommand::DetachProject { project_id, reply } => {
                            let start = detach_agent_project(&project_id, &mut current_start, &start_tx, &mut event_log);
                            let _ = reply.send(start);
                        }
                        AgentCommand::MoveToProject { project_id, destination, roots, reply } => {
                                if actor_native_registrations.load(Ordering::SeqCst) > 0 || !matches!(lifecycle, ActorLifecycle::Running) || in_turn || backend_typing || compaction_blocked || active_compaction.is_some() || context_compaction.is_some() || resume_replay_gate_pending || !queue.is_empty() || !pending_inputs.is_empty() || !pending_tool_response_ids.is_empty() || !open_tool_call_ids.is_empty() || status_handle.snapshot().await.has_background_work {
                                    let _ = reply.send(Err("Wait until the agent has finished its turn, queued messages, and background work before moving it".to_owned()));
                            } else {
                                    let (restart_cancel, restart_cancel_requests) =
                                        watch::channel(BackendRestartCancel::None);
                                    let stage = begin_project_move_stage(AgentProjectMoveRequest {
                                        backend: &mut backend,
                                        events: &mut events,
                                        session_store: &session_store,
                                        session_id: current_session_id.as_ref(),
                                        current_start: &current_start,
                                        native_registrations: &actor_native_registrations,
                                        execution_scope: &execution_scope,
                                        spawn_config: &compaction_spawn_config,
                                        session_settings: &current_session_settings,
                                        use_mock_backend,
                                        project_id: project_id.clone(),
                                        destination,
                                        roots: roots.clone(),
                                        restart_cancel: restart_cancel_requests,
                                        restart_source: &mut project_moves.restart_source,
                                        restart_source_drained: &mut project_moves.restart_source_drained,
                                    });
                                    project_moves.pending = Some(PendingAgentProjectMove {
                                        project_id, roots, stage, origin: ProjectMoveOrigin::Immediate { reply },
                                        readiness_epoch: project_readiness_epoch,
                                        restart_typing_published: false,
                                        restart_cancel,
                                    });
                                    }
                        }
                        AgentCommand::RequestTydePermissions { request, reply } => {
                            if !matches!(lifecycle, ActorLifecycle::Running) {
                                let _ = reply.send(Err("Agent is not running".to_owned()));
                            } else if request.reason.trim().is_empty() || request.reason.len() > 2000 {
                                let _ = reply.send(Err("Provide a reason of 1–2000 bytes".to_owned()));
                            } else if replay_state.pending_permission_request.is_some() {
                                let _ = reply.send(Err("A permission request is already awaiting the user".to_owned()));
                            } else if request.access == current_start.tyde_permissions {
                                let _ = reply.send(Err("The agent already has that permission mode".to_owned()));
                            } else {
                                replay_state.pending_permission_request = Some(PendingPermissionDecision { request, agent_id: current_start.agent_id.clone(), reply });
                                broadcast_permission_request(&status_handle, &mut subscribers, &current_start.agent_id, &replay_state).await;
                                tracing::info!("Agent permission request awaits human decision");
                            }
                        }
                        AgentCommand::DenyTydePermissionRequest { id, cancelled, reply } => {
                            if replay_state.pending_permission_request.as_ref().is_none_or(|pending| pending.request.id != id) {
                                let _ = reply.send(if cancelled { Ok(()) } else { Err("Permission request is no longer pending".to_owned()) });
                            } else {
                                if let Some(pending) = replay_state.pending_permission_request.take() {
                                    broadcast_permission_request(&status_handle, &mut subscribers, &current_start.agent_id, &replay_state).await;
                                    let _ = pending.reply.send(Err(if cancelled { "Permission request cancelled" } else { "The user denied the permission mode change" }.to_owned()));
                                }
                                let _ = reply.send(Ok(()));
                            }
                        }
                        AgentCommand::SetOwner { owner, reply } => {
                            let result = apply_agent_owner(
                                AgentStartChangeContext {
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    session_store: &session_store,
                                },
                                owner,
                            )
                            .await;
                            let _ = reply.send(result);
                        }
                        AgentCommand::SetTydePermissions { access, request_id, reply } => {
                            let result = if !matches!(lifecycle, ActorLifecycle::Running) {
                                Err("Agent is not running".to_owned())
                            } else if request_id.is_some()
                                && request_id != replay_state.pending_permission_request.as_ref().map(|pending| pending.request.id)
                            {
                                Err("Permission request is no longer pending".to_owned())
                            } else {
                                apply_agent_tyde_permissions(AgentStartChangeContext {
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                    session_store: &session_store,
                                }, access).await
                            };
                            if result.is_ok() && let Some(pending) = replay_state.pending_permission_request.take() {
                                broadcast_permission_request(&status_handle, &mut subscribers, &current_start.agent_id, &replay_state).await;
                                let _ = pending.reply.send(Ok(()));
                            }
                            let _ = reply.send(result);
                        }
                        AgentCommand::RecordHandoff { handoff, reply } => {
                            let result = if !matches!(lifecycle, ActorLifecycle::Running) {
                                Err("Handoff source is not running".to_owned())
                            } else if replay_state.journal.is_none() {
                                Err("Handoff source has no transcript journal".to_owned())
                            } else {
                                append_chat_event_with_transcript_metadata(
                                    &canonical_stream, &mut event_log, &mut subscribers,
                                    &mut replay_state, None, &ChatEvent::AgentHandoff(handoff),
                                ).await
                            };
                            let _ = reply.send(result);
                        }
            AgentCommand::SetName {
                            name,
                            persistence,
                            reply,
                        } => {
                            let applied = apply_agent_name_change(
                                AgentNameChangeContext {
                                    session_store: &session_store,
                                    session_id: current_session_id.as_ref(),
                                    pending_alias: &mut pending_alias,
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                },
                                name,
                                persistence,
                            )
                            .await;
                            let _ = reply.send(applied);
                        }
                        AgentCommand::ApplyGeneratedName { result, reply } => {
                            let applied = apply_generated_agent_name(
                                AgentNameChangeContext {
                                    session_store: &session_store,
                                    session_id: current_session_id.as_ref(),
                                    pending_alias: &mut pending_alias,
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                },
                                result,
                            )
                            .await;
                            let _ = reply.send(applied);
                        }
                        AgentCommand::ReadOutput {
                            after_seq,
                            limit,
                            reply,
                        } => {
                            let _ = reply.send(output_events_since(&event_log, after_seq, limit));
                        }
                        AgentCommand::ReadLatestOutput { reply } => {
                            let _ = reply.send(Ok(latest_output.output().clone()));
                        }
                        AgentCommand::FetchSessionHistory {
                            before_seq,
                            limit,
                            reply,
                        } => {
                            let window = if before_seq.is_some() {
                                session_history_window(
                                    &event_log,
                                    before_seq,
                                    limit,
                                    Some(&replay_state),
                                )
                            } else {
                                authoritative_session_history_window(
                                    &transcript_store,
                                    current_session_id
                                        .as_ref()
                                        .expect("live agent must have session_id"),
                                    before_seq,
                                    limit,
                                    None,
                                )
                                .await
                                .unwrap_or_else(|| {
                                    session_history_window(
                                        &event_log,
                                        before_seq,
                                        limit,
                                        Some(&replay_state),
                                    )
                                })
                            };
                            let _ = reply.send(window);
                        }
                        AgentCommand::ReadActivityHistory {
                            after_seq,
                            max_events,
                            max_bytes,
                            reply,
                        } => {
                            let _ = reply.send(activity_history_snapshot(
                                &event_log,
                                Some(&replay_state),
                                after_seq,
                                max_events,
                                max_bytes,
                            ));
                        }
                        AgentCommand::MarkAccountingSessionShared { reply } => {
                            activity_stats.accounting_session_shared = true;
                            event_log.own_usage = Some(activity_stats.usage_snapshot());
                            let _ = reply.send(Ok(()));
                        }
                        AgentCommand::ReadUsageSnapshot { reply } => {
                            reply.send(agent_usage_snapshot_from_tracker(
                                &current_start,
                                &activity_stats,
                                &mut event_log,
                            ));
                        }
                        AgentCommand::CancelBackgroundTask {
                            tool_call_id,
                            reply,
                        } => {
                            let outcome = match backend.as_ref() {
                                Some(backend) => {
                                    backend.cancel_background_task(&tool_call_id).await
                                }
                                // No backend means no process, so nothing can
                                // be running under that card.
                                None => crate::backend::CancelBackgroundTaskOutcome::NotTracked,
                            };
                            if outcome == crate::backend::CancelBackgroundTaskOutcome::NotTracked {
                                close_untracked_background_card(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &mut replay_state,
                                    &mut completed_tool_call_ids,
                                    &mut open_tool_call_ids,
                                    &mut open_tool_requests,
                                    &tool_call_id,
                                )
                                .await;
                            }
                            let _ = reply.send(outcome);
                        }
                        AgentCommand::Interrupt { reply } => {
                            if let Some(index) = held_controls.iter().position(|held| held.human.is_some())
                                && let Some(held) = held_controls.remove(index)
                                && let Some(human) = held.human
                            {
                                let mut reason = "The replacement was not sent because you pressed Stop.".to_owned();
                                if let Some(session) = current_session_id.as_ref()
                                    && let Err(error) = remove_saved_replacement(&session_store, session, &human.id).await
                                {
                                    reason.push_str(&format!(" Tyde could not clear the recovery record: {error}"));
                                }
                                let _ = held.reply.send(Err(AgentDeliveryFailure::Rejected(reason)));
                            }
                            tracing::info!(target: "tyde_project_entry_diagnostic", in_turn,
                                pending_responses = pending_tool_response_ids.len(),
                                    pending_move = project_moves.scheduled.is_some(), "actor received Stop");
                                if project_moves.scheduled.take().is_some() {
                                append_event(&canonical_stream, &mut event_log, &mut subscribers,
                                    FrameKind::AgentError, &AgentErrorPayload {
                                        agent_id: current_start.agent_id.clone(), code: AgentErrorCode::Internal,
                                        message: crate::backend::PROJECT_ENTRY_CANCELLED.to_owned(), fatal: false,
                                    }).await;
                            }
                            // A user stop supersedes the host's offer to
                            // continue the pre-restart turn; left owed, it
                            // would fire at the next idle edge and hold the
                            // user's own next message behind it.
                            if initial_follow_up
                                .as_ref()
                                .is_some_and(|input| input.origin == Some(MessageOrigin::HostRestart))
                            {
                                tracing::info!(
                                    agent_id = %current_start.agent_id,
                                    in_turn,
                                    "user interrupt dropped the owed restart continuation"
                                );
                                initial_follow_up = None;
                                status_handle.abandon_restart_continuation();
                                if !in_turn {
                                    status_handle.persist_recovery(None).await;
                                }
                            }
                            if let Some(pause) = usage_pause.as_mut() {
                                pause.resume_turn = false;
                                let queue_len = queue.len();
                                queue.retain(|entry| entry.origin != Some(MessageOrigin::Supervisor));
                                if queue.len() != queue_len {
                                    update_queued_messages_snapshot(&canonical_stream, &mut event_log, &mut subscribers,
                                        &queue, &status_handle,).await;
                                }
                                if !in_turn || context_compaction.is_some() || active_compaction.is_some() {
                                    let _ = reply.send(InterruptOutcome::Interrupted);
                                    continue;
                                }
                            }
                            tracing::debug!(
                                agent_id = %current_start.agent_id,
                                ?backend_kind,
                                "interrupting active agent"
                            );
                            // A closing agent is still running, and interrupting
                            // it is exactly what ends the turn the close is
                            // waiting on. Reporting `NotRunning` here used to
                            // both misdescribe the state and withhold the one
                            // action that could unwedge it, so `Closing` falls
                            // through to the real interrupt below.
                            if active_compaction.is_some() || (compaction_blocked && !replacing) {
                                let payload =
                                    compaction_input_rejected_payload(&current_start.agent_id);
                                append_event(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    FrameKind::AgentError,
                                    &payload,
                                )
                                .await;
                                let _ = reply.send(InterruptOutcome::Rejected);
                                continue;
                            }
                            if let Some(flight) = context_compaction.as_ref() {
                                if in_turn
                                    || matches!(
                                        flight.state,
                                        StoredCompactionState::NativeAccepted
                                    )
                                {
                                    let _ = backend
                                        .as_ref()
                                        .expect("backend must exist during compaction interrupt")
                                        .interrupt()
                                        .await;
                                }
                                let _ = actor_tx.send(
                                    AgentCommand::ContextCompactionTerminal {
                                        operation_id: flight.operation_id.clone(),
                                        result: Err(
                                            "context compaction interrupted".to_owned(),
                                        ),
                                    },
                                );
                                let _ = reply.send(InterruptOutcome::Interrupted);
                                continue;
                            }
                            let interrupted = backend
                                .as_ref()
                                .expect("backend must exist while actor is running")
                                .interrupt()
                                .await;
                            if !interrupted {
                                let payload = AgentErrorPayload {
                                    agent_id: current_start.agent_id.clone(),
                                    code: AgentErrorCode::Internal,
                                    message: "agent backend does not support interrupt".to_owned(),
                                    fatal: false,
                                };
                                append_event(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    FrameKind::AgentError,
                                    &payload,
                                )
                                .await;
                            }
                            // Between turns nothing but an unanswered async
                            // question keeps the agent waiting, and a backend
                            // with no turn to abort may report nothing, so the
                            // actor retires those cards itself.
                            if interrupted && !in_turn && !pending_tool_response_ids.is_empty() {
                                retire_cancelled_user_interactions(
                                    CancelledUserInteractions {
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        open_tool_requests: &mut open_tool_requests,
                                        completed_tool_call_ids: &mut completed_tool_call_ids,
                                    },
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &mut replay_state,
                                )
                                .await;
                                status_handle.update(|s| {
                                    s.pending_user_response = None;
                                    s.blocked_on_user_response = false;
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            }
                            let outcome = if interrupted {
                                InterruptOutcome::Interrupted
                            } else {
                                InterruptOutcome::Rejected
                            };
                            let _ = reply.send(outcome);
                        }
                        #[cfg(feature = "test-support")]
                        AgentCommand::ReadMockControl { reply } => {
                            let _ =
                                reply.send(backend.as_ref().and_then(|live| live.mock_control()));
                        }
                        #[cfg(feature = "test-support")]
                        AgentCommand::ForceBackendShutdownForConformance { reply } => {
                            let Some(live_backend) = backend.take() else {
                                let _ = reply.send(false);
                                continue;
                            };
                            live_backend.shutdown()
                                .await;
                            terminalize_live_activity(
                                LiveActivityTerminalContext {
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    active_agent_await_ids: &mut active_agent_await_ids,
                                },
                                LiveActivityTerminalStatus::Failed,
                                "backend transport closed",
                            )
                            .await;
                            let _ = reply.send(true);
                            let payload = AgentErrorPayload {
                                agent_id: current_start.agent_id.clone(),
                                code: AgentErrorCode::BackendFailed,
                                message: "agent backend transport closed".to_owned(),
                                fatal: true,
                            };
                            actor_startup_completion.complete(Err(StartupFailure::BackendFailed));
                            enter_terminal_failure(
                                TerminalFailureContext {
                                    accepting_input: &accepting_input_task,
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    queue: &mut queue,
                                    compaction: Some(TerminalCompactionFailureContext {
                                        flight: &mut context_compaction,
                                        session_store: &session_store,
                                        session_id: current_session_id
                                            .as_ref()
                                            .expect("live agent must have session_id"),
                                        start: &current_start,
                                        activity_stats: &mut activity_stats,
                                    }),
                                },
                                &payload,
                            )
                            .await;
                            park_terminal_agent(
                                &session_store,
                                &transcript_store,
                                current_session_id.as_ref(),
                                &mut pending_alias,
                                &mut current_start,
                                &start_tx,
                                &mut event_log,
                                &replay_state,
                                &mut latest_output,
                                &mut subscribers,
                                &mut pending_inputs,
                                &mut held_controls,
                                &mut rx,
                                &status_handle,
                                &accepted_human_inputs,

            &mut project_moves,)
                            .await;
                            return;
                        }
                        AgentCommand::StopForRestart { reply } => {
                            accepting_input_task.store(false, Ordering::SeqCst);
                            reject_held_agent_controls(&mut held_controls, DELIVERY_REJECTED_HOST_STOPPING);
                            status_handle.prepare_restart().await;
                            if let Some(backend) = backend.take() {
                                backend.interrupt().await;
                                backend.shutdown().await;
                            }
                            let mut terminal_context = LiveActivityTerminalContext {
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                open_tool_call_ids: &mut open_tool_call_ids,
                                pending_tool_response_ids: &mut pending_tool_response_ids,
                                active_agent_await_ids: &mut active_agent_await_ids,
                            };
                            expire_pending_user_interactions(&mut terminal_context).await;
                            terminalize_live_activity(
                                terminal_context,
                                LiveActivityTerminalStatus::Stopped,
                                UNKNOWN_TOOL_OUTCOME_MESSAGE,
                            )
                            .await;
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::StopForRestart, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                        AgentCommand::Close { reply } => {
                            accepting_input_task.store(false, Ordering::SeqCst);
                            if matches!(lifecycle, ActorLifecycle::Closing) {
                                let _ = reply.send(());
                                continue;
                            }
                            lifecycle = ActorLifecycle::Closing;
                            close_reply = Some(reply);
                            reject_held_agent_controls(&mut held_controls, DELIVERY_REJECTED_CLOSING);
                            if let Some(flight) = context_compaction.take() {
                                let session_id = current_session_id
                                    .as_ref()
                                    .expect("live agent must have session_id");
                                let accepted = matches!(
                                    flight.state,
                                    StoredCompactionState::NativeAccepted
                                ) || flight.terminal_taken;
                                let mutation = if accepted {
                                    CompactionMutation::MayHaveMutated
                                } else {
                                    CompactionMutation::NotObserved
                                };
                                let message =
                                    "agent closed during context compaction".to_owned();
                                record_context_compaction_terminal(
                                    flight,
                                    ContextCompactionTerminalRecord {
                                        accepted,
                                        mutation,
                                        method: None,
                                        metrics: CompactionMetrics::default(),
                                        provider_session_id: None,
                                        status:
                                            ContextCompactionTimelineStatus::Failed,
                                        message: Some(message),
                                        trusted_post_context_tokens:
                                            accepted.then_some(None),
                                    },
                                    &session_store,
                                    session_id,
                                    &current_start,
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut replay_state,
                                    &mut subscribers,
                                    &mut activity_stats,
                                    Some(&mut activity_event_seq),
                                )
                                .await;
                            }
                            if !queue.is_empty() {
                                queue.clear();
                                update_queued_messages_snapshot(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &queue,
                                    &status_handle,)
                                .await;
                            }
                            let waiting_for_user_response = !pending_tool_response_ids.is_empty();
                            if waiting_for_user_response {
                                pending_tool_response_ids.clear();
                            }
                            if !in_turn || waiting_for_user_response {
                                let reply = close_reply.take();
                                let backend = backend
                                    .take()
                                    .expect("backend must exist while closing a live actor");
                                backend.shutdown().await;
                                terminalize_live_activity(
                                    LiveActivityTerminalContext {
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        active_agent_await_ids: &mut active_agent_await_ids,
                                    },
                                    LiveActivityTerminalStatus::Stopped,
                                    "agent closed",
                                )
                                .await;
                                let close_actor = event_log.accounting_actor;
                                finish_actor_close(&accepting_input_task, &status_handle, reply, ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                                tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                                return;
                            }
                            // Closing a busy agent has to end its turn, not
                            // wait politely for one. A turn can stay open
                            // indefinitely — an orchestrator blocked on
                            // `tyde_await_agents` is the common case — so the
                            // idle transition this close needs may never come
                            // on its own. Interrupt first, then bound the wait.
                            let interrupted = tokio::time::timeout(
                                CLOSE_TURN_GRACE,
                                backend
                                    .as_ref()
                                    .expect("backend must exist while closing a live actor")
                                    .interrupt(),
                            )
                            .await
                            .unwrap_or(false);
                            if !interrupted
                            {
                                tracing::warn!(
                                    agent_id = %current_start.agent_id,
                                    "agent backend does not support interrupt; close will wait for the grace period"
                                );
                            }
                            close_deadline =
                                Some(tokio::time::Instant::now() + CLOSE_TURN_GRACE);
                        }
                        AgentCommand::Attach(attachment) => {
                            tracing::debug!(
                                agent_id = %current_start.agent_id,
                                stream = %attachment.stream.path(),
                                "attaching stream to active agent"
                            );
                            if resume_replay_gate_pending {
                                pending_resume_attaches.push(attachment);
                                continue;
                            }
                            attach_subscriber_with_latest_output(
                                &event_log,
                                &replay_state,
                                latest_output.output(),
                                &status_handle.snapshot().await,
                                latest_slash_commands.as_ref(),
                                &mut subscribers,
                                attachment,
                            );
                        }
                    }
                }
                () = deadline_elapsed(&close_deadline) => {
                    // The interrupt issued when this close began never produced
                    // an idle transition. Waiting longer only preserves an
                    // agent the user can no longer cancel, close, or message,
                    // so tear it down and say plainly that we did.
                    let reply = close_reply.take();
                    tracing::warn!(
                        client_close_requested = reply.is_some(),
                        grace_ms = CLOSE_TURN_GRACE.as_millis(),
                        "Agent shutdown deadline reached; terminating remaining native work"
                    );
                    if let Some(backend) = backend.take() {
                        backend.shutdown().await;
                    }
                    terminalize_live_activity(
                        LiveActivityTerminalContext {
                            status_handle: &status_handle,
                            canonical_stream: &canonical_stream,
                            event_log: &mut event_log,
                            replay_state: &mut replay_state,
                            subscribers: &mut subscribers,
                            open_tool_call_ids: &mut open_tool_call_ids,
                            pending_tool_response_ids: &mut pending_tool_response_ids,
                            active_agent_await_ids: &mut active_agent_await_ids,
                        },
                        LiveActivityTerminalStatus::Stopped,
                        "agent closed",
                    )
                    .await;
                    let close_actor = event_log.accounting_actor;
                    finish_actor_close(&accepting_input_task, &status_handle, reply, ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                    tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                    return;
                }
            }
        }
    };
    tracing::info!(target: "tyde_project_entry_diagnostic",
        actor_future_bytes = std::mem::size_of_val(&actor),
        "heap-owning agent state before process scope and runtime submission"
    );
    let actor = Box::pin(actor);
    let actor_task = crate::backend::subprocess::spawn(async move {
        let mut scoped = Box::pin(actor_processes.scope(actor));
        scoped.as_mut().await;
        tracing::info!(target: "server::agent_close", accounting_actor, runtime = ?tokio::runtime::Handle::current().runtime_flavor(), "actor await returned after body-local cleanup");
        #[cfg(feature = "test-support")]
        if let Some(gate) = actor_close_return_test_gate.get() {
            crate::host::wait_for_spawn_operation_test_gate_inner(gate).await;
        }
        let drop_started = std::time::Instant::now();
        drop(scoped);
        tracing::info!(target: "server::agent_close", accounting_actor, elapsed_ms = drop_started.elapsed().as_millis(), "completed actor future frame dropped");
        termination_guard.returned();
    });

    (
        AgentHandle {
            processes,
            actor_abort: actor_task.abort_handle(),
            diagnostics,
            #[cfg(feature = "test-support")]
            close_return_test_gate,
            actor_status,
            startup_completion,
            initial_usage_generation,
            #[cfg(feature = "test-support")]
            resume_readiness_test_gate,
            tx,
            accepting_input,
            closing,
            final_usage,
            #[cfg(feature = "test-support")]
            pending_usage_reads: watch::channel(0).0,
            close_preparing: Arc::new(AtomicBool::new(false)),
            moving_project: Arc::new(AtomicBool::new(false)),
            native_registration,
            native_publication: None,
            start: start_rx,
            review_recipient,
        },
        session_binding_rx,
    )
}

enum AgentStartupEvent<T> {
    Completed(T),
    Command(Box<Option<AgentCommand>>),
}

async fn wait_for_compact_if_inactive_test_gate(_agent_id: &AgentId) {}

async fn wait_for_context_fallback_test_gate(_session_id: &SessionId) {}

async fn next_agent_startup_event<F>(
    startup: Pin<&mut F>,
    rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    cancellation_supported: bool,
) -> AgentStartupEvent<F::Output>
where
    F: std::future::Future,
{
    tokio::select! {
        biased;
        command = rx.recv(), if cancellation_supported => {
            AgentStartupEvent::Command(Box::new(command))
        },
        result = startup => AgentStartupEvent::Completed(result),
    }
}

pub(crate) struct RelayEventReceivers {
    pub events: mpsc::UnboundedReceiver<ChatEvent>,
    pub model_usage: mpsc::UnboundedReceiver<ModelRequestTokenUsage>,
    pub total_usage: mpsc::UnboundedReceiver<u64>,
    /// True once clients know the child; closes if its publication is abandoned.
    pub published: watch::Receiver<bool>,
}

pub(crate) struct RelayAgentRuntimeResources {
    pub timing: protocol::AgentTimingTrace,
    pub native_registration: NativeRegistrationState,
    pub parent_session_id: SessionId,
    pub session_store: Arc<SessionStoreHandle>,
    pub transcript_store: TranscriptStore,
    pub session_summary_count_tx: HostSessionSummaryCountTx,
    pub response_metrics: crate::response_metrics::ResponseMetrics,
}

async fn native_publication_settled(published: &mut watch::Receiver<bool>) -> bool {
    published.wait_for(|published| *published).await.is_ok()
}

pub(crate) fn spawn_relay_agent_actor(
    agent_id: AgentId,
    start_tx: watch::Sender<AgentStartPayload>,
    input_origin: MessageOrigin,
    receivers: RelayEventReceivers,
    runtime: RelayAgentRuntimeResources,
    session_id: SessionId,
    status_handle: registry::AgentStatusHandle,
) -> AgentHandle {
    let start = start_tx.borrow().clone();
    let RelayEventReceivers {
        mut events,
        mut model_usage,
        mut total_usage,
        mut published,
    } = receivers;
    let native_publication = published.clone();
    let RelayAgentRuntimeResources {
        timing,
        native_registration,
        parent_session_id,
        session_store,
        transcript_store,
        session_summary_count_tx,
        response_metrics,
    } = runtime;
    let (tx, mut rx) = mpsc::unbounded_channel::<AgentCommand>();
    let accepting_input = Arc::new(AtomicBool::new(true));
    let accepting_input_task = Arc::clone(&accepting_input);
    let closing = Arc::new(AtomicBool::new(false));
    let review_recipient = is_review_recipient(start.origin, start.parent_agent_id.as_ref());
    let start_rx = start_tx.subscribe();
    let (final_usage_tx, final_usage) = watch::channel(None);
    let (diagnostics, mut termination_guard) = ActorDiagnostics::new(final_usage.clone());
    let accounting_actor = diagnostics.slot;
    #[cfg(feature = "test-support")]
    let close_return_test_gate = Arc::new(std::sync::OnceLock::new());
    #[cfg(feature = "test-support")]
    let actor_close_return_test_gate = Arc::clone(&close_return_test_gate);
    let live_archive_start = start_rx.clone();

    let processes = crate::backend::subprocess::ProcessOwner::default();
    let actor_processes = processes.clone();
    let actor_status = status_handle.clone();
    let (startup_tx, startup_completion) = watch::channel(None);
    let actor = async move {
        let recovery = status_handle
            .bind_recovery(
                Arc::clone(&session_store),
                session_id.clone(),
                None,
                start.parent_agent_id.clone(),
            )
            .await;
        let canonical_stream = format!("/agent/{}", agent_id);
        let mut event_log = AgentEventLog {
            live_archive_start: Some(live_archive_start),
            message_accounting: crate::backend::token_usage_tracking_mode(start.backend_kind)
                == TokenUsageTrackingMode::Messages,
            final_usage_tx: Some(final_usage_tx),
            accounting_actor,
            timing_context: Some((Arc::clone(&session_store), session_id.clone())),
            parent_session_id: Some(parent_session_id),
            response_sampler: Some(response_metrics.sampler(&start, None)),
            ..Default::default()
        };
        let mut latest_output = AgentControlLatestOutput::default();
        let mut replay_state = AgentReplayState {
            journal: Some(transcript_store.open_session(&session_id)),
            journal_agent_id: Some(agent_id.clone()),
            ..Default::default()
        };
        let mut latest_slash_commands: Option<protocol::SlashCommandCatalog> = None;
        let mut subscribers: Vec<Stream> = Vec::new();
        let mut active_stream_text = String::new();
        let mut activity_stats = AgentActivityStatsTracker::for_backend(start.backend_kind);
        activity_stats.generation = 1;
        event_log.accounting = activity_stats.accounting_snapshot();
        event_log.accounting.pending_submission = true;
        event_log.own_usage = Some(activity_stats.usage_snapshot());
        let mut activity_event_seq = 0_u64;
        let mut tool_publication = ToolPublication::default();
        let mut current_start = start;
        let mut pending_alias = None;
        let mut in_turn = false;
        let mut open_tool_call_ids: HashSet<String> = HashSet::new();
        let mut open_tool_requests = HashMap::new();
        let mut pending_tool_response_ids: HashSet<String> = HashSet::new();
        let mut active_agent_await_ids: HashSet<String> = HashSet::new();
        let mut lifecycle = ActorLifecycle::Running;
        let mut close_reply: Option<oneshot::Sender<()>> = None;
        let mut close_deadline: Option<tokio::time::Instant> = None;
        event_log
            .timing
            .restore(timing, &session_store, &session_id, &status_handle)
            .await;
        // The host creates this record without an owner. Later reassignments
        // reach this actor as commands, so they are always saved after this.
        let saved = match (recovery, current_start.owner.clone()) {
            (Err(error), _) => Err(format!("Cannot bind durable native recovery: {error}")),
            (Ok(_), Some(owner)) => {
                let session_id = session_id.clone();
                run_session_store_io(&session_store, move |store| {
                    store.set_owner(&[session_id], Some(owner))
                })
                .await
                .map_err(|error| format!("Cannot save who owns this sub-agent: {error}"))
            }
            (Ok(_), None) => Ok(()),
        };
        if let Err(message) = saved {
            startup_tx.send_replace(Some(Err(StartupFailure::SessionPersistenceFailed)));
            status_handle
                .update(|status| {
                    status.terminated = true;
                    status.last_error = Some(message.clone());
                })
                .await;
            append_event(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                FrameKind::AgentStart,
                &current_start,
            )
            .await;
            append_event(
                &canonical_stream,
                &mut event_log,
                &mut subscribers,
                FrameKind::AgentError,
                &AgentErrorPayload {
                    agent_id: current_start.agent_id.clone(),
                    code: AgentErrorCode::Internal,
                    fatal: true,
                    message,
                },
            )
            .await;
            park_relay_terminal_agent(
                &session_store,
                &transcript_store,
                &session_id,
                &mut pending_alias,
                &mut current_start,
                &start_tx,
                &mut event_log,
                &replay_state,
                &mut latest_output,
                &mut subscribers,
                &mut rx,
                &accepting_input_task,
                &status_handle,
                &canonical_stream,
            )
            .await;
            return;
        }
        startup_tx.send_replace(Some(Ok(session_id.clone())));
        let mut model_usage_open = true;
        let mut total_usage_open = true;
        let mut publication_pending = true;

        status_handle
            .update(|s| {
                s.started = true;
                s.last_error = None;
                s.activity_counter = s.activity_counter.saturating_add(1);
            })
            .await;
        append_event(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            FrameKind::AgentStart,
            &current_start,
        )
        .await;
        upsert_activity_stats_snapshot(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            &current_start.agent_id,
            &activity_stats,
        )
        .await;
        // A relay accepts no input, so it has no settings schema to edit.
        append_event(
            &canonical_stream,
            &mut event_log,
            &mut subscribers,
            FrameKind::SessionSettings,
            &SessionSettingsPayload {
                values: SessionSettingsValues::default(),
                schema: None,
            },
        )
        .await;

        archive_live_usage(&canonical_stream, &mut event_log, &mut subscribers).await;
        let mut published_activity = status_handle.snapshot().await.activity();
        loop {
            if event_log.accounting_storage_failed {
                tool_publication.close();
                status_handle
                    .update(|status| {
                        status.terminated = true;
                        status.is_thinking = false;
                        status.turn_completed = true;
                        status.activity_counter = status.activity_counter.saturating_add(1);
                    })
                    .await;
                park_relay_terminal_agent(
                    &session_store,
                    &transcript_store,
                    &session_id,
                    &mut pending_alias,
                    &mut current_start,
                    &start_tx,
                    &mut event_log,
                    &replay_state,
                    &mut latest_output,
                    &mut subscribers,
                    &mut rx,
                    &accepting_input_task,
                    &status_handle,
                    &canonical_stream,
                )
                .await;
                return;
            }
            latest_output
                .observe_event_log(&event_log)
                .expect("typed relay replay log must project latest output");
            observe_timing_status(&mut event_log).await;
            publish_activity_change(&status_handle, &mut published_activity, &mut subscribers)
                .await;
            tokio::select! {
                _ = native_publication_settled(&mut published), if publication_pending => publication_pending = false,
                maybe_usage = model_usage.recv(), if model_usage_open && !publication_pending => {
                    let Some(usage) = maybe_usage else {
                        model_usage_open = false;
                        continue;
                    };
                    let source_seq = activity_event_seq;
                    activity_event_seq = activity_event_seq.saturating_add(1);
                    if observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| stats.observe_model_request_token_usage(usage.clone(), source_seq)) {
                        if activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
                            persist_model_request_checkpoint(&session_store, &session_id, usage, &current_start.agent_id, &canonical_stream, &mut event_log, &mut subscribers).await;
                        }
                        status_handle.update(|status| status.activity_counter = status.activity_counter.saturating_add(1)).await;
                        publish_native_accounting(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &current_start.agent_id,
                            &activity_stats,
                        )
                        .await;
                    }
                }
                maybe_total = total_usage.recv(), if total_usage_open && !publication_pending => {
                    let Some(total_tokens) = maybe_total else {
                        total_usage_open = false;
                        continue;
                    };
                    let source_seq = activity_event_seq;
                    activity_event_seq = activity_event_seq.saturating_add(1);
                    if observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| stats.observe_total_only_token_usage(total_tokens, source_seq)) {
                        publish_native_accounting(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &current_start.agent_id,
                            &activity_stats,
                        )
                        .await;
                    }
                }
                maybe_event = events.recv(), if !publication_pending => {
                    let Some(mut event) = maybe_event else {
                        event_log.timing.interrupt();
                        while let Ok(usage) = model_usage.try_recv() {
                            let source_seq = activity_event_seq;
                            activity_event_seq = activity_event_seq.saturating_add(1);
                            if observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| stats.observe_model_request_token_usage(usage.clone(), source_seq)) {
                        if activity_stats.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
                            persist_model_request_checkpoint(&session_store, &session_id, usage, &current_start.agent_id, &canonical_stream, &mut event_log, &mut subscribers).await;
                        }
                        status_handle.update(|status| status.activity_counter = status.activity_counter.saturating_add(1)).await;
                                publish_native_accounting(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &activity_stats,
                                )
                                .await;
                            }
                        }
                        while let Ok(total_tokens) = total_usage.try_recv() {
                            let source_seq = activity_event_seq;
                            activity_event_seq = activity_event_seq.saturating_add(1);
                            if observe_actor_accounting(&mut activity_stats, &mut event_log, |stats| stats.observe_total_only_token_usage(total_tokens, source_seq))
                            {
                                publish_native_accounting(
                                    &canonical_stream,
                                    &mut event_log,
                                    &mut subscribers,
                                    &current_start.agent_id,
                                    &activity_stats,
                                )
                                .await;
                            }
                        }
                        if matches!(lifecycle, ActorLifecycle::Closing) {
                            let reply = close_reply
                                .take()
                                .expect("close requested without pending close reply");
                            terminalize_live_activity(
                                LiveActivityTerminalContext {
                                    status_handle: &status_handle,
                                    canonical_stream: &canonical_stream,
                                    event_log: &mut event_log,
                                    replay_state: &mut replay_state,
                                    subscribers: &mut subscribers,
                                    open_tool_call_ids: &mut open_tool_call_ids,
                                    pending_tool_response_ids: &mut pending_tool_response_ids,
                                    active_agent_await_ids: &mut active_agent_await_ids,
                                },
                                LiveActivityTerminalStatus::Stopped,
                                "agent closed",
                            )
                            .await;
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                        if status_handle.snapshot().await.is_active() {
                            let idle = ChatEvent::TypingStatusChanged(false);
                            append_chat_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                &mut replay_state,
                                &idle,
                            )
                            .await;
                        }
                        accepting_input_task.store(false, Ordering::SeqCst);
                        replay_state.clear_active_stream();
                        status_handle.update(|s| {
                            s.terminated = true;
                            s.is_thinking = false;
                            s.turn_completed = true;
                            s.pending_user_response = None;
                            s.blocked_on_user_response = false;
                            s.activity_counter = s.activity_counter.saturating_add(1);
                        }).await;
                        // The subagent's backend event stream is done, but the
                        // agent handle is still in the registry. Keep serving
                        // Snapshot/ReadOutput/Attach/SetName so host-stream
                        // registration replay (host::register_host_stream) can
                        // find us, until the host explicitly closes the agent.
                        park_relay_terminal_agent(
                            &session_store,
                            &transcript_store,
                            &session_id,
                            &mut pending_alias,
                            &mut current_start,
                            &start_tx,
                            &mut event_log,
                            &replay_state,
                            &mut latest_output,
                            &mut subscribers,
                            &mut rx,
                            &accepting_input_task,
                            &status_handle,
                            &canonical_stream,
                        )
                        .await;
                        return;
                    };

                    project_native_progress_backend(&mut event, current_start.backend_kind);
                    if matches!(event, ChatEvent::TypingStatusChanged(true))
                        && let Some(sampler) = event_log.response_sampler.as_mut()
                    {
                        sampler.set_labels(&current_start, None);
                    }
                    if let ChatEvent::MessageAdded(message) = &mut event
                        && matches!(message.sender, MessageSender::User)
                        && message.origin.is_none()
                    {
                        message.origin = Some(input_origin.clone());
                    }
                    inline_images::snapshot(&mut event, &current_start.workspace_roots).await;
                    snapshot_viewed_image(
                        &mut event,
                        &open_tool_requests,
                        &current_start.workspace_roots,
                    ).await;
                    match &event {
                        ChatEvent::MessageAdded(message) => {
                            if matches!(message.sender, MessageSender::Error) {
                                let msg = message.content.clone();
                                status_handle.update(|s| {
                                    s.last_error = Some(msg);
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            } else {
                                status_handle.update(|s| {
                                    s.activity_counter = s.activity_counter.saturating_add(1);
                                }).await;
                            }
                        }
                        ChatEvent::StreamStart(_) => {
                            active_stream_text.clear();
                            status_handle.update(|s| {
                                s.last_error = None;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::StreamDelta(delta) => active_stream_text.push_str(&delta.text),
                        ChatEvent::StreamEnd(_) => {
                            active_stream_text.clear();
                            status_handle.update(|s| {
                                s.last_error = None;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::TypingStatusChanged(typing) => {
                            let typing = *typing;
                            if typing && !in_turn {
                                mark_agent_turn_active(&status_handle).await;
                            } else if !typing && in_turn && pending_tool_response_ids.is_empty() {
                                status_handle.persist_recovery(None).await;
                            }
                            in_turn = typing;
                            status_handle.update(|s| {
                                s.is_thinking = typing;
                                s.turn_completed = !typing;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::OperationCancelled(_) => {
                            pending_tool_response_ids.clear();
                            status_handle.update(|s| {
                                s.pending_user_response = None;
                                s.blocked_on_user_response = false;
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::ToolRequest(request) => {
                            open_tool_call_ids.insert(request.tool_call_id.clone());
                            open_tool_requests.insert(request.tool_call_id.clone(), request.clone());
                            if matches!(
                                &request.tool_type,
                                protocol::ToolRequestType::TydeAwaitAgents { .. }
                            ) {
                                active_agent_await_ids.insert(request.tool_call_id.clone());
                            }
                            let waiting_for_plan_approval = matches!(
                                &request.tool_type,
                                protocol::ToolRequestType::ExitPlanMode { .. }
                            );
                            if waiting_for_plan_approval {
                                pending_tool_response_ids.insert(request.tool_call_id.clone());
                            }
                            status_handle.update(|s| {
                                if waiting_for_plan_approval {
                                    s.pending_user_response =
                                        Some(registry::PendingUserResponseKind::PlanApproval);
                                    s.blocked_on_user_response = true;
                                }
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        ChatEvent::ToolExecutionCompleted(completion) => {
                            open_tool_call_ids.remove(&completion.tool_call_id);
                            open_tool_requests.remove(&completion.tool_call_id);
                            active_agent_await_ids.remove(&completion.tool_call_id);
                            let completed_pending_response =
                                pending_tool_response_ids.remove(&completion.tool_call_id);
                            status_handle.update(|s| {
                                if completed_pending_response && pending_tool_response_ids.is_empty() {
                                    s.pending_user_response = None;
                                    s.blocked_on_user_response = false;
                                    s.turn_completed = false;
                                    s.is_thinking = true;
                                }
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                        _ => {
                            status_handle.update(|s| {
                                s.activity_counter = s.activity_counter.saturating_add(1);
                            }).await;
                        }
                    }

                    if let Some(update) =
                        apply_runtime_session_updates(&session_store, &session_id, &event).await
                    {
                        let _ = session_summary_count_tx.send(
                            HostSessionSummaryCountEvent::Update(
                                HostSessionSummaryCountUpdate {
                                    agent_id: agent_id.clone(),
                                    payload: update,
                                },
                            ),
                        );
                    }
                    let source_seq = activity_event_seq;
                    activity_event_seq = activity_event_seq.saturating_add(1);
                    if observe_actor_chat(&mut activity_stats, &mut event_log, &mut event, source_seq, &active_stream_text) {
                        upsert_activity_stats_snapshot(
                            &canonical_stream,
                            &mut event_log,
                            &mut subscribers,
                            &current_start.agent_id,
                            &activity_stats,
                        )
                        .await;
                    }
                    remember_slash_commands(&mut latest_slash_commands, &event);
                    append_chat_event(
                        &canonical_stream,
                        &mut event_log,
                        &mut subscribers,
                        &mut replay_state,
                        &event,
                    )
                    .await;

                    tool_publication.observe(&event);
                    if matches!(event, ChatEvent::TypingStatusChanged(false))
                        && matches!(lifecycle, ActorLifecycle::Closing)
                    {
                        let reply = close_reply
                            .take()
                            .expect("close requested without pending close reply");
                        terminalize_live_activity(
                            LiveActivityTerminalContext {
                                status_handle: &status_handle,
                                canonical_stream: &canonical_stream,
                                event_log: &mut event_log,
                                replay_state: &mut replay_state,
                                subscribers: &mut subscribers,
                                open_tool_call_ids: &mut open_tool_call_ids,
                                pending_tool_response_ids: &mut pending_tool_response_ids,
                                active_agent_await_ids: &mut active_agent_await_ids,
                            },
                            LiveActivityTerminalStatus::Stopped,
                            "agent closed",
                        )
                        .await;
                        let close_actor = event_log.accounting_actor;
                        finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                        tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                        return;
                    }
                }
                maybe_command = rx.recv() => {
                    let Some(command) = maybe_command else {
                        return;
                    };
                    match command {
                        AgentCommand::CancelBackgroundTask { reply, .. } => {
                            let _ =
                                reply.send(crate::backend::CancelBackgroundTaskOutcome::NotTracked);
                        }
                        AgentCommand::Compact { reply, .. } => {
                            let _ = reply.send(Err("backend-native agents cannot be compacted".to_owned()));
                        }
                        AgentCommand::CompactIfInactive { accepted, reply, .. } => {
                            let error = "backend-native agents cannot be compacted".to_owned();
                            let _ = accepted.send(Err(error.clone()));
                            let _ = reply.send(Err(error));
                        }
                        AgentCommand::ReadCompactionCapability { reply } => {
                            let _ = reply.send(
                                crate::backend::BackendCompactionCapability::default(),
                            );
                        }
                        AgentCommand::ReadRequestedCompactionRoute { reply, .. } => {
                            let _ = reply.send(Err(
                                "backend-native relay agents cannot be compacted".to_owned(),
                            ));
                        }
                        AgentCommand::RequestContextCompaction { reply, .. } => {
                            let _ = reply.send(Err(
                                "backend-native relay agents cannot be compacted".to_owned(),
                            ));
                        }
                        AgentCommand::ContextCompactionFallbackPrepared { result, .. } => {
                            if let Ok(prepared) = result {
                                prepared.binding.backend.shutdown().await;
                            }
                        }
                        AgentCommand::ContextCompactionTerminal { .. }
                        | AgentCommand::RetryContextCompaction { .. }
                        | AgentCommand::ContextCompactionBarrierExpired { .. } => {}
                        AgentCommand::ReleaseCompaction { reply } => {
                            let _ = reply.send(());
                        }
                        AgentCommand::SendInput(_) => {
                            let payload = relay_input_rejected_payload(&current_start.agent_id);
                            append_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                FrameKind::AgentError,
                                &payload,
                            )
                            .await;
                        }
                        AgentCommand::TychatDeliver { reply, .. } => { let _ = reply.send(Err("Tychat agent is not running".into())); }
            AgentCommand::TychatSettings { reply, .. } => { let _ = reply.send(Err("Tychat agent is not running".into())); }
            AgentCommand::TychatSend { reply, .. } => { let _ = reply.send(Err("Tychat agent is not running".into())); }
            AgentCommand::HumanInputAccepted { id, config, reply } => { let _ = reply.send(Ok(config.human_was_seen(&id))); }
            AgentCommand::DeliverMessage { human, reply, .. } => {
                            if human.is_some() {
                                let payload = relay_input_rejected_payload(&current_start.agent_id);
                                append_event(&canonical_stream, &mut event_log, &mut subscribers, FrameKind::AgentError, &payload).await;
                                let _ = reply.send(Err(AgentDeliveryFailure::Reported(DELIVERY_REJECTED_RELAY.to_owned())));
                                continue;
                            }
                            // A relay mirrors a backend-native child and never
                            // accepts direct input. Answering the caller is the
                            // whole fix: the old path left the target marked
                            // active for a message it would never run.
                            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(DELIVERY_REJECTED_RELAY.to_owned())));
                        }
                        AgentCommand::Interrupt { reply, .. } => {
                            let payload = relay_input_rejected_payload(&current_start.agent_id);
                            append_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                FrameKind::AgentError,
                                &payload,
                            )
                            .await;
                            let _ = reply.send(InterruptOutcome::Rejected);
                        }
                        AgentCommand::MoveNativeProject { project_id, roots, reply } => {
                            let result = session_store.move_to_project(&session_id, project_id.clone(), roots.clone()).await;
                            if result.is_ok() {
                                current_start.project_id = project_id;
                                current_start.workspace_roots = roots;
                                overwrite_agent_start_payload(&mut event_log, &current_start);
                                start_tx.send_replace(current_start.clone());
                                broadcast_live_event(&mut subscribers, FrameKind::AgentProjectChanged, &current_start).await;
                            }
                            let _ = reply.send(result);
                        }

                        AgentCommand::AwaitToolPublication { tool_id, reply } => { tool_publication.wait(tool_id, reply); }
                        AgentCommand::NativeRegistrationSettled => {}
                        AgentCommand::ScheduleProjectMove { reply, .. } => { let _ = reply.send(Err("This agent cannot enter another project in its current state".to_owned())); }
                        AgentCommand::DetachProject { project_id, reply } => {
                            let start = detach_agent_project(&project_id, &mut current_start, &start_tx, &mut event_log);
                            let _ = reply.send(start);
                        }
                        AgentCommand::MoveToProject { reply, .. } => { let _ = reply.send(Err("This agent cannot move in its current state".to_owned())); }
            AgentCommand::RecordHandoff { reply, .. } => {
                let _ = reply.send(Err("Handoff source is not running".to_owned()));
            }
            AgentCommand::BeginReplacement { reply } => {
                let _ = reply.send(Err("A native sub-agent cannot switch backends".to_owned()));
            }
            AgentCommand::TakeReplacementQueue { reply } => {
                let _ = reply.send(Vec::new());
            }
            AgentCommand::SetParent { parent } => {
                apply_agent_parent(
                    AgentStartChangeContext {
                        current_start: &mut current_start,
                        start_tx: &start_tx,
                        event_log: &mut event_log,
                        subscribers: &mut subscribers,
                        session_store: &session_store,
                    },
                    parent,
                )
                .await;
            }
            AgentCommand::SetOwner { owner, reply } => {
                let result = apply_agent_owner(
                    AgentStartChangeContext {
                        current_start: &mut current_start,
                        start_tx: &start_tx,
                        event_log: &mut event_log,
                        subscribers: &mut subscribers,
                        session_store: &session_store,
                    },
                    owner,
                )
                .await;
                let _ = reply.send(result);
            }
            AgentCommand::SetTydePermissions { reply, .. }
            | AgentCommand::RequestTydePermissions { reply, .. }
            | AgentCommand::DenyTydePermissionRequest { reply, .. } => {
                let _ = reply.send(Err("This agent cannot change its Tyde permissions in its current state".to_owned()));
            }
            AgentCommand::SetName {
                            name,
                            persistence,
                            reply,
                        } => {
                            let applied = apply_agent_name_change(
                                AgentNameChangeContext {
                                    session_store: &session_store,
                                    session_id: Some(&session_id),
                                    pending_alias: &mut pending_alias,
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                },
                                name,
                                persistence,
                            )
                            .await;
                            let _ = reply.send(applied);
                        }
                        AgentCommand::ApplyGeneratedName { result, reply } => {
                            let applied = apply_generated_agent_name(
                                AgentNameChangeContext {
                                    session_store: &session_store,
                                    session_id: Some(&session_id),
                                    pending_alias: &mut pending_alias,
                                    current_start: &mut current_start,
                                    start_tx: &start_tx,
                                    event_log: &mut event_log,
                                    subscribers: &mut subscribers,
                                },
                                result,
                            )
                            .await;
                            let _ = reply.send(applied);
                        }
                        AgentCommand::ReadOutput {
                            after_seq,
                            limit,
                            reply,
                        } => {
                            let _ = reply.send(output_events_since(&event_log, after_seq, limit));
                        }
                        AgentCommand::ReadLatestOutput { reply } => {
                            let _ = reply.send(Ok(latest_output.output().clone()));
                        }
                        AgentCommand::FetchSessionHistory {
                            before_seq,
                            limit,
                            reply,
                        } => {
                            let window = if before_seq.is_some() {
                                session_history_window(
                                    &event_log,
                                    before_seq,
                                    limit,
                                    Some(&replay_state),
                                )
                            } else {
                                authoritative_session_history_window(
                                    &transcript_store,
                                    &session_id,
                                    before_seq,
                                    limit,
                                    None,
                                )
                                .await
                                .unwrap_or_else(|| {
                                    session_history_window(
                                        &event_log,
                                        before_seq,
                                        limit,
                                        Some(&replay_state),
                                    )
                                })
                            };
                            let _ = reply.send(window);
                        }
                        AgentCommand::ReadActivityHistory {
                            after_seq,
                            max_events,
                            max_bytes,
                            reply,
                        } => {
                            let _ = reply.send(activity_history_snapshot(
                                &event_log,
                                Some(&replay_state),
                                after_seq,
                                max_events,
                                max_bytes,
                            ));
                        }
                        AgentCommand::MarkAccountingSessionShared { reply } => {
                            activity_stats.accounting_session_shared = true;
                            event_log.own_usage = Some(activity_stats.usage_snapshot());
                            let _ = reply.send(Ok(()));
                        }
                        AgentCommand::ReadUsageSnapshot { reply } => {
                            reply.send(agent_usage_snapshot_from_tracker(
                                &current_start,
                                &activity_stats,
                                &mut event_log,
                            ));
                        }
                        AgentCommand::StopForRestart { reply } => {
                            status_handle.prepare_restart().await;
                            let close_actor = event_log.accounting_actor;
                            finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::StopForRestart, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                            tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                            return;
                        }
                        AgentCommand::Close { reply } => {
                            accepting_input_task.store(false, Ordering::SeqCst);
                            if matches!(lifecycle, ActorLifecycle::Closing) {
                                let _ = reply.send(());
                                continue;
                            }
                            lifecycle = ActorLifecycle::Closing;
                            close_reply = Some(reply);
                            let waiting_for_user_response = !pending_tool_response_ids.is_empty();
                            if waiting_for_user_response {
                                pending_tool_response_ids.clear();
                            }
                            if !in_turn || waiting_for_user_response {
                                let reply = close_reply
                                    .take()
                                    .expect("close requested without pending close reply");
                                terminalize_live_activity(
                                    LiveActivityTerminalContext {
                                        status_handle: &status_handle,
                                        canonical_stream: &canonical_stream,
                                        event_log: &mut event_log,
                                        replay_state: &mut replay_state,
                                        subscribers: &mut subscribers,
                                        open_tool_call_ids: &mut open_tool_call_ids,
                                        pending_tool_response_ids: &mut pending_tool_response_ids,
                                        active_agent_await_ids: &mut active_agent_await_ids,
                                    },
                                    LiveActivityTerminalStatus::Stopped,
                                    "agent closed",
                                )
                                .await;
                                let close_actor = event_log.accounting_actor;
                                finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                                tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                                return;
                            }
                            // A relay mirrors a backend-native child and owns no
                            // backend to interrupt, so the deadline is the only
                            // guarantee it has. Without it a mirrored turn that
                            // never reports idle parks the relay in `Closing`
                            // for good.
                            close_deadline =
                                Some(tokio::time::Instant::now() + CLOSE_TURN_GRACE);
                        }
                        // Relay agents mirror a backend-native child and own
                        // no backend, mock or otherwise.
                        #[cfg(feature = "test-support")]
                        AgentCommand::ReadMockControl { reply } => {
                            let _ = reply.send(None);
                        }
                        #[cfg(feature = "test-support")]
                        AgentCommand::ForceBackendShutdownForConformance { reply } => {
                            accepting_input_task.store(false, Ordering::SeqCst);
                            status_handle
                                .update(|status| {
                                    status.terminated = true;
                                    status.is_thinking = false;
                                    status.turn_completed = true;
                                    status.pending_user_response = None;
                                    status.blocked_on_user_response = false;
                                    status.last_error = Some(
                                        "backend-native child transport closed".to_owned(),
                                    );
                                    status.activity_counter =
                                        status.activity_counter.saturating_add(1);
                                })
                                .await;
                            let payload = AgentErrorPayload {
                                agent_id: current_start.agent_id.clone(),
                                code: AgentErrorCode::BackendFailed,
                                message: "backend-native child transport closed".to_owned(),
                                fatal: true,
                            };
                            append_event(
                                &canonical_stream,
                                &mut event_log,
                                &mut subscribers,
                                FrameKind::AgentError,
                                &payload,
                            )
                            .await;
                            let _ = reply.send(true);
                            return;
                        }
                        AgentCommand::Attach(attachment) => {
                            attach_subscriber_with_latest_output(
                                &event_log,
                                &replay_state,
                                latest_output.output(),
                                &status_handle.snapshot().await,
                                latest_slash_commands.as_ref(),
                                &mut subscribers,
                                attachment,
                            );
                        }
                    }
                }
                () = deadline_elapsed(&close_deadline) => {
                    // The mirrored turn never reported idle. Holding the relay
                    // open only preserves a row the user cannot dismiss.
                    let reply = close_reply
                        .take()
                        .expect("close deadline armed without pending close reply");
                    tracing::warn!(
                        agent_id = %current_start.agent_id,
                        grace_ms = CLOSE_TURN_GRACE.as_millis(),
                        "relay turn did not settle after close; forcing shutdown"
                    );
                    terminalize_live_activity(
                        LiveActivityTerminalContext {
                            status_handle: &status_handle,
                            canonical_stream: &canonical_stream,
                            event_log: &mut event_log,
                            replay_state: &mut replay_state,
                            subscribers: &mut subscribers,
                            open_tool_call_ids: &mut open_tool_call_ids,
                            pending_tool_response_ids: &mut pending_tool_response_ids,
                            active_agent_await_ids: &mut active_agent_await_ids,
                        },
                        LiveActivityTerminalStatus::Stopped,
                        "agent closed",
                    )
                    .await;
                    let close_actor = event_log.accounting_actor;
                    finish_actor_close(&accepting_input_task, &status_handle, Some(reply), ActorFinish::Close, ActorUsageFinalization { start: &current_start, event_log: &mut event_log }).await;
                    tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                    return;
                }
            }
        }
    };
    tracing::debug!(
        actor_future_bytes = std::mem::size_of_val(&actor),
        "heap-owning native relay state before process scope and runtime submission"
    );
    let actor = Box::pin(actor);
    let actor_task = crate::backend::subprocess::spawn(async move {
        let mut scoped = Box::pin(actor_processes.scope(actor));
        scoped.as_mut().await;
        tracing::info!(target: "server::agent_close", accounting_actor, runtime = ?tokio::runtime::Handle::current().runtime_flavor(), "actor await returned after body-local cleanup");
        #[cfg(feature = "test-support")]
        if let Some(gate) = actor_close_return_test_gate.get() {
            crate::host::wait_for_spawn_operation_test_gate_inner(gate).await;
        }
        let drop_started = std::time::Instant::now();
        drop(scoped);
        tracing::info!(target: "server::agent_close", accounting_actor, elapsed_ms = drop_started.elapsed().as_millis(), "completed actor future frame dropped");
        termination_guard.returned();
    });

    AgentHandle {
        processes,
        actor_abort: actor_task.abort_handle(),
        diagnostics,
        #[cfg(feature = "test-support")]
        close_return_test_gate,
        actor_status,
        startup_completion,
        initial_usage_generation: 1,
        #[cfg(feature = "test-support")]
        resume_readiness_test_gate: None,
        tx,
        accepting_input,
        closing,
        final_usage,
        #[cfg(feature = "test-support")]
        pending_usage_reads: watch::channel(0).0,
        close_preparing: Arc::new(AtomicBool::new(false)),
        moving_project: Arc::new(AtomicBool::new(false)),
        native_registration,
        native_publication: Some(native_publication),
        start: start_rx,
        review_recipient,
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is before UNIX_EPOCH")
        .as_millis() as u64
}

async fn save_held_replacement(
    store: &Arc<SessionStoreHandle>,
    session: &SessionId,
    human: &HumanAcknowledgement<'_>,
    payload: &SendMessagePayload,
) -> Result<HumanDelivery, String> {
    let session = session.clone();
    let id = human.input.id.clone();
    let saved = payload.clone();
    run_session_store_io(store, move |store| {
        store.update_replacement(&session, |records| {
            records.insert(id, crate::store::session::StoredReplacement::Held(saved));
            Ok(((), true))
        })
    })
    .await?;
    Ok(HumanDelivery {
        id: human.input.id.clone(),
        action: protocol::HumanInputAction::InterruptAndSend,
        config: human.config.clone(),
    })
}

async fn remove_saved_replacement(
    store: &Arc<SessionStoreHandle>,
    session: &SessionId,
    id: &protocol::HumanInputId,
) -> Result<(), String> {
    let session = session.clone();
    let id = id.clone();
    run_session_store_io(store, move |store| {
        store.update_replacement(&session, |records| Ok(((), records.remove(&id).is_some())))
    })
    .await
}

async fn settle_sent_replacement(
    mut ack: DeliveryAcknowledgement<'_>,
    store: &Arc<SessionStoreHandle>,
    session: SessionId,
    id: protocol::HumanInputId,
) {
    let Some(human) = ack.human.take() else {
        let _ = ack.send(Err(AgentDeliveryFailure::AcceptedWithWarning(
            "The backend received the replacement, but Tyde could not record its input identity. Do not resend.".into(),
        )));
        return;
    };
    human.accepted.insert(id.clone(), human.input.clone());
    // The learning journal already durably deduplicates accepted human inputs.
    // Keep only the write-ahead record until that journal has committed.
    let result = match human.config.human(human.input).await {
        Ok(_) => remove_saved_replacement(store, &session, &id).await,
        Err(error) => {
            let written = run_session_store_io(store, move |store| {
                store.update_replacement(&session, |records| {
                    records.insert(id, crate::store::session::StoredReplacement::Sent);
                    Ok(((), true))
                })
            })
            .await;
            Err(match written {
                Ok(()) => format!("Learning journal failed: {error}"),
                Err(write_error) => format!(
                    "Learning journal failed: {error}. Recovery write failed: {write_error}"
                ),
            })
        }
    };
    let _ = ack.send(result.map_err(|error| {
        AgentDeliveryFailure::AcceptedWithWarning(format!(
            "The backend received the replacement. Do not resend. {error}"
        ))
    }));
}

async fn run_session_store_io<T, F>(
    session_store: &Arc<SessionStoreHandle>,
    operation: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&SessionStore) -> Result<T, String> + Send + 'static,
{
    session_store.call(operation).await
}

async fn transcript_is_authoritative(store: &TranscriptStore, session_id: &SessionId) -> bool {
    if !store.actor_io_enabled() {
        return false;
    }
    let session_id = session_id.clone();
    let store = store.clone();
    tokio::task::spawn_blocking(move || store.is_authoritative(&session_id))
        .await
        .unwrap_or(false)
}

/// Renders a stall window the way a person would read it: whole minutes when
/// the configured value is whole minutes, seconds otherwise.
fn stall_timeout_label(seconds: u32) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        let minutes = seconds / 60;
        if minutes == 1 {
            return "1 minute".to_owned();
        }
        return format!("{minutes} minutes");
    }
    if seconds == 1 {
        return "1 second".to_owned();
    }
    format!("{seconds} seconds")
}

fn usage_limit_notice(content: String) -> ChatEvent {
    ChatEvent::MessageAdded(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender: MessageSender::System,
        content,
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

fn usage_limit_report(
    signal: &crate::host::UsageLimitSignal,
    backend_kind: BackendKind,
) -> Option<&protocol::CapacityReport> {
    signal.snapshots.iter().find_map(|snapshot| {
        if snapshot.backend_kind != backend_kind
            || now_ms().saturating_sub(snapshot.retrieved_at_ms) > 120_000
        {
            return None;
        }
        match &snapshot.state {
            protocol::BackendCapacityState::Known { report }
                if report.observed_at_ms.is_none_or(|observed_at_ms| {
                    now_ms().saturating_sub(observed_at_ms) <= 120_000
                }) =>
            {
                Some(report)
            }
            _ => None,
        }
    })
}

fn usage_limit_used(bucket: &protocol::CapacityBucket) -> Option<u8> {
    match bucket.measure {
        protocol::CapacityMeasure::UsedPercent { used_percent, .. }
        | protocol::CapacityMeasure::CreditUsage { used_percent, .. } => Some(used_percent),
        _ => None,
    }
}

#[derive(Default)]
struct UsageLimitPause {
    held_buckets: Vec<protocol::CapacityBucket>,
    resume_turn: bool,
    compaction_attempts: u8,
    compaction_needed: bool,
    compaction_retry_after_ms: Option<u64>,
    phase: protocol::UsageLimitPausePhase,
    compaction_reply: Option<oneshot::Receiver<Result<CompactionOperationId, String>>>,
    compaction_operation: Option<CompactionOperationId>,
    compaction_failed: bool,
}

impl UsageLimitPause {
    fn record_compaction_failure(&mut self, message: &str, mutation: CompactionMutation) {
        let message = message.to_ascii_lowercase();
        // Compaction notifications carry provider error text, not a typed quota error.
        let quota_rejected = [
            "session limit",
            "usage limit",
            "weekly limit",
            "rate limit",
            "rate_limit",
            "quota exceeded",
            "quota exhausted",
            "insufficient quota",
        ]
        .iter()
        .any(|pattern| message.contains(pattern));
        if quota_rejected
            && mutation == CompactionMutation::NotObserved
            && self.compaction_attempts < 2
        {
            self.compaction_retry_after_ms = Some(now_ms());
        } else {
            self.compaction_retry_after_ms = None;
            self.compaction_failed = true;
        }
    }

    fn compaction_failure_notice(&self, error: &str) -> String {
        if self.compaction_retry_after_ms.is_some() {
            format!(
                "Compaction deferred until quota recovers: {error}. One retry is allowed after a newer low-usage report."
            )
        } else {
            format!(
                "Usage limit compaction failed: {error}. Automatic continuation is held; disable usage management to release it."
            )
        }
    }
}

fn supervisor_stall_interrupt_notice_event(stall_timeout_seconds: u32) -> ChatEvent {
    ChatEvent::MessageAdded(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender: MessageSender::Warning,
        content: format!(
            "{} {}. The supervisor is deciding how to make progress.",
            protocol::SUPERVISOR_STALL_INTERRUPT_NOTICE_PREFIX,
            stall_timeout_label(stall_timeout_seconds)
        ),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

fn supervisor_failure_warning_event(attempts_started: u8) -> ChatEvent {
    let attempt_label = if attempts_started == 1 {
        "attempt"
    } else {
        "attempts"
    };
    ChatEvent::MessageAdded(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender: MessageSender::Warning,
        content: format!(
            "Supervisor could not verify whether this task was complete after {attempts_started} {attempt_label} and has stopped retrying. Send a follow-up message if you want the agent to continue."
        ),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

#[derive(Default)]
struct LaneWakeBackoff {
    turn_had_error: bool,
    delay: Duration,
    deadline: Option<tokio::time::Instant>,
}

impl LaneWakeBackoff {
    fn finish_turn(&mut self) {
        if !std::mem::take(&mut self.turn_had_error) {
            *self = Self::default();
            return;
        }
        self.delay = (self.delay * 2).clamp(Duration::from_secs(1), Duration::from_secs(60));
        self.deadline = Some(tokio::time::Instant::now() + self.delay);
        tracing::info!(
            delay_seconds = self.delay.as_secs(),
            "deferring automatic lane wake after turn error"
        );
    }
}

async fn deadline_elapsed(deadline: &Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(*deadline).await,
        None => std::future::pending().await,
    }
}

/// Why an actor is finishing. A restart stop keeps the recovery state the
/// stop recorded so the next launch continues the agent; an explicit close
/// withdraws it, even while the host is restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActorFinish {
    Close,
    StopForRestart,
}

struct ActorUsageFinalization<'a> {
    start: &'a AgentStartPayload,
    event_log: &'a mut AgentEventLog,
}

fn publish_final_usage(
    start: &AgentStartPayload,
    event_log: &mut AgentEventLog,
) -> AgentUsageSnapshot {
    event_log.timing.interrupt();
    event_log.timing.stop();
    let mut snapshot = agent_usage_snapshot_from_log(start, event_log);
    snapshot.observation = protocol::TaskUsageObservation::Closed;
    if let Some(publisher) = &event_log.final_usage_tx {
        publisher.send_replace(Some(snapshot.clone()));
        tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = event_log.accounting_actor,
            phase = ?AccountingDiagnosticPhase::CheckpointPublished);
    }
    snapshot
}

async fn finish_actor_close(
    accepting_input: &Arc<AtomicBool>,
    status_handle: &registry::AgentStatusHandle,
    reply: Option<oneshot::Sender<()>>,
    finish: ActorFinish,
    usage: ActorUsageFinalization<'_>,
) {
    let phase_started = std::time::Instant::now();
    tracing::info!(target: "server::agent_close", accounting_actor = usage.event_log.accounting_actor, log_records = usage.event_log.len(), runtime = ?tokio::runtime::Handle::current().runtime_flavor(), "finalization entered");
    // A clean stop is durable before close, so a later reopen reports the
    // gap as not running rather than unobserved.
    if let Some((store, session)) = usage.event_log.timing_context.clone() {
        usage.event_log.timing.interrupt();
        usage.event_log.timing.stop();
        usage.event_log.timing.persist(&store, &session).await;
    }
    tracing::info!(target: "server::agent_close", accounting_actor = usage.event_log.accounting_actor, elapsed_ms = phase_started.elapsed().as_millis(), "timing persisted");
    publish_final_usage(usage.start, usage.event_log);
    accepting_input.store(false, Ordering::SeqCst);
    match finish {
        // A closed agent is never continued, whatever turn it was in.
        ActorFinish::Close => status_handle.withdraw_recovery().await,
        ActorFinish::StopForRestart => {}
    }
    tracing::info!(target: "server::agent_close", accounting_actor = usage.event_log.accounting_actor, elapsed_ms = phase_started.elapsed().as_millis(), "recovery withdrawn");
    status_handle
        .update(|s| {
            s.terminated = true;
            s.is_thinking = false;
            s.turn_completed = true;
            s.pending_user_response = None;
            s.blocked_on_user_response = false;
            s.activity_counter = s.activity_counter.saturating_add(1);
        })
        .await;
    tracing::info!(target: "server::agent_close", accounting_actor = usage.event_log.accounting_actor, elapsed_ms = phase_started.elapsed().as_millis(), "status terminated");
    if let Some(reply) = reply {
        let acknowledged = reply.send(()).is_ok();
        tracing::info!(target: "server::agent_close", accounting_actor = usage.event_log.accounting_actor, elapsed_ms = phase_started.elapsed().as_millis(), acknowledged, runtime = ?tokio::runtime::Handle::current().runtime_flavor(), "actor close reply sent");
    }
}

#[derive(Debug)]
pub(crate) enum AgentDeliveryFailure {
    Busy,
    Rejected(String),
    Reported(String),
    AcceptedWithWarning(String),
    Unconfirmed(String),
}

impl std::fmt::Display for AgentDeliveryFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("Swarm delivery deferred: member is busy"),
            Self::Rejected(message)
            | Self::Reported(message)
            | Self::AcceptedWithWarning(message)
            | Self::Unconfirmed(message) => formatter.write_str(message),
        }
    }
}

pub(crate) struct AgentDeliveryReceipt(oneshot::Receiver<Result<(), AgentDeliveryFailure>>);

impl AgentDeliveryReceipt {
    pub(crate) async fn wait(self) -> Result<(), AgentDeliveryFailure> {
        self.0.await.unwrap_or_else(|_| {
            Err(AgentDeliveryFailure::Unconfirmed(
                DELIVERY_NOT_ACKNOWLEDGED.to_owned(),
            ))
        })
    }
}

fn nonhuman_input_sender(origin: Option<&MessageOrigin>) -> Option<MessageSender> {
    match origin {
        Some(MessageOrigin::Agent { name, .. }) => Some(MessageSender::Agent {
            agent: name.clone(),
        }),
        Some(
            MessageOrigin::AgentControl
            | MessageOrigin::System
            | MessageOrigin::Review { .. }
            | MessageOrigin::Supervisor
            | MessageOrigin::LaneKeepWorking
            | MessageOrigin::HostRestart,
        ) => Some(MessageSender::System),
        Some(MessageOrigin::User | MessageOrigin::Tychat { .. }) | None => None,
    }
}

fn project_input_sender(event: &mut ChatEvent) {
    if let ChatEvent::MessageAdded(message) = event
        && matches!(message.sender, MessageSender::User)
        && let Some(sender) = nonhuman_input_sender(message.origin.as_ref())
    {
        message.sender = sender;
    }
}

async fn broadcast_permission_request(
    status_handle: &registry::AgentStatusHandle,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    replay_state: &AgentReplayState,
) {
    let awaiting = replay_state.pending_permission_request.is_some();
    status_handle
        .update(|status| status.awaiting_permission_decision = awaiting)
        .await;
    broadcast_live_event(
        subscribers,
        FrameKind::AgentTydePermissionRequestChanged,
        &protocol::AgentTydePermissionRequestChangedPayload {
            agent_id: agent_id.clone(),
            request: replay_state
                .pending_permission_request
                .as_ref()
                .map(|pending| pending.request.clone()),
        },
    )
    .await;
}

struct AgentStartChangeContext<'a> {
    current_start: &'a mut AgentStartPayload,
    start_tx: &'a watch::Sender<AgentStartPayload>,
    event_log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
    session_store: &'a Arc<SessionStoreHandle>,
}

async fn apply_agent_tyde_permissions(
    context: AgentStartChangeContext<'_>,
    access: protocol::AgentTydePermissions,
) -> Result<(), String> {
    if context.current_start.tyde_permissions == access {
        return Ok(());
    }
    let session_id = context
        .current_start
        .session_id
        .clone()
        .ok_or_else(|| "Agent has no saved session for Tyde permissions".to_owned())?;
    run_session_store_io(context.session_store, move |store| {
        store.update(&session_id, |record| record.tyde_permissions = access)
    })
    .await?;
    context.current_start.tyde_permissions = access;
    overwrite_agent_start_payload(context.event_log, context.current_start);
    context.start_tx.send_replace(context.current_start.clone());
    broadcast_live_event(
        context.subscribers,
        FrameKind::AgentTydePermissionsChanged,
        &protocol::AgentTydePermissionsChangedPayload {
            agent_id: context.current_start.agent_id.clone(),
            access,
        },
    )
    .await;
    tracing::info!(
        ?access,
        "Agent Tyde permissions changed without injecting input"
    );
    Ok(())
}

/// Moves this chat to another person. Unlike a permission change it is valid in
/// every actor state, including after a failed start with nothing saved.
async fn apply_agent_owner(
    context: AgentStartChangeContext<'_>,
    owner: Option<protocol::ProfileId>,
) -> Result<(), String> {
    if context.current_start.owner == owner {
        return Ok(());
    }
    if let Some(session_id) = context.current_start.session_id.clone() {
        let owner = owner.clone();
        run_session_store_io(context.session_store, move |store| {
            store.set_owner(&[session_id], owner)
        })
        .await?;
    }
    context.current_start.owner = owner.clone();
    overwrite_agent_start_payload(context.event_log, context.current_start);
    context.start_tx.send_replace(context.current_start.clone());
    broadcast_live_event(
        context.subscribers,
        FrameKind::AgentOwnerChanged,
        &protocol::AgentOwnerChangedPayload {
            agent_id: context.current_start.agent_id.clone(),
            owner,
        },
    )
    .await;
    Ok(())
}

/// Moves this agent under the replacement of its former parent, which is
/// already in charge, so a failed save is reported rather than undone.
async fn apply_agent_parent(context: AgentStartChangeContext<'_>, parent: AgentParent) {
    let agent_id = context.current_start.agent_id.clone();
    let saved = match context.current_start.session_id.clone() {
        Some(session_id) => {
            let agent_id = agent_id.clone();
            let parent = parent.clone();
            run_session_store_io(context.session_store, move |store| {
                store.set_parent(&session_id, &agent_id, parent.agent_id, parent.session_id)
            })
            .await
        }
        None => Ok(()),
    };
    context.event_log.parent_session_id = Some(parent.session_id);
    context.current_start.parent_agent_id = Some(parent.agent_id.clone());
    overwrite_agent_start_payload(context.event_log, context.current_start);
    context.start_tx.send_replace(context.current_start.clone());
    broadcast_live_event(
        context.subscribers,
        FrameKind::AgentParentChanged,
        &protocol::AgentParentChangedPayload {
            agent_id: agent_id.clone(),
            parent_agent_id: parent.agent_id,
        },
    )
    .await;
    if let Err(error) = saved {
        append_event(
            &format!("/agent/{agent_id}"),
            context.event_log,
            context.subscribers,
            FrameKind::AgentError,
            &AgentErrorPayload {
                agent_id,
                code: AgentErrorCode::Internal,
                message: format!("This agent's new parent could not be saved: {error}"),
                fatal: false,
            },
        )
        .await;
    }
}

struct HumanDelivery {
    id: protocol::HumanInputId,
    action: protocol::HumanInputAction,
    config: crate::self_improvement::ConfigHandle,
}

struct HumanAcknowledgement<'a> {
    config: crate::self_improvement::ConfigHandle,
    input: protocol::AcceptedHumanInput,
    accepted: &'a mut HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
}
struct DeliveryAcknowledgement<'a> {
    reply: oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    human: Option<HumanAcknowledgement<'a>>,
}
impl DeliveryAcknowledgement<'_> {
    fn is_control(&self) -> bool {
        self.human.is_none()
    }
    fn send(
        self,
        result: Result<(), AgentDeliveryFailure>,
    ) -> Result<(), Result<(), AgentDeliveryFailure>> {
        if result.is_ok()
            && let Some(human) = self.human
        {
            human
                .accepted
                .insert(human.input.id.clone(), human.input.clone());
            if let Err(reason) = human.config.record_accepted_human(human.input) {
                return self.reply.send(Err(AgentDeliveryFailure::AcceptedWithWarning(format!("The author accepted this input, but learning is unavailable: {reason}. Do not resend the author input."))));
            }
        }
        self.reply.send(result)
    }
}

/// Answers a retry of a human input this actor already accepted, so a
/// resent identity settles as accepted instead of running again or being
/// refused. Returns the delivery when the identity is new.
fn new_human_delivery(
    reply: oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    human: HumanDelivery,
    accepted: &HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
) -> Option<(
    oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    HumanDelivery,
)> {
    if let Some(previous) = accepted.get(&human.id) {
        let result = human
            .config
            .record_accepted_human(previous.clone())
            .map_err(AgentDeliveryFailure::AcceptedWithWarning);
        let _ = reply.send(result);
        return None;
    }
    if human.config.human_was_seen(&human.id) {
        let _ = reply.send(Ok(()));
        return None;
    }
    Some((reply, human))
}

fn prepare_delivery_ack<'a>(
    reply: oneshot::Sender<Result<(), AgentDeliveryFailure>>,
    human: Option<HumanDelivery>,
    input: &AgentInput,
    start: &AgentStartPayload,
    latest: &AgentControlOutput,
    accepted: &'a mut HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
) -> Option<DeliveryAcknowledgement<'a>> {
    let Some(human) = human else {
        return Some(DeliveryAcknowledgement { reply, human: None });
    };
    let (reply, human) = new_human_delivery(reply, human, accepted)?;
    let (message, source) = match input {
        AgentInput::SendMessage(payload) | AgentInput::SteerMessage(payload) => {
            let source = if payload.tool_response.is_some() {
                protocol::HumanInputSource::AskUserAnswer
            } else {
                match human.action {
                    protocol::HumanInputAction::Steer => protocol::HumanInputSource::Steering,
                    protocol::HumanInputAction::Send
                    | protocol::HumanInputAction::InterruptAndSend => {
                        protocol::HumanInputSource::Chat
                    }
                }
            };
            let text = match &payload.tool_response {
                Some(protocol::SendMessageToolResponse::AskUserQuestion { answer, .. }) => {
                    answer.clone()
                }
                Some(protocol::SendMessageToolResponse::ExitPlanMode {
                    feedback: Some(feedback),
                    ..
                }) => feedback.clone(),
                _ => payload.message.clone(),
            };
            (text, source)
        }
        _ => {
            let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                "Human input must be a chat message, steering message, or answer".into(),
            )));
            return None;
        }
    };
    let assistant_context = match latest {
        AgentControlOutput::Message { text } => text.chars().take(4096).collect(),
        AgentControlOutput::Empty | AgentControlOutput::Error { .. } => String::new(),
    };
    let input = protocol::AcceptedHumanInput {
        id: human.id,
        source,
        agent_id: start.agent_id.clone(),
        session_id: start.session_id.clone(),
        project_id: start.project_id.clone(),
        message,
        assistant_context,
    };
    Some(DeliveryAcknowledgement {
        reply,
        human: Some(HumanAcknowledgement {
            config: human.config,
            input,
            accepted,
        }),
    })
}

/// Rejection reasons for an acknowledged [`AgentCommand::DeliverMessage`].
///
/// These reach the agent-control caller as the tool's error text, so they
/// deliberately mirror the wording of the transcript rejections the
/// fire-and-forget path appends for the same states. A rejected acknowledged
/// delivery appends nothing: the caller is told directly, and inventing a
/// transcript error for a message the actor never accepted would put a failure
/// in the target's history that its user never caused.
const DELIVERY_REJECTED_RELAY: &str = "backend-native relay agents do not accept direct input";
const DELIVERY_REJECTED_STARTING: &str = "agent backend is starting; the message was not delivered";
const DELIVERY_REJECTED_REPLAY: &str =
    "agent session history is replaying; the message was not delivered";
const DELIVERY_REJECTED_COMPACTING: &str = "agent compaction is in progress";
const DELIVERY_REJECTED_CLOSING: &str = "agent is closing";
const DELIVERY_REJECTED_HOST_STOPPING: &str =
    "Tyde is restarting; answer again after the host restarts";
const DELIVERY_REJECTED_USAGE_PAUSED: &str =
    "agent is paused at its usage limit; the message was not delivered";
const DELIVERY_REJECTED_INTERRUPT_FAILED: &str =
    "agent backend could not interrupt; the message was not delivered";
const DELIVERY_REJECTED_RECOVERY_PENDING: &str =
    "agent is continuing the turn a host restart interrupted";
const DELIVERY_REJECTED_UNRECORDED: &str =
    "cannot record the turn for restart recovery; the message was not sent";
const DELIVERY_REJECTED_TERMINAL: &str = "agent not running";
const DELIVERY_REJECTED_BACKEND_CLOSED: &str = "agent backend closed";
const DELIVERY_REJECTED_MAILBOX_CLOSED: &str = "agent backend is closed";
const DELIVERY_NOT_ACKNOWLEDGED: &str = "agent actor did not acknowledge the message";

/// Resolves an acknowledged delivery as rejected.
///
/// Returns whether there was an acknowledgement to resolve, so a shared
/// rejection site can skip the transcript error it would otherwise append for
/// fire-and-forget input.
fn reject_agent_delivery(ack: Option<DeliveryAcknowledgement<'_>>, reason: &str) -> bool {
    let Some(reply) = ack else {
        return false;
    };
    let control = reply.is_control();
    let failure = if control {
        AgentDeliveryFailure::Rejected(reason.to_owned())
    } else {
        AgentDeliveryFailure::Reported(reason.to_owned())
    };
    let _ = reply.send(Err(failure));
    control
}

fn relay_input_rejected_payload(agent_id: &AgentId) -> AgentErrorPayload {
    AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: "backend-native relay agents do not accept direct input".to_owned(),
        fatal: false,
    }
}

fn terminal_input_rejected_payload(agent_id: &AgentId) -> AgentErrorPayload {
    AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: "agent not running".to_owned(),
        fatal: false,
    }
}

fn closing_input_rejected_payload(agent_id: &AgentId) -> AgentErrorPayload {
    AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: DELIVERY_REJECTED_CLOSING.to_owned(),
        fatal: false,
    }
}

fn unrecorded_input_rejected_payload(agent_id: &AgentId) -> AgentErrorPayload {
    AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: DELIVERY_REJECTED_UNRECORDED.to_owned(),
        fatal: false,
    }
}

fn compaction_input_rejected_payload(agent_id: &AgentId) -> AgentErrorPayload {
    AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: "agent compaction is in progress".to_owned(),
        fatal: false,
    }
}

const UNKNOWN_TOOL_OUTCOME_MESSAGE: &str =
    "The session stopped before this tool reported a result; its outcome is unknown.";

/// A hard stop leaves no chance to retire running tools, and no backend
/// process survives to report the outcome of a call Tyde's own transcript
/// shows unfinished, so such a resume retires every replayed tool call that
/// never completed, whether or not the interrupted turn continues.
fn unfinished_replayed_tool_calls(event_log: &[Envelope]) -> Vec<String> {
    let mut open = Vec::new();
    for envelope in event_log
        .iter()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
    {
        match envelope.parse_payload::<ChatEvent>() {
            Ok(ChatEvent::ToolRequest(request)) if !open.contains(&request.tool_call_id) => {
                open.push(request.tool_call_id);
            }
            Ok(ChatEvent::ToolExecutionCompleted(completion)) => {
                open.retain(|id| id != &completion.tool_call_id);
            }
            _ => {}
        }
    }
    open
}

const EXPIRED_USER_INTERACTION_MESSAGE: &str =
    "Expired: the agent restarted before this was answered, so it can no longer be answered.";

/// Replayed history only ever redraws a question or plan approval; nothing
/// before the resume boundary registers one as awaiting a response, so every
/// such request still open at the boundary can never be answered.
fn unanswered_replayed_user_interactions(event_log: &[Envelope]) -> Vec<String> {
    let mut open = Vec::new();
    for envelope in event_log
        .iter()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
    {
        match envelope.parse_payload::<ChatEvent>() {
            Ok(ChatEvent::ToolRequest(request))
                if matches!(
                    request.tool_type,
                    ToolRequestType::AskUserQuestion { .. } | ToolRequestType::ExitPlanMode { .. }
                ) && !open.contains(&request.tool_call_id) =>
            {
                open.push(request.tool_call_id);
            }
            Ok(ChatEvent::ToolExecutionCompleted(completion)) => {
                open.retain(|id| id != &completion.tool_call_id);
            }
            _ => {}
        }
    }
    open
}

const CANCELLED_USER_INTERACTION_MESSAGE: &str =
    "Cancelled: the turn was cancelled before this was answered.";

struct CancelledUserInteractions<'a> {
    pending_tool_response_ids: &'a mut HashSet<String>,
    open_tool_call_ids: &'a mut HashSet<String>,
    open_tool_requests: &'a mut HashMap<String, protocol::ToolRequest>,
    completed_tool_call_ids: &'a mut HashSet<String>,
}

/// A cancel ends the wait on every question or plan approval still open, so
/// it retires those cards rather than leaving them answerable.
async fn retire_cancelled_user_interactions(
    tools: CancelledUserInteractions<'_>,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(retire_cancelled_user_interactions_unboxed(
        tools,
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
    ))
    .await
}

async fn retire_cancelled_user_interactions_unboxed(
    tools: CancelledUserInteractions<'_>,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
) {
    for tool_call_id in std::mem::take(tools.pending_tool_response_ids) {
        if !tools.open_tool_call_ids.remove(&tool_call_id)
            || tools.completed_tool_call_ids.contains(&tool_call_id)
        {
            continue;
        }
        tools.open_tool_requests.remove(&tool_call_id);
        append_chat_event(
            canonical_stream,
            event_log,
            subscribers,
            replay_state,
            &ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
                tool_call_id: tool_call_id.clone(),
                outcome: protocol::ToolExecutionOutcome::Cancelled {
                    message: CANCELLED_USER_INTERACTION_MESSAGE.to_owned(),
                },
            }),
        )
        .await;
        tools.completed_tool_call_ids.insert(tool_call_id);
    }
}

fn stale_tool_response_rejected_event() -> ChatEvent {
    tool_response_rejected_event("No matching pending tool request for this response")
}

fn tool_response_rejected_event(message: &str) -> ChatEvent {
    ChatEvent::MessageAdded(ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: now_ms(),
        sender: MessageSender::Error,
        content: message.to_owned(),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    })
}

fn push_summary_capped(summary: &mut String, text: &str, max_summary_bytes: usize) {
    let remaining = max_summary_bytes.saturating_sub(summary.len());
    if remaining == 0 {
        return;
    }
    if text.len() <= remaining {
        summary.push_str(text);
        return;
    }
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > remaining {
            break;
        }
        end = next;
    }
    if end > 0 {
        summary.push_str(&text[..end]);
    }
}

fn complete_compaction(
    compaction: ActiveCompaction,
    session_id: &SessionId,
) -> (
    oneshot::Sender<Result<CompactionSummary, String>>,
    Result<CompactionSummary, String>,
) {
    let reply = compaction.reply;
    if let Some(error) = compaction.error {
        return (reply, Err(error));
    }
    let summary = compaction.summary.trim().to_owned();
    if summary.is_empty() {
        return (reply, Err("compaction summary was empty".to_owned()));
    }
    (
        reply,
        Ok(CompactionSummary {
            session_id: session_id.clone(),
            summary,
        }),
    )
}

async fn enter_terminal_failure(context: TerminalFailureContext<'_>, payload: &AgentErrorPayload) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(enter_terminal_failure_unboxed(context, payload)).await
}

async fn enter_terminal_failure_unboxed(
    mut context: TerminalFailureContext<'_>,
    payload: &AgentErrorPayload,
) {
    if let Some(compaction) = context.compaction.as_mut()
        && let Some(flight) = compaction.flight.take()
    {
        let accepted =
            matches!(flight.state, StoredCompactionState::NativeAccepted) || flight.terminal_taken;
        let mutation = if accepted {
            CompactionMutation::MayHaveMutated
        } else {
            CompactionMutation::NotObserved
        };
        record_context_compaction_terminal(
            flight,
            ContextCompactionTerminalRecord {
                accepted,
                mutation,
                method: None,
                metrics: CompactionMetrics::default(),
                provider_session_id: None,
                status: ContextCompactionTimelineStatus::Failed,
                message: Some(payload.message.clone()),
                trusted_post_context_tokens: accepted.then_some(None),
            },
            compaction.session_store,
            compaction.session_id,
            compaction.start,
            context.canonical_stream,
            context.event_log,
            context.replay_state,
            context.subscribers,
            compaction.activity_stats,
            None,
        )
        .await;
    }
    let recovery_failed = context.status_handle.pending_restart_continuation();
    if recovery_failed {
        append_chat_event(
            context.canonical_stream,
            context.event_log,
            context.subscribers,
            context.replay_state,
            &ChatEvent::RestartRecovery {
                phase: protocol::RestartRecoveryPhase::ContinuationFailed {
                    message: payload.message.clone(),
                },
            },
        )
        .await;
        context.status_handle.persist_recovery(None).await;
    }
    context.status_handle.abandon_restart_continuation();
    context.accepting_input.store(false, Ordering::SeqCst);
    context.replay_state.clear_active_stream();
    context.replay_state.pending_user_questions.clear();
    context.queue.clear();
    context
        .status_handle
        .update(|s| {
            s.terminated = true;
            s.is_thinking = false;
            s.turn_completed = true;
            s.pending_user_response = None;
            s.blocked_on_user_response = false;
            s.last_error = Some(payload.message.clone());
            s.activity_counter = s.activity_counter.saturating_add(1);
        })
        .await;
    update_queued_messages_snapshot(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        context.queue,
        context.status_handle,
    )
    .await;
    append_event(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        FrameKind::AgentError,
        payload,
    )
    .await;
}

#[derive(Clone, Copy)]
enum LiveActivityTerminalStatus {
    Failed,
    Stopped,
}

fn terminal_progress_for_live_activity(
    progress: &protocol::ToolProgressData,
    status: LiveActivityTerminalStatus,
    message: &str,
) -> Option<protocol::ToolProgressData> {
    let mut terminal = progress.clone();
    terminal.cancellable = false;
    match &mut terminal.update {
        protocol::ToolProgressUpdate::SubAgent(state) => {
            state.completed = true;
            state.status = match status {
                LiveActivityTerminalStatus::Failed => protocol::SubAgentProgressStatus::Failed,
                LiveActivityTerminalStatus::Stopped => protocol::SubAgentProgressStatus::Stopped,
            };
        }
        protocol::ToolProgressUpdate::Workflow(state) => {
            state.status = protocol::WorkflowRunStatus::Failed;
            if state.summary.is_none() {
                state.summary = Some(message.to_owned());
            }
            for agent in &mut state.agents {
                if matches!(
                    agent.state,
                    protocol::WorkflowAgentStatus::Queued | protocol::WorkflowAgentStatus::Running
                ) {
                    agent.state = protocol::WorkflowAgentStatus::Error;
                }
            }
        }
        protocol::ToolProgressUpdate::AgentControl(state) => {
            state.status = match status {
                LiveActivityTerminalStatus::Failed => protocol::AgentControlProgressStatus::Failed,
                LiveActivityTerminalStatus::Stopped => {
                    protocol::AgentControlProgressStatus::Stopped
                }
            };
        }
        protocol::ToolProgressUpdate::Other { .. } => return None,
    }
    Some(terminal)
}

struct LiveActivityTerminalContext<'a> {
    status_handle: &'a registry::AgentStatusHandle,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    replay_state: &'a mut AgentReplayState,
    subscribers: &'a mut Vec<Stream>,
    open_tool_call_ids: &'a mut HashSet<String>,
    pending_tool_response_ids: &'a mut HashSet<String>,
    active_agent_await_ids: &'a mut HashSet<String>,
}

/// A restart stop expires the questions and plan approvals still awaiting the
/// user, exactly as the restored agent would, before it retires the remaining
/// tools as having an unknown outcome.
async fn expire_pending_user_interactions(context: &mut LiveActivityTerminalContext<'_>) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(expire_pending_user_interactions_unboxed(context)).await
}

async fn expire_pending_user_interactions_unboxed(context: &mut LiveActivityTerminalContext<'_>) {
    let pending = context
        .pending_tool_response_ids
        .drain()
        .filter(|tool_call_id| context.open_tool_call_ids.remove(tool_call_id))
        .collect::<Vec<_>>();
    for tool_call_id in pending {
        terminalize_open_tool(
            context.canonical_stream,
            context.event_log,
            context.replay_state,
            context.subscribers,
            tool_call_id,
            LiveActivityTerminalStatus::Stopped,
            EXPIRED_USER_INTERACTION_MESSAGE,
        )
        .await;
    }
}

async fn terminalize_open_tool(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    subscribers: &mut Vec<Stream>,
    tool_call_id: String,
    status: LiveActivityTerminalStatus,
    message: &str,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(terminalize_open_tool_unboxed(
        canonical_stream,
        event_log,
        replay_state,
        subscribers,
        tool_call_id,
        status,
        message,
    ))
    .await
}

async fn terminalize_open_tool_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    subscribers: &mut Vec<Stream>,
    tool_call_id: String,
    status: LiveActivityTerminalStatus,
    message: &str,
) {
    if let Some(progress) = replay_state.active_tool_progress.get(&tool_call_id)
        && let Some(terminal) = terminal_progress_for_live_activity(progress, status, message)
    {
        append_chat_event(
            canonical_stream,
            event_log,
            subscribers,
            replay_state,
            &ChatEvent::ToolProgress(terminal),
        )
        .await;
    }
    let outcome = match status {
        LiveActivityTerminalStatus::Failed => ToolExecutionOutcome::Failed {
            message: message.to_owned(),
            details: Some(message.to_owned()),
            normalization_failure: None,
            result: None,
        },
        LiveActivityTerminalStatus::Stopped => ToolExecutionOutcome::Cancelled {
            message: message.to_owned(),
        },
    };
    append_chat_event(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        &ChatEvent::ToolExecutionCompleted(ToolExecutionCompletedData {
            tool_call_id,
            outcome,
        }),
    )
    .await;
}

async fn terminalize_live_activity(
    context: LiveActivityTerminalContext<'_>,
    status: LiveActivityTerminalStatus,
    message: &str,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(terminalize_live_activity_unboxed(context, status, message)).await
}

async fn terminalize_live_activity_unboxed(
    mut context: LiveActivityTerminalContext<'_>,
    status: LiveActivityTerminalStatus,
    message: &str,
) {
    let canonical_stream = context.canonical_stream;
    context.event_log.timing.interrupt();
    let event_log = &mut context.event_log;
    let replay_state = &mut context.replay_state;
    let subscribers = &mut context.subscribers;
    let open_tool_call_ids = &mut context.open_tool_call_ids;
    let pending_tool_response_ids = &mut context.pending_tool_response_ids;
    let active_agent_await_ids = &mut context.active_agent_await_ids;

    if let Some(pending) = replay_state.pending_permission_request.take() {
        let _ = pending.reply.send(Err(
            "Agent stopped before the permission decision".to_owned()
        ));
        broadcast_permission_request(
            context.status_handle,
            subscribers,
            &pending.agent_id,
            replay_state,
        )
        .await;
        tracing::info!(access = ?pending.request.access, "Stopped pending permission request");
    }
    let open_tools = open_tool_call_ids.drain().collect::<Vec<_>>();
    for tool_call_id in open_tools {
        pending_tool_response_ids.remove(&tool_call_id);
        terminalize_open_tool(
            canonical_stream,
            event_log,
            replay_state,
            subscribers,
            tool_call_id,
            status,
            message,
        )
        .await;
    }
    open_tool_call_ids.clear();
    pending_tool_response_ids.clear();
    active_agent_await_ids.clear();
    if replay_state.typing {
        if !replay_state.operation_cancelled {
            append_chat_event(
                canonical_stream,
                event_log,
                subscribers,
                replay_state,
                &ChatEvent::OperationCancelled(protocol::OperationCancelledData {
                    message: message.to_owned(),
                }),
            )
            .await;
        }
        append_chat_event(
            canonical_stream,
            event_log,
            subscribers,
            replay_state,
            &ChatEvent::TypingStatusChanged(false),
        )
        .await;
    }
}

async fn next_agent_command(
    pending_inputs: &mut VecDeque<AgentInput>,
    rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    drain_pending: bool,
) -> Option<AgentCommand> {
    if drain_pending && let Some(input) = pending_inputs.pop_front() {
        return Some(AgentCommand::SendInput(input));
    }
    rx.recv().await
}

#[allow(clippy::too_many_arguments)]
async fn park_terminal_agent(
    session_store: &Arc<SessionStoreHandle>,
    transcript_store: &TranscriptStore,
    session_id: Option<&SessionId>,
    pending_alias: &mut Option<InitialAgentAlias>,
    current_start: &mut AgentStartPayload,
    start_tx: &watch::Sender<AgentStartPayload>,
    event_log: &mut AgentEventLog,
    replay_state: &AgentReplayState,
    latest_output: &mut AgentControlLatestOutput,
    subscribers: &mut Vec<Stream>,
    pending_inputs: &mut VecDeque<AgentInput>,
    held_controls: &mut VecDeque<HeldControlDelivery>,
    rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    status_handle: &registry::AgentStatusHandle,
    accepted_human_inputs: &HashMap<protocol::HumanInputId, protocol::AcceptedHumanInput>,
    project_moves: &mut AgentProjectMoves,
) {
    project_moves.terminalize();
    reject_held_agent_controls(held_controls, DELIVERY_REJECTED_TERMINAL);
    event_log.timing.interrupt();
    event_log.timing.stop();
    if let Some(session_id) = session_id {
        event_log.timing.persist(session_store, session_id).await;
    }
    let mut usage = publish_final_usage(current_start, event_log);
    loop {
        latest_output
            .observe_event_log(event_log)
            .expect("typed terminal replay log must project latest output");
        let command = if !pending_inputs.is_empty() {
            next_agent_command(pending_inputs, rx, true).await
        } else {
            match project_moves.held_commands.pop_front() {
                Some(command) => Some(command),
                None => next_agent_command(pending_inputs, rx, true).await,
            }
        };
        let Some(command) = command else {
            break;
        };
        match command {
            AgentCommand::CancelBackgroundTask { reply, .. } => {
                let _ = reply.send(crate::backend::CancelBackgroundTaskOutcome::NotTracked);
            }

            AgentCommand::MoveNativeProject { reply, .. } => {
                let _ = reply.send(Err("Native relay is not live".to_owned()));
            }
            AgentCommand::AwaitToolPublication { reply, .. } => {
                let _ = reply.send(Err("Native owner is not live".to_owned()));
            }
            AgentCommand::NativeRegistrationSettled => {}
            AgentCommand::ScheduleProjectMove { reply, .. } => {
                let _ = reply.send(Err(
                    "This agent cannot enter another project in its current state".to_owned(),
                ));
            }
            AgentCommand::DetachProject { project_id, reply } => {
                let start = detach_agent_project(&project_id, current_start, start_tx, event_log);
                let _ = reply.send(start);
            }
            AgentCommand::MoveToProject { reply, .. } => {
                let _ = reply.send(Err("This agent cannot move in its current state".to_owned()));
            }
            AgentCommand::RecordHandoff { reply, .. } => {
                let _ = reply.send(Err("Handoff source is not running".to_owned()));
            }
            AgentCommand::BeginReplacement { reply } => {
                let _ = reply.send(Ok(()));
            }
            AgentCommand::TakeReplacementQueue { reply } => {
                let _ = reply.send(Vec::new());
            }
            AgentCommand::SetParent { parent } => {
                apply_agent_parent(
                    AgentStartChangeContext {
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                        session_store,
                    },
                    parent,
                )
                .await;
            }
            AgentCommand::SetOwner { owner, reply } => {
                let result = apply_agent_owner(
                    AgentStartChangeContext {
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                        session_store,
                    },
                    owner,
                )
                .await;
                let _ = reply.send(result);
            }
            AgentCommand::SetTydePermissions { reply, .. }
            | AgentCommand::RequestTydePermissions { reply, .. }
            | AgentCommand::DenyTydePermissionRequest { reply, .. } => {
                let _ = reply.send(Err(
                    "This agent cannot change its Tyde permissions in its current state".to_owned(),
                ));
            }
            AgentCommand::SetName {
                name,
                persistence,
                reply,
            } => {
                let applied = apply_agent_name_change(
                    AgentNameChangeContext {
                        session_store,
                        session_id,
                        pending_alias,
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                    },
                    name,
                    persistence,
                )
                .await;
                let _ = reply.send(applied);
            }
            AgentCommand::ApplyGeneratedName { result, reply } => {
                let applied = apply_generated_agent_name(
                    AgentNameChangeContext {
                        session_store,
                        session_id,
                        pending_alias,
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                    },
                    result,
                )
                .await;
                let _ = reply.send(applied);
            }
            AgentCommand::ReadOutput {
                after_seq,
                limit,
                reply,
            } => {
                let _ = reply.send(output_events_since(event_log, after_seq, limit));
            }
            AgentCommand::ReadLatestOutput { reply } => {
                let _ = reply.send(Ok(latest_output.output().clone()));
            }
            AgentCommand::FetchSessionHistory {
                before_seq,
                limit,
                reply,
            } => {
                let window = if before_seq.is_some() {
                    session_history_window(event_log, before_seq, limit, None)
                } else {
                    let authoritative = match session_id {
                        Some(session_id) => {
                            authoritative_session_history_window(
                                transcript_store,
                                session_id,
                                before_seq,
                                limit,
                                None,
                            )
                            .await
                        }
                        None => None,
                    };
                    authoritative.unwrap_or_else(|| {
                        session_history_window(event_log, before_seq, limit, None)
                    })
                };
                let _ = reply.send(window);
            }
            AgentCommand::ReadActivityHistory {
                after_seq,
                max_events,
                max_bytes,
                reply,
            } => {
                let _ = reply.send(activity_history_snapshot(
                    event_log, None, after_seq, max_events, max_bytes,
                ));
            }
            AgentCommand::MarkAccountingSessionShared { reply } => {
                usage.usage = TaskTokenUsageScope::Unavailable {
                    reason: TaskTokenUsageUnavailableReason::SharedSessionAccounting,
                };
                usage.timing = Default::default();
                event_log.own_usage = Some((usage.usage.clone(), usage.model.clone()));
                if let Some(publisher) = &event_log.final_usage_tx {
                    publisher.send_replace(Some(usage.clone()));
                    tracing::info!(target: "server::restart_accounting", diagnostic_run = %accounting_diagnostic_run().simple(), accounting_actor = event_log.accounting_actor,
                        phase = ?AccountingDiagnosticPhase::CheckpointPublished);
                }
                let _ = reply.send(Ok(()));
            }
            AgentCommand::ReadUsageSnapshot { reply } => {
                let mut snapshot = usage.clone();
                snapshot.start = current_start.clone();
                if !matches!(
                    snapshot.usage,
                    TaskTokenUsageScope::Unavailable {
                        reason: TaskTokenUsageUnavailableReason::SharedSessionAccounting
                    }
                ) {
                    snapshot.timing = event_log.timing.snapshot();
                }
                reply.send(snapshot);
            }
            AgentCommand::Attach(attachment) => {
                attach_subscriber_with_latest_output(
                    event_log,
                    replay_state,
                    latest_output.output(),
                    &status_handle.snapshot().await,
                    None,
                    subscribers,
                    attachment,
                );
            }
            AgentCommand::Close { reply } => {
                publish_final_usage(current_start, event_log);
                status_handle.withdraw_recovery().await;
                let _ = reply.send(());
                break;
            }
            AgentCommand::StopForRestart { reply } => {
                publish_final_usage(current_start, event_log);
                let _ = reply.send(());
                break;
            }
            AgentCommand::Compact { reply, .. } => {
                let _ = reply.send(Err("agent is not running".to_owned()));
            }
            AgentCommand::CompactIfInactive {
                accepted, reply, ..
            } => {
                let error = "agent is not running".to_owned();
                let _ = accepted.send(Err(error.clone()));
                let _ = reply.send(Err(error));
            }
            AgentCommand::ReadCompactionCapability { reply } => {
                let _ = reply.send(crate::backend::BackendCompactionCapability::default());
            }
            AgentCommand::ReadRequestedCompactionRoute { reply, .. } => {
                let _ = reply.send(Err("agent is not running".to_owned()));
            }
            AgentCommand::RequestContextCompaction { reply, .. } => {
                let _ = reply.send(Err("agent is not running".to_owned()));
            }
            AgentCommand::ContextCompactionFallbackPrepared { result, .. } => {
                if let Ok(prepared) = result {
                    prepared.binding.backend.shutdown().await;
                }
            }
            AgentCommand::ContextCompactionTerminal { .. }
            | AgentCommand::RetryContextCompaction { .. }
            | AgentCommand::ContextCompactionBarrierExpired { .. } => {}
            AgentCommand::ReleaseCompaction { reply } => {
                let _ = reply.send(());
            }
            AgentCommand::SendInput(_) => {
                let payload = terminal_input_rejected_payload(&current_start.agent_id);
                append_event(
                    &format!("/agent/{}", current_start.agent_id),
                    event_log,
                    subscribers,
                    FrameKind::AgentError,
                    &payload,
                )
                .await;
            }
            AgentCommand::TychatDeliver { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::TychatSettings { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::TychatSend { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::HumanInputAccepted { id, config, reply } => {
                let _ = reply.send(Ok(
                    accepted_human_inputs.contains_key(&id) || config.human_was_seen(&id)
                ));
            }
            AgentCommand::DeliverMessage { human, reply, .. } => {
                if let Some(human) = human {
                    let Some((reply, _)) = new_human_delivery(reply, human, accepted_human_inputs)
                    else {
                        continue;
                    };
                    let payload = terminal_input_rejected_payload(&current_start.agent_id);
                    append_event(
                        &format!("/agent/{}", current_start.agent_id),
                        event_log,
                        subscribers,
                        FrameKind::AgentError,
                        &payload,
                    )
                    .await;
                    let _ = reply.send(Err(AgentDeliveryFailure::Reported(
                        DELIVERY_REJECTED_TERMINAL.to_owned(),
                    )));
                    continue;
                }
                // The fire-and-forget arm above answers a client with a typed
                // transcript rejection because a human is watching this chat.
                // An acknowledged delivery has a caller to answer instead, and
                // appending here would overwrite the fatal error that explains
                // why the agent is parked.
                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                    DELIVERY_REJECTED_TERMINAL.to_owned(),
                )));
            }
            AgentCommand::Interrupt { reply, .. } => {
                let _ = reply.send(InterruptOutcome::NotRunning);
            }
            #[cfg(feature = "test-support")]
            AgentCommand::ForceBackendShutdownForConformance { reply } => {
                let _ = reply.send(false);
            }
            #[cfg(feature = "test-support")]
            AgentCommand::ReadMockControl { reply } => {
                let _ = reply.send(None);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn park_relay_terminal_agent(
    session_store: &Arc<SessionStoreHandle>,
    transcript_store: &TranscriptStore,
    session_id: &SessionId,
    pending_alias: &mut Option<InitialAgentAlias>,
    current_start: &mut AgentStartPayload,
    start_tx: &watch::Sender<AgentStartPayload>,
    event_log: &mut AgentEventLog,
    replay_state: &AgentReplayState,
    latest_output: &mut AgentControlLatestOutput,
    subscribers: &mut Vec<Stream>,
    rx: &mut mpsc::UnboundedReceiver<AgentCommand>,
    accepting_input: &Arc<AtomicBool>,
    status_handle: &registry::AgentStatusHandle,
    canonical_stream: &str,
) {
    event_log.timing.interrupt();
    event_log.timing.stop();
    event_log.timing.persist(session_store, session_id).await;
    let usage = publish_final_usage(current_start, event_log);
    let mut archived = usage.clone();
    archived.navigation = protocol::TaskUsageNavigation::Unavailable;
    if let Err(error) = session_store.save_task_usage_snapshot(archived).await {
        append_event(
            canonical_stream,
            event_log,
            subscribers,
            FrameKind::AgentError,
            &AgentErrorPayload {
                agent_id: current_start.agent_id.clone(),
                code: AgentErrorCode::Internal,
                fatal: false,
                message: format!("Cannot retain terminal native task accounting: {error}"),
            },
        )
        .await;
    }
    loop {
        latest_output
            .observe_event_log(event_log)
            .expect("typed relay terminal replay log must project latest output");
        let Some(command) = rx.recv().await else {
            break;
        };
        match command {
            AgentCommand::CancelBackgroundTask { reply, .. } => {
                let _ = reply.send(crate::backend::CancelBackgroundTaskOutcome::NotTracked);
            }

            AgentCommand::MoveNativeProject {
                project_id,
                roots,
                reply,
            } => {
                let result = session_store
                    .move_to_project(session_id, project_id.clone(), roots.clone())
                    .await;
                if result.is_ok() {
                    current_start.project_id = project_id;
                    current_start.workspace_roots = roots;
                    overwrite_agent_start_payload(event_log, current_start);
                    start_tx.send_replace(current_start.clone());
                    broadcast_live_event(
                        subscribers,
                        FrameKind::AgentProjectChanged,
                        current_start,
                    )
                    .await;
                }
                let _ = reply.send(result);
            }
            AgentCommand::AwaitToolPublication { reply, .. } => {
                let _ = reply.send(Err("Native owner is not live".to_owned()));
            }
            AgentCommand::NativeRegistrationSettled => {}
            AgentCommand::ScheduleProjectMove { reply, .. } => {
                let _ = reply.send(Err(
                    "This agent cannot enter another project in its current state".to_owned(),
                ));
            }
            AgentCommand::DetachProject { project_id, reply } => {
                let start = detach_agent_project(&project_id, current_start, start_tx, event_log);
                let _ = reply.send(start);
            }
            AgentCommand::MoveToProject { reply, .. } => {
                let _ = reply.send(Err("This agent cannot move in its current state".to_owned()));
            }
            AgentCommand::RecordHandoff { reply, .. } => {
                let _ = reply.send(Err("Handoff source is not running".to_owned()));
            }
            AgentCommand::BeginReplacement { reply } => {
                let _ = reply.send(Err("A native sub-agent cannot switch backends".to_owned()));
            }
            AgentCommand::TakeReplacementQueue { reply } => {
                let _ = reply.send(Vec::new());
            }
            AgentCommand::SetParent { parent } => {
                apply_agent_parent(
                    AgentStartChangeContext {
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                        session_store,
                    },
                    parent,
                )
                .await;
            }
            AgentCommand::SetOwner { owner, reply } => {
                let result = apply_agent_owner(
                    AgentStartChangeContext {
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                        session_store,
                    },
                    owner,
                )
                .await;
                let _ = reply.send(result);
            }
            AgentCommand::SetTydePermissions { reply, .. }
            | AgentCommand::RequestTydePermissions { reply, .. }
            | AgentCommand::DenyTydePermissionRequest { reply, .. } => {
                let _ = reply.send(Err(
                    "This agent cannot change its Tyde permissions in its current state".to_owned(),
                ));
            }
            AgentCommand::SetName {
                name,
                persistence,
                reply,
            } => {
                let applied = apply_agent_name_change(
                    AgentNameChangeContext {
                        session_store,
                        session_id: Some(session_id),
                        pending_alias,
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                    },
                    name,
                    persistence,
                )
                .await;
                let _ = reply.send(applied);
            }
            AgentCommand::ApplyGeneratedName { result, reply } => {
                let applied = apply_generated_agent_name(
                    AgentNameChangeContext {
                        session_store,
                        session_id: Some(session_id),
                        pending_alias,
                        current_start,
                        start_tx,
                        event_log,
                        subscribers,
                    },
                    result,
                )
                .await;
                let _ = reply.send(applied);
            }
            AgentCommand::ReadOutput {
                after_seq,
                limit,
                reply,
            } => {
                let _ = reply.send(output_events_since(event_log, after_seq, limit));
            }
            AgentCommand::ReadLatestOutput { reply } => {
                let _ = reply.send(Ok(latest_output.output().clone()));
            }
            AgentCommand::FetchSessionHistory {
                before_seq,
                limit,
                reply,
            } => {
                let window = if before_seq.is_some() {
                    session_history_window(event_log, before_seq, limit, None)
                } else {
                    authoritative_session_history_window(
                        transcript_store,
                        session_id,
                        before_seq,
                        limit,
                        None,
                    )
                    .await
                    .unwrap_or_else(|| session_history_window(event_log, before_seq, limit, None))
                };
                let _ = reply.send(window);
            }
            AgentCommand::ReadActivityHistory {
                after_seq,
                max_events,
                max_bytes,
                reply,
            } => {
                let _ = reply.send(activity_history_snapshot(
                    event_log, None, after_seq, max_events, max_bytes,
                ));
            }
            AgentCommand::MarkAccountingSessionShared { reply } => {
                let _ = reply.send(Err("Accounting owner is no longer running".to_owned()));
            }
            AgentCommand::ReadUsageSnapshot { reply } => {
                let mut snapshot = usage.clone();
                snapshot.start = current_start.clone();
                snapshot.timing = event_log.timing.snapshot();
                reply.send(snapshot);
            }
            AgentCommand::Attach(attachment) => {
                attach_subscriber_with_latest_output(
                    event_log,
                    replay_state,
                    latest_output.output(),
                    &status_handle.snapshot().await,
                    None,
                    subscribers,
                    attachment,
                );
            }
            AgentCommand::Close { reply } => {
                let close_actor = event_log.accounting_actor;
                finish_actor_close(
                    accepting_input,
                    status_handle,
                    Some(reply),
                    ActorFinish::Close,
                    ActorUsageFinalization {
                        start: current_start,
                        event_log,
                    },
                )
                .await;
                tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                break;
            }
            AgentCommand::StopForRestart { reply } => {
                let close_actor = event_log.accounting_actor;
                finish_actor_close(
                    accepting_input,
                    status_handle,
                    Some(reply),
                    ActorFinish::StopForRestart,
                    ActorUsageFinalization {
                        start: current_start,
                        event_log,
                    },
                )
                .await;
                tracing::info!(target: "server::agent_close", accounting_actor = close_actor, "actor close body returning");
                break;
            }
            AgentCommand::Compact { reply, .. } => {
                let _ = reply.send(Err("backend-native agents cannot be compacted".to_owned()));
            }
            AgentCommand::CompactIfInactive {
                accepted, reply, ..
            } => {
                let error = "backend-native agents cannot be compacted".to_owned();
                let _ = accepted.send(Err(error.clone()));
                let _ = reply.send(Err(error));
            }
            AgentCommand::ReadCompactionCapability { reply } => {
                let _ = reply.send(crate::backend::BackendCompactionCapability::default());
            }
            AgentCommand::ReadRequestedCompactionRoute { reply, .. } => {
                let _ = reply.send(Err(
                    "backend-native relay agents cannot be compacted".to_owned()
                ));
            }
            AgentCommand::RequestContextCompaction { reply, .. } => {
                let _ = reply.send(Err(
                    "backend-native relay agents cannot be compacted".to_owned()
                ));
            }
            AgentCommand::ContextCompactionFallbackPrepared { result, .. } => {
                if let Ok(prepared) = result {
                    prepared.binding.backend.shutdown().await;
                }
            }
            AgentCommand::ContextCompactionTerminal { .. }
            | AgentCommand::RetryContextCompaction { .. }
            | AgentCommand::ContextCompactionBarrierExpired { .. } => {}
            AgentCommand::ReleaseCompaction { reply } => {
                let _ = reply.send(());
            }
            AgentCommand::SendInput(_) => {
                let payload = relay_input_rejected_payload(&current_start.agent_id);
                append_event(
                    canonical_stream,
                    event_log,
                    subscribers,
                    FrameKind::AgentError,
                    &payload,
                )
                .await;
            }
            AgentCommand::TychatDeliver { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::TychatSettings { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::TychatSend { reply, .. } => {
                let _ = reply.send(Err("Tychat agent is not running".into()));
            }
            AgentCommand::HumanInputAccepted { id, config, reply } => {
                let _ = reply.send(Ok(config.human_was_seen(&id)));
            }
            AgentCommand::DeliverMessage { human, reply, .. } => {
                if human.is_some() {
                    let payload = terminal_input_rejected_payload(&current_start.agent_id);
                    append_event(
                        canonical_stream,
                        event_log,
                        subscribers,
                        FrameKind::AgentError,
                        &payload,
                    )
                    .await;
                    let _ = reply.send(Err(AgentDeliveryFailure::Reported(
                        DELIVERY_REJECTED_TERMINAL.to_owned(),
                    )));
                    continue;
                }
                // Parked relay: terminal is the more actionable of the two
                // reasons, since resume/fork applies and "does not accept
                // direct input" would read as a routing mistake.
                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(
                    DELIVERY_REJECTED_TERMINAL.to_owned(),
                )));
            }
            AgentCommand::Interrupt { reply, .. } => {
                let payload = relay_input_rejected_payload(&current_start.agent_id);
                append_event(
                    canonical_stream,
                    event_log,
                    subscribers,
                    FrameKind::AgentError,
                    &payload,
                )
                .await;
                let _ = reply.send(InterruptOutcome::Rejected);
            }
            #[cfg(feature = "test-support")]
            AgentCommand::ForceBackendShutdownForConformance { reply } => {
                let _ = reply.send(false);
            }
            #[cfg(feature = "test-support")]
            AgentCommand::ReadMockControl { reply } => {
                let _ = reply.send(None);
            }
        }
    }
}

async fn apply_generated_agent_name(
    context: AgentNameChangeContext<'_>,
    result: Result<String, String>,
) -> bool {
    let name = match result {
        Ok(name) => name,
        Err(error) => {
            tracing::warn!(
                agent_id = %context.current_start.agent_id,
                error = %error,
                "automatic agent name generation failed; retaining fallback name"
            );
            return false;
        }
    };
    let trimmed = name.trim();
    if trimmed.is_empty() {
        tracing::warn!(
            agent_id = %context.current_start.agent_id,
            "automatic agent name generation returned an empty name; retaining fallback name"
        );
        return false;
    }

    let applied = if let Some(session_id) = context.session_id {
        match context
            .session_store
            .set_generated_alias_if_no_user_alias(session_id, trimmed.to_owned())
            .await
        {
            Ok(applied) => applied,
            Err(error) => {
                let payload = AgentErrorPayload {
                    agent_id: context.current_start.agent_id.clone(),
                    code: AgentErrorCode::Internal,
                    message: format!("failed to persist generated agent name: {error}"),
                    fatal: false,
                };
                append_event(
                    &format!("/agent/{}", context.current_start.agent_id),
                    context.event_log,
                    context.subscribers,
                    FrameKind::AgentError,
                    &payload,
                )
                .await;
                return false;
            }
        }
    } else if context
        .pending_alias
        .as_ref()
        .is_some_and(|alias| alias.persistence == InitialAgentAliasPersistence::User)
    {
        false
    } else {
        *context.pending_alias = Some(InitialAgentAlias {
            name: trimmed.to_owned(),
            persistence: InitialAgentAliasPersistence::GeneratedIfNoUserAlias,
        });
        true
    };
    if !applied {
        return false;
    }
    if context.current_start.name == trimmed {
        return true;
    }

    context.current_start.name = trimmed.to_owned();
    overwrite_agent_start_payload(context.event_log, context.current_start);
    let _ = context.start_tx.send_replace(context.current_start.clone());
    let payload = AgentRenamedPayload {
        agent_id: context.current_start.agent_id.clone(),
        name: context.current_start.name.clone(),
    };
    broadcast_live_event(context.subscribers, FrameKind::AgentRenamed, &payload).await;
    true
}

async fn apply_agent_name_change(
    context: AgentNameChangeContext<'_>,
    name: String,
    persistence: InitialAgentAliasPersistence,
) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }

    if let Some(session_id) = context.session_id {
        let persist_result = {
            let store = context.session_store.as_ref();
            match persistence {
                InitialAgentAliasPersistence::User => store
                    .set_user_alias(session_id, trimmed.to_string())
                    .await
                    .map(|()| true),
                InitialAgentAliasPersistence::GeneratedIfNoUserAlias => {
                    store
                        .set_generated_alias_if_no_user_alias(session_id, trimmed.to_string())
                        .await
                }
            }
        };
        match persist_result {
            Ok(true) => {}
            // A user alias already exists (or the session is unknown); a
            // generated name never overrides it.
            Ok(false) => return false,
            Err(err) => {
                tracing::error!(
                    "failed to persist renamed agent {}: {}",
                    context.current_start.agent_id,
                    err
                );
                let payload = AgentErrorPayload {
                    agent_id: context.current_start.agent_id.clone(),
                    code: AgentErrorCode::Internal,
                    message: format!("failed to persist agent name: {err}"),
                    fatal: false,
                };
                broadcast_live_event(context.subscribers, FrameKind::AgentError, &payload).await;
                return false;
            }
        }
    } else {
        // No session yet: stage the alias. A generated name must not clobber
        // a user rename staged while the generator was running.
        if persistence == InitialAgentAliasPersistence::GeneratedIfNoUserAlias
            && matches!(
                context.pending_alias,
                Some(InitialAgentAlias {
                    persistence: InitialAgentAliasPersistence::User,
                    ..
                })
            )
        {
            return false;
        }
        *context.pending_alias = Some(InitialAgentAlias {
            name: trimmed.to_string(),
            persistence,
        });
    }

    if context.current_start.name == trimmed {
        return true;
    }

    context.current_start.name = trimmed.to_string();
    overwrite_agent_start_payload(context.event_log, context.current_start);
    // Keep the handle's snapshot view in sync so `AgentHandle::snapshot()`
    // reflects the rename without a round-trip to the actor.
    let _ = context.start_tx.send_replace(context.current_start.clone());

    let payload = AgentRenamedPayload {
        agent_id: context.current_start.agent_id.clone(),
        name: context.current_start.name.clone(),
    };
    broadcast_live_event(context.subscribers, FrameKind::AgentRenamed, &payload).await;
    true
}

fn overwrite_agent_start_payload(event_log: &mut AgentEventLog, current_start: &AgentStartPayload) {
    let Some(first) = event_log.entries.first_mut() else {
        panic!("agent replay log is empty; AgentStart must always be present");
    };
    assert_eq!(
        first.kind,
        FrameKind::AgentStart,
        "agent replay log must begin with AgentStart"
    );
    first.payload = serde_json::to_value(current_start)
        .expect("failed to serialize updated AgentStart payload");
}

fn queued_message_to_send_payload(entry: QueuedMessageEntry) -> SendMessagePayload {
    SendMessagePayload {
        message: entry.message,
        images: (!entry.images.is_empty()).then_some(entry.images),
        origin: entry.origin,
        tool_response: None,
    }
}

fn internal_compaction_input(message: String) -> SendMessagePayload {
    SendMessagePayload {
        message,
        images: None,
        origin: Some(MessageOrigin::System),
        tool_response: None,
    }
}

fn compaction_method_for_capability(
    capability: &crate::backend::BackendCompactionCapability,
) -> Option<CompactionMethod> {
    match &capability.availability {
        crate::backend::BackendCompactionAvailability::Native { mechanism } => {
            Some((*mechanism).into())
        }
        crate::backend::BackendCompactionAvailability::AutomaticOnly { .. }
        | crate::backend::BackendCompactionAvailability::Unavailable { .. } => {
            Some(CompactionMethod::InlineFallback)
        }
        crate::backend::BackendCompactionAvailability::Unknown { .. } => None,
    }
}

fn resolved_compaction_terminal_method(
    terminal_method: Option<CompactionMethod>,
    flight_method: Option<CompactionMethod>,
) -> Option<CompactionMethod> {
    terminal_method.or(flight_method)
}

/// Holds an accepted message in the durable queue while the agent cannot take
/// it yet, so a restart redelivers it in order. Anything else is returned.
fn queue_gated_input(
    input: AgentInput,
    queue: &mut VecDeque<SequencedQueuedMessage>,
    next_queue_sequence: &mut u64,
) -> Option<AgentInput> {
    let payload = match input {
        AgentInput::SendMessage(payload) | AgentInput::SteerMessage(payload)
            if payload.tool_response.is_none() =>
        {
            payload
        }
        input => return Some(input),
    };
    let sequence = *next_queue_sequence;
    *next_queue_sequence = next_queue_sequence.saturating_add(1);
    queue.push_back(SequencedQueuedMessage {
        sequence,
        entry: queued_entry_from_send_payload(payload),
    });
    None
}

/// [`queue_gated_input`], acknowledged only once the queue holding it is
/// durable: a message that cannot be retained is taken back out and the
/// error returned, so the caller refuses it instead of losing it on restart.
async fn hold_gated_input(
    input: AgentInput,
    queue: &mut VecDeque<SequencedQueuedMessage>,
    next_queue_sequence: &mut u64,
    status_handle: &registry::AgentStatusHandle,
) -> Result<Option<AgentInput>, String> {
    if let Some(input) = queue_gated_input(input, queue, next_queue_sequence) {
        return Ok(Some(input));
    }
    let messages = match admitted_queue_messages(queue) {
        Ok(messages) => messages,
        Err(error) => {
            queue.pop_back();
            return Err(error);
        }
    };
    if status_handle
        .persist_queued_messages(messages)
        .await
        .is_err()
    {
        queue.pop_back();
        return Err(DELIVERY_REJECTED_UNRECORDED.to_owned());
    }
    Ok(None)
}

async fn admit_initial_turn(
    status_handle: &registry::AgentStatusHandle,
    admitted: &AtomicBool,
) -> Result<(), AgentStartupFailure> {
    let reason = match status_handle
        .admit_dispatch(registry::DispatchClass::Turn)
        .await
    {
        registry::DispatchAdmission::Admitted => {
            admitted.store(true, Ordering::SeqCst);
            return Ok(());
        }
        registry::DispatchAdmission::HostStopping => DELIVERY_REJECTED_HOST_STOPPING,
        registry::DispatchAdmission::RecoveryPending => DELIVERY_REJECTED_RECOVERY_PENDING,
        registry::DispatchAdmission::Unrecorded => DELIVERY_REJECTED_UNRECORDED,
    };
    Err(AgentStartupFailure::internal(reason))
}

/// The durable record of a new or forked agent before its provider session
/// exists: the spawn that re-issues its first prompt if the host dies first.
fn startup_reservation(
    start: &AgentStartPayload,
    first_input: &SendMessagePayload,
    fork_from_session_id: Option<&SessionId>,
    cost_hint: Option<SpawnCostHint>,
    session_settings: &SessionSettingsValues,
    resolved_spawn_config: &customization::ResolvedSpawnConfig,
) -> crate::store::session::StartupReservation {
    let access_mode = resolved_spawn_config.access_mode;
    let params = match fork_from_session_id {
        Some(from_session_id) => protocol::SpawnAgentParams::Fork {
            from_session_id: from_session_id.clone(),
            prompt: first_input.message.clone(),
            images: first_input.images.clone(),
            access_mode: Some(access_mode),
        },
        None => protocol::SpawnAgentParams::New {
            workspace_roots: start.workspace_roots.clone(),
            prompt: first_input.message.clone(),
            images: first_input.images.clone(),
            backend_kind: start.backend_kind,
            launch_profile_id: start.launch_profile_id.clone(),
            cost_hint,
            access_mode,
            session_settings: Some(session_settings.clone()),
        },
    };
    crate::store::session::StartupReservation {
        owner: start.owner.clone(),
        input_origin: first_input.origin.clone(),
        swarm_membership: start.swarm_membership.clone(),
        agent_id: start.agent_id.clone(),
        spawn: protocol::SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: Some(start.name.clone()),
            custom_agent_id: start.custom_agent_id.clone(),
            parent_agent_id: start.parent_agent_id.clone(),
            project_id: start.project_id.clone(),
            params,
        },
        origin: start.origin,
        workflow: start.workflow.clone(),
        restorable: start.origin != AgentOrigin::BackendNative
            && resolved_spawn_config.is_rebuilt_by_resume(),
        turn_recovery: None,
        queued_messages: Vec::new(),
    }
}

/// Rebuild a queue entry from a payload the backend handed back with
/// `SendOutcome::Busy`, so it can be requeued at the front.
fn queued_entry_from_send_payload(payload: SendMessagePayload) -> QueuedMessageEntry {
    QueuedMessageEntry {
        queued_for_project_move: false,
        id: QueuedMessageId(Uuid::new_v4().to_string()),
        message: payload.message,
        images: payload.images.unwrap_or_default(),
        origin: payload.origin,
    }
}

async fn notify_review_bundle_consumed(
    review_registry: &ReviewRegistryHandle,
    review_id: protocol::ReviewId,
    target_agent_id: &AgentId,
) {
    tracing::debug!(
        review_id = %review_id,
        target_agent_id = %target_agent_id,
        "notifying review bundle consumed"
    );
    match review_registry
        .bundle_consumed(review_id.clone(), target_agent_id.clone(), now_ms())
        .await
    {
        Ok(()) => {
            tracing::info!(
                review_id = %review_id,
                target_agent_id = %target_agent_id,
                "notified review bundle consumed"
            );
        }
        Err(error) => {
            tracing::warn!(
                review_id = %review_id,
                target_agent_id = %target_agent_id,
                error_len = error.len(),
                "failed to notify review bundle consumed"
            );
            let message = format!(
                "failed to mark review bundle consumed by agent {}: {}",
                target_agent_id, error
            );
            if let Err(report_error) = review_registry
                .internal_error(review_id.clone(), message, ReviewErrorContext::Submit)
                .await
            {
                tracing::warn!(
                    review_id = %review_id,
                    target_agent_id = %target_agent_id,
                    error_len = report_error.len(),
                    "failed to surface review bundle consumption error"
                );
            }
        }
    }
}

async fn emit_unknown_queued_message_error(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    queued_message_id: &QueuedMessageId,
) {
    let payload = AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: format!("unknown queued message id {}", queued_message_id),
        fatal: false,
    };
    append_event(
        canonical_stream,
        event_log,
        subscribers,
        FrameKind::AgentError,
        &payload,
    )
    .await;
}

async fn emit_uneditable_queued_message_error(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    queued_message_id: &QueuedMessageId,
) {
    let payload = AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Unsupported,
        message: format!(
            "supervisor-origin queued message {} cannot be edited",
            queued_message_id
        ),
        fatal: false,
    };
    append_event(
        canonical_stream,
        event_log,
        subscribers,
        FrameKind::AgentError,
        &payload,
    )
    .await;
}

async fn persist_agent_session(
    session_store: &Arc<SessionStoreHandle>,
    session_id: &SessionId,
    parent_session_id: Option<SessionId>,
    current_start: &AgentStartPayload,
    current_session_settings: &SessionSettingsValues,
    resolved_spawn_config: &customization::ResolvedSpawnConfig,
    pending_alias: &mut Option<InitialAgentAlias>,
) -> Result<Option<SessionRestoreState>, String> {
    let session = BackendSession {
        id: session_id.clone(),
        backend_kind: current_start.backend_kind,
        workspace_roots: current_start.workspace_roots.clone(),
        title: None,
        token_count: None,
        created_at_ms: Some(current_start.created_at_ms),
        updated_at_ms: Some(current_start.created_at_ms),
        resumable: current_start.origin != AgentOrigin::BackendNative
            && crate::backend::session_is_resumable(
                current_start.backend_kind,
                session_id,
                &current_start.workspace_roots,
                resolved_spawn_config,
            ),
    };

    {
        let store = session_store.as_ref();
        store
            .upsert_owned_backend_session(
                &session,
                parent_session_id,
                current_start.project_id.clone(),
                current_start.custom_agent_id.clone(),
                current_start.launch_profile_id.clone(),
                current_start.swarm_membership.clone(),
            )
            .await?;
        let saved_session = session_id.clone();
        let permissions = current_start.tyde_permissions;
        let owner = current_start.owner.clone();
        let source = match crate::backend::token_usage_tracking_mode(current_start.backend_kind) {
            TokenUsageTrackingMode::Messages => {
                crate::store::session::TaskAccountingSource::CanonicalMessages
            }
            TokenUsageTrackingMode::ModelRequests => {
                crate::store::session::TaskAccountingSource::NativeAbsolute
            }
        };
        run_session_store_io(session_store, move |store| {
            let record = store
                .get_result(&saved_session)?
                .ok_or_else(|| "Task accounting session is missing".to_owned())?;
            if record
                .task_accounting_source
                .is_some_and(|saved| saved != source)
            {
                return Err("Stored task accounting source does not match this session".to_owned());
            }
            store.update(&saved_session, |record| {
                record.tyde_permissions = permissions;
                record.owner = owner;
                record.task_accounting_source = Some(source);
            })
        })
        .await?;
        store
            .set_access_mode(session_id, resolved_spawn_config.access_mode)
            .await?;
        store
            .set_session_settings(session_id, current_session_settings.clone())
            .await?;
        if let Some(alias) = pending_alias.take() {
            match alias.persistence {
                InitialAgentAliasPersistence::GeneratedIfNoUserAlias => {
                    let _ = store
                        .set_generated_alias_if_no_user_alias(session_id, alias.name)
                        .await?;
                }
                InitialAgentAliasPersistence::User => {
                    store.set_user_alias(session_id, alias.name).await?;
                }
            }
        }
    }

    // Only a session that can actually be resumed earns a marker. Marking one
    // that cannot means the next launch reconstructs it through the resume
    // path, which rejects it and leaves the user a failed card to dismiss on
    // every start. The same argument excludes a configuration resume cannot
    // rebuild: an AI reviewer would come back as a plain user agent with none
    // of its restrictions, which is worse than not coming back at all.
    Ok(
        (session.resumable && resolved_spawn_config.is_rebuilt_by_resume()).then(|| {
            SessionRestoreState {
                agent_id: Some(current_start.agent_id.clone()),
                origin: current_start.origin,
                workflow: current_start.workflow.clone(),
            }
        }),
    )
}

async fn append_event<T: serde::Serialize>(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    kind: FrameKind,
    payload: &T,
) {
    let event = replay_envelope(canonical_stream, event_log.len() as u64, kind, payload);
    event_log.push(event.clone());
    broadcast_event(subscribers, &event);
}

/// Close a background card the backend no longer owns.
///
/// A backend that reports `NotTracked` is saying the command behind this card
/// is gone. Nothing is left to report it finished, so without this the card
/// stays open for the rest of the session and its row sits in the in-flight
/// tray as "Running" with a stop button that can never do anything — which is
/// exactly the state the user presses the stop button to get out of.
///
/// `active_background_progress` is the same state that puts the row there, and
/// it is cleared by the card's completion, so a card that is already closed is
/// left alone rather than completed twice. A backend that failed to *stop* a
/// live command reports `Failed` instead and keeps its card, because that
/// command may well still be running.
#[allow(clippy::too_many_arguments)]
async fn close_untracked_background_card(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    completed_tool_call_ids: &mut HashSet<String>,
    open_tool_call_ids: &mut HashSet<String>,
    open_tool_requests: &mut HashMap<String, protocol::ToolRequest>,
    tool_call_id: &str,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(close_untracked_background_card_unboxed(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        completed_tool_call_ids,
        open_tool_call_ids,
        open_tool_requests,
        tool_call_id,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn close_untracked_background_card_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    completed_tool_call_ids: &mut HashSet<String>,
    open_tool_call_ids: &mut HashSet<String>,
    open_tool_requests: &mut HashMap<String, protocol::ToolRequest>,
    tool_call_id: &str,
) {
    if !replay_state
        .active_background_progress
        .contains_key(tool_call_id)
    {
        return;
    }
    tracing::info!(
        tool_call_id,
        "closing a background card the backend no longer tracks"
    );
    append_chat_event(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        &ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
            tool_call_id: tool_call_id.to_owned(),
            outcome: protocol::ToolExecutionOutcome::Cancelled {
                message: "Background command is no longer running".to_owned(),
            },
        }),
    )
    .await;
    // The same bookkeeping a provider-sent completion does, or the actor still
    // believes this card is open and closes it a second time when the backend
    // exits. A background command's card is never an ask/plan/await card, so
    // the response-pending sets cannot hold it.
    completed_tool_call_ids.insert(tool_call_id.to_owned());
    open_tool_call_ids.remove(tool_call_id);
    open_tool_requests.remove(tool_call_id);
}

struct BackendRestartTypingContext<'a> {
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
    replay_state: &'a mut AgentReplayState,
    status_handle: &'a registry::AgentStatusHandle,
}

/// Stop and Close stay held, so their normal handling still runs once the
/// restart settles; this only tells the restart to stop waiting for them.
/// A Stop held during a restart already took effect by cancelling it, and the
/// backend it would reach now is idle.
fn answer_interrupts_consumed_by_cancelled_restart(held_commands: &mut VecDeque<AgentCommand>) {
    for command in std::mem::take(held_commands) {
        match command {
            AgentCommand::Interrupt { reply } => {
                let _ = reply.send(InterruptOutcome::Interrupted);
            }
            command => held_commands.push_back(command),
        }
    }
}

fn request_backend_restart_cancel(movement: &PendingAgentProjectMove, command: &AgentCommand) {
    let requested = match command {
        AgentCommand::Close { .. } => BackendRestartCancel::Abandon,
        AgentCommand::Interrupt { .. } => BackendRestartCancel::Restore,
        _ => return,
    };
    if movement.restart_typing_published {
        movement.restart_cancel.send_if_modified(|current| {
            let raised = requested > *current;
            if raised {
                *current = requested;
            }
            raised
        });
    }
}

async fn publish_backend_restart_typing(context: BackendRestartTypingContext<'_>, typing: bool) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(publish_backend_restart_typing_unboxed(context, typing)).await
}

async fn publish_backend_restart_typing_unboxed(
    context: BackendRestartTypingContext<'_>,
    typing: bool,
) {
    append_chat_event(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        context.replay_state,
        &ChatEvent::TypingStatusChanged(typing),
    )
    .await;
    context
        .status_handle
        .update(|status| {
            status.is_thinking = typing;
            status.turn_completed = !typing;
            status.activity_counter = status.activity_counter.saturating_add(1);
        })
        .await;
}

async fn append_chat_event(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    event: &ChatEvent,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(append_chat_event_unboxed(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        event,
    ))
    .await
}

async fn append_chat_event_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    event: &ChatEvent,
) {
    let _ = append_chat_event_with_transcript_metadata(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        None,
        event,
    )
    .await;
}

async fn snapshot_viewed_image(
    event: &mut ChatEvent,
    requests: &HashMap<String, protocol::ToolRequest>,
    workspace_roots: &[String],
) {
    let ChatEvent::ToolExecutionCompleted(completion) = event else {
        return;
    };
    let ToolExecutionOutcome::Succeeded {
        result:
            ToolExecutionResult::ViewImage {
                image,
                preview_error,
            },
    } = &mut completion.outcome
    else {
        return;
    };
    if image.is_some() || preview_error.is_some() {
        return;
    }
    let Some(protocol::ToolRequest {
        tool_type: ToolRequestType::ViewImage { path },
        ..
    }) = requests.get(&completion.tool_call_id)
    else {
        *preview_error = Some("The image path was not available for this tool call.".to_owned());
        return;
    };
    tracing::debug!(tool_call_id = %completion.tool_call_id, path, "Capturing viewed image for remote clients");
    match read_viewed_image(path, workspace_roots).await {
        Ok(preview) => *image = Some(preview),
        Err(error) => {
            tracing::warn!(tool_call_id = %completion.tool_call_id, path, %error, "Viewed image preview unavailable");
            *preview_error = Some(error);
        }
    }
}

async fn read_viewed_image(
    path: &str,
    workspace_roots: &[String],
) -> Result<protocol::ImageData, String> {
    use base64::Engine;
    use tokio::io::AsyncReadExt;

    let path = std::path::Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let root = workspace_roots
            .first()
            .ok_or("The image's workspace is unavailable.")?;
        std::path::Path::new(root).join(path)
    };
    let metadata = tokio::fs::metadata(&absolute)
        .await
        .map_err(|error| format!("Could not read the image on the server: {error}"))?;
    if !metadata.is_file() {
        return Err("The image path is not a regular file.".to_owned());
    }
    let limit = crate::project_stream::BINARY_PREVIEW_LIMIT_BYTES;
    if metadata.len() > limit {
        return Err("The image exceeds the 8 MiB inline preview limit.".to_owned());
    }
    let file = tokio::fs::File::open(&absolute)
        .await
        .map_err(|error| format!("Could not open the image on the server: {error}"))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("Could not read the image on the server: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err("The image exceeds the 8 MiB inline preview limit.".to_owned());
    }
    let media_type = crate::project_stream::sniff_binary_mime(&bytes)
        .filter(|mime| mime.starts_with("image/"))
        .ok_or("The file is not a supported image preview format.")?;
    Ok(protocol::ImageData {
        media_type: media_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

fn project_native_progress_backend(event: &mut ChatEvent, backend_kind: BackendKind) {
    if let ChatEvent::ToolProgress(progress) = event
        && let protocol::ToolProgressUpdate::SubAgent(subagent) = &mut progress.update
    {
        // Native relays inherit this exact backend in Host::spawn_backend_native_subagent.
        subagent.backend_kind = Some(backend_kind);
    }
}

async fn append_backend_chat_event(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    backend_kind: BackendKind,
    events: &EventStream,
    event: &ChatEvent,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(append_backend_chat_event_unboxed(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        backend_kind,
        events,
        event,
    ))
    .await
}

async fn append_backend_chat_event_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    backend_kind: BackendKind,
    events: &EventStream,
    event: &ChatEvent,
) {
    let _ = append_chat_event_with_transcript_metadata(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        Some((backend_kind, events)),
        event,
    )
    .await;
}

async fn append_chat_event_with_transcript_metadata(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    transcript_metadata: Option<(BackendKind, &EventStream)>,
    event: &ChatEvent,
) -> Result<(), String> {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(append_chat_event_with_transcript_metadata_unboxed(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        transcript_metadata,
        event,
    ))
    .await
}

async fn append_chat_event_with_transcript_metadata_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    transcript_metadata: Option<(BackendKind, &EventStream)>,
    event: &ChatEvent,
) -> Result<(), String> {
    if let Some(sampler) = event_log.response_sampler.as_mut() {
        sampler.observe(event);
    }
    let timing_changed = if let Some((store, session)) = event_log.timing_context.clone() {
        event_log.timing.observe(event, &store, &session).await
    } else {
        false
    };
    if timing_changed
        || matches!(
            event,
            ChatEvent::StreamEnd(_) | ChatEvent::MessageMetadataUpdated(_)
        )
        || matches!(event, ChatEvent::MessageAdded(message) if matches!(message.sender, MessageSender::Assistant { .. }))
    {
        archive_live_usage(canonical_stream, event_log, subscribers).await;
    }
    let projected = match event {
        ChatEvent::MessageAdded(message)
            if matches!(message.sender, MessageSender::User)
                && nonhuman_input_sender(message.origin.as_ref()).is_some() =>
        {
            let mut projected = event.clone();
            project_input_sender(&mut projected);
            std::borrow::Cow::Owned(projected)
        }
        _ => std::borrow::Cow::Borrowed(event),
    };
    let event = projected.as_ref();
    let replay_len_before = event_log.len();
    match event {
        ChatEvent::OperationCancelled(_) => replay_state.operation_cancelled = true,
        ChatEvent::TypingStatusChanged(true) => replay_state.operation_cancelled = false,
        _ => {}
    }
    record_chat_event_for_replay(canonical_stream, event_log, replay_state, event);
    let persistence = if event_log.len() == replay_len_before
        && replay_state.active_stream.is_some()
        && matches!(
            event,
            ChatEvent::ToolRequest(_) | ChatEvent::ToolExecutionCompleted(_)
        ) {
        journal_open_stream_tool_event(replay_state.journal.as_ref(), event).await
    } else if event_log.len() == replay_len_before
        && replay_state.active_stream.is_none()
        && matches!(event, ChatEvent::ToolProgress(_))
    {
        // The bounded in-memory replay log replaces progress snapshots in
        // place. The durable transcript is append-only, so persist the new
        // state as its own revision rather than mistaking an unchanged vector
        // length for "nothing happened". A revision intentionally has no
        // provider identity: several states of one tool share the provider's
        // tool id and must not deduplicate each other.
        let revision = replay_envelope(
            canonical_stream,
            event_log.len() as u64,
            FrameKind::ChatEvent,
            event,
        );
        journal_new_replay_records(
            replay_state.journal.as_ref(),
            std::slice::from_ref(&revision),
            0,
            HashMap::new(),
        )
        .await
    } else {
        let provider_identities =
            transcript_provider_identities(event_log, replay_len_before, transcript_metadata);
        journal_new_replay_records(
            replay_state.journal.as_ref(),
            event_log,
            replay_len_before,
            provider_identities,
        )
        .await
    };
    let result = match &persistence {
        Ok(Some(outcome)) if matches!(event, ChatEvent::AgentHandoff(_)) && outcome.unreadable_record => {
            Err("Handoff transcript contains an unreadable record; this receipt cannot replay after restart".to_owned())
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error.clone()),
    };
    broadcast_live_event(subscribers, FrameKind::ChatEvent, event).await;
    report_transcript_persistence(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        persistence,
    )
    .await;
    result
}

fn transcript_provider_identities(
    event_log: &[Envelope],
    start: usize,
    transcript_metadata: Option<(BackendKind, &EventStream)>,
) -> HashMap<u64, crate::store::transcript::ProviderEventIdentity> {
    let Some((backend_kind, events)) = transcript_metadata else {
        return HashMap::new();
    };
    event_log[start..]
        .iter()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
        .filter_map(|envelope| {
            let event = envelope.parse_payload::<ChatEvent>().ok()?;
            let metadata = events.transcript_metadata(&event);
            match (metadata.provider_session_id, metadata.provider_event_id) {
                (Some(provider_session_id), Some(event_id)) => Some((
                    envelope.seq,
                    crate::store::transcript::ProviderEventIdentity {
                        backend: format!("{backend_kind:?}").to_ascii_lowercase(),
                        provider_session_id: provider_session_id.0,
                        event_id,
                    },
                )),
                _ => None,
            }
        })
        .collect()
}

fn interrupted_retry_sequences<'a>(
    events: impl IntoIterator<Item = &'a ChatEvent>,
) -> Vec<protocol::RetrySequence> {
    let mut latest =
        indexmap::IndexMap::<protocol::RetrySequenceId, protocol::RetrySequence>::new();
    for event in events {
        if let ChatEvent::RetrySequenceUpdated(sequence) = event {
            let current = latest
                .entry(sequence.id.clone())
                .or_insert_with(|| sequence.clone());
            if sequence.revision > current.revision {
                *current = sequence.clone();
            }
        }
    }
    latest
        .into_values()
        .filter_map(|mut sequence| {
            if sequence.outcome != protocol::RetrySequenceOutcome::Reconnecting {
                return None;
            }
            sequence.revision += 1;
            sequence.outcome = protocol::RetrySequenceOutcome::Unresolved;
            Some(sequence)
        })
        .collect()
}

async fn seed_fork_transcript_history(
    store: &TranscriptStore,
    source_session_id: &SessionId,
    fork_session_id: &SessionId,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
) -> Result<(), String> {
    if !store.actor_io_enabled() {
        return Ok(());
    }
    let store_for_load = store.clone();
    let source_for_load = source_session_id.clone();
    let source_records = tokio::task::spawn_blocking(move || store_for_load.load(&source_for_load))
        .await
        .map_err(|error| format!("fork transcript load task failed: {error}"))??;
    let retry_updates =
        interrupted_retry_sequences(source_records.iter().map(|record| &record.event));
    let mut fork_records = Vec::new();
    for source in source_records.into_iter().filter(|record| {
        matches!(
            record.visibility,
            crate::store::transcript::TranscriptVisibility::Visible
                | crate::store::transcript::TranscriptVisibility::TimelineMarker
        )
    }) {
        let sequence = event_log.len() as u64;
        event_log.push(replay_envelope(
            canonical_stream,
            sequence,
            FrameKind::ChatEvent,
            &source.event,
        ));
        fork_records.push(crate::store::transcript::TranscriptRecord {
            logical_session_id: fork_session_id.clone(),
            sequence,
            event_id: format!("fork:{}:{}", source_session_id.0, source.event_id),
            visibility: source.visibility,
            accounting_scope: crate::store::transcript::TranscriptAccountingScope::InheritedContext,
            provider_identity: source.provider_identity,
            event: source.event,
            timestamp_ms: source.timestamp_ms,
        });
    }
    for sequence in retry_updates {
        let event_id = format!("fork-retry:{}:{}", sequence.id.0, sequence.revision);
        let event = ChatEvent::RetrySequenceUpdated(sequence);
        let sequence = event_log.len() as u64;
        event_log.push(replay_envelope(
            canonical_stream,
            sequence,
            FrameKind::ChatEvent,
            &event,
        ));
        fork_records.push(crate::store::transcript::TranscriptRecord {
            logical_session_id: fork_session_id.clone(),
            sequence,
            event_id,
            visibility: crate::store::transcript::TranscriptVisibility::Visible,
            accounting_scope: crate::store::transcript::TranscriptAccountingScope::InheritedContext,
            provider_identity: None,
            event,
            timestamp_ms: now_ms(),
        });
    }
    let store_for_write = store.clone();
    let fork_for_write = fork_session_id.clone();
    let journal = store.open_session(fork_session_id);
    tokio::task::spawn_blocking(move || {
        for record in &fork_records {
            journal.append_import_if_missing(record)?;
        }
        store_for_write.mark_authoritative(&fork_for_write)
    })
    .await
    .map_err(|error| format!("fork transcript write task failed: {error}"))?
}

async fn seed_existing_transcript_history(
    store: &TranscriptStore,
    session_id: &SessionId,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    mut accounting: Option<(&mut AgentActivityStatsTracker, &mut u64)>,
    project_history: bool,
) -> Result<(), String> {
    if !store.actor_io_enabled() {
        return Ok(());
    }
    let store_for_load = store.clone();
    let session_for_load = session_id.clone();
    let (records, damage) =
        tokio::task::spawn_blocking(move || store_for_load.load_accounting(&session_for_load))
            .await
            .map_err(|error| format!("resume transcript load task failed: {error}"))??;
    let retry_updates = if project_history {
        interrupted_retry_sequences(records.iter().map(|record| &record.event))
    } else {
        Vec::new()
    };
    let mut visible_tool_calls = HashSet::new();
    let mut open_stream_events = Vec::new();
    let mut active_text = String::new();
    for record in records {
        let inherited = record.accounting_scope
            == crate::store::transcript::TranscriptAccountingScope::InheritedContext;
        if let Some((tracker, source_seq)) = accounting.as_mut()
            && !inherited
            && matches!(
                record.visibility,
                crate::store::transcript::TranscriptVisibility::Visible
                    | crate::store::transcript::TranscriptVisibility::MessageAccountingBoundary
            )
        {
            if record.visibility
                == crate::store::transcript::TranscriptVisibility::MessageAccountingBoundary
                && !matches!(record.event, ChatEvent::TypingStatusChanged(false))
            {
                return Err("Saved message accounting boundary is invalid".to_owned());
            }
            let mut event = record.event.clone();
            strip_replayed_cumulative_token_usage(&mut event);
            match &event {
                ChatEvent::StreamStart(_) => active_text.clear(),
                ChatEvent::StreamDelta(delta) => active_text.push_str(&delta.text),
                _ => {}
            }
            tracker.observe_chat_event(&mut event, **source_seq, &active_text);
            **source_seq = source_seq.saturating_add(1);
        }
        if !project_history {
            continue;
        }
        match record.visibility {
            crate::store::transcript::TranscriptVisibility::Visible
            | crate::store::transcript::TranscriptVisibility::TimelineMarker => {
                match &record.event {
                    ChatEvent::ToolRequest(request) => {
                        visible_tool_calls.insert(request.tool_call_id.clone());
                    }
                    ChatEvent::ToolExecutionCompleted(completion) => {
                        visible_tool_calls.insert(completion.tool_call_id.clone());
                    }
                    _ => {}
                }
                event_log.push(replay_envelope(
                    canonical_stream,
                    event_log.len() as u64,
                    FrameKind::ChatEvent,
                    &record.event,
                ));
            }
            crate::store::transcript::TranscriptVisibility::OpenStreamToolEvent => {
                open_stream_events.push(record.event);
            }
            crate::store::transcript::TranscriptVisibility::InternalCompactionSeed
            | crate::store::transcript::TranscriptVisibility::ProviderMetadata
            | crate::store::transcript::TranscriptVisibility::MessageAccountingBoundary => {}
        }
    }
    if accounting.is_some() && damage != crate::store::transcript::JournalDamage::None {
        return Err(
            "Saved accounting journal is incomplete or contains an unreadable record".to_owned(),
        );
    }
    // The host stopped inside a response that never ended, so replay never
    // materialized the tool calls it had already issued. Publish them now, in
    // issue order, so the resume boundary sees every call the backend began.
    let interrupted_calls = open_stream_events
        .iter()
        .filter_map(|event| match event {
            ChatEvent::ToolRequest(request)
                if !visible_tool_calls.contains(&request.tool_call_id) =>
            {
                Some(request.tool_call_id.clone())
            }
            _ => None,
        })
        .collect::<HashSet<_>>();
    let mut interrupted_events = open_stream_events
        .into_iter()
        .filter(|event| match event {
            ChatEvent::ToolRequest(request) => interrupted_calls.contains(&request.tool_call_id),
            ChatEvent::ToolExecutionCompleted(completion) => {
                interrupted_calls.contains(&completion.tool_call_id)
            }
            _ => false,
        })
        .collect::<Vec<_>>();
    // A new backend process cannot attest to the old process's unfinished retry.
    interrupted_events.extend(
        retry_updates
            .into_iter()
            .map(ChatEvent::RetrySequenceUpdated),
    );
    if interrupted_events.is_empty() {
        return Ok(());
    }
    let start = event_log.len();
    for event in &interrupted_events {
        event_log.push(replay_envelope(
            canonical_stream,
            event_log.len() as u64,
            FrameKind::ChatEvent,
            event,
        ));
    }
    journal_new_replay_records(
        Some(&store.open_session(session_id)),
        event_log,
        start,
        HashMap::new(),
    )
    .await
    .map(|_| ())
}

async fn load_authoritative_completed_tool_call_ids(
    store: &TranscriptStore,
    session_id: &SessionId,
) -> HashSet<String> {
    if !store.actor_io_enabled() {
        return HashSet::new();
    }
    let store = store.clone();
    let session_id = session_id.clone();
    let records = match tokio::task::spawn_blocking(move || store.load(&session_id)).await {
        Ok(Ok(records)) => records,
        Ok(Err(error)) => {
            tracing::warn!(%error, "failed to load authoritative transcript dedupe state");
            return HashSet::new();
        }
        Err(error) => {
            tracing::warn!(%error, "authoritative transcript dedupe task failed");
            return HashSet::new();
        }
    };
    let mut completed_tool_call_ids = HashSet::new();
    for record in records {
        if let ChatEvent::ToolExecutionCompleted(completion) = &record.event {
            completed_tool_call_ids.insert(completion.tool_call_id.clone());
        }
    }
    completed_tool_call_ids
}

async fn journal_message_accounting_boundary(
    store: &TranscriptStore,
    session_id: &SessionId,
) -> Result<crate::store::transcript::TranscriptAppend, String> {
    let journal = store.open_session(session_id);
    let record = crate::store::transcript::TranscriptRecord {
        logical_session_id: session_id.clone(),
        sequence: 0,
        event_id: uuid::Uuid::new_v4().to_string(),
        visibility: crate::store::transcript::TranscriptVisibility::MessageAccountingBoundary,
        accounting_scope: crate::store::transcript::TranscriptAccountingScope::SessionOwn,
        provider_identity: None,
        event: ChatEvent::TypingStatusChanged(false),
        timestamp_ms: now_ms(),
    };
    let outcome = tokio::task::spawn_blocking(move || journal.append_live_records(vec![record]))
        .await
        .map_err(|error| format!("message accounting boundary write task failed: {error}"))??;
    if outcome.appended != 1 || outcome.unreadable_record {
        return Err("Cannot preserve a message accounting boundary in intact history".to_owned());
    }
    Ok(outcome)
}

/// Persist a tool event that replay is still holding inside an open response.
/// The response's end, or its discard, journals it again as history; this
/// hidden copy only matters when the host stops before either happens.
async fn journal_open_stream_tool_event(
    journal: Option<&Arc<SessionJournal>>,
    event: &ChatEvent,
) -> Result<Option<crate::store::transcript::TranscriptAppend>, String> {
    let Some(journal) = journal.cloned() else {
        return Ok(None);
    };
    let session_id = journal.session_id().clone();
    let record = crate::store::transcript::TranscriptRecord {
        logical_session_id: session_id.clone(),
        sequence: 0,
        event_id: uuid::Uuid::new_v4().to_string(),
        visibility: crate::store::transcript::TranscriptVisibility::OpenStreamToolEvent,
        accounting_scope: crate::store::transcript::TranscriptAccountingScope::SessionOwn,
        provider_identity: None,
        event: event.clone(),
        timestamp_ms: now_ms(),
    };
    match tokio::task::spawn_blocking(move || journal.append_live_records(vec![record])).await {
        Ok(Ok(outcome)) => Ok(Some(outcome)),
        Ok(Err(error)) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "failed to append open-response tool record"
            );
            Err(error)
        }
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "open-response tool persistence task failed"
            );
            Err(error.to_string())
        }
    }
}

async fn journal_new_replay_records(
    journal: Option<&Arc<SessionJournal>>,
    event_log: &[Envelope],
    start: usize,
    provider_identities: HashMap<u64, crate::store::transcript::ProviderEventIdentity>,
) -> Result<Option<crate::store::transcript::TranscriptAppend>, String> {
    let Some(journal) = journal.cloned() else {
        return Ok(None);
    };
    let session_id = journal.session_id().clone();
    let records = event_log[start..]
        .iter()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
        .filter_map(|envelope| {
            let event = envelope.parse_payload::<ChatEvent>().ok()?;
            let (event_id, visibility) = match &event {
                ChatEvent::ContextCompaction(marker) => (
                    marker.marker_id.0.clone(),
                    crate::store::transcript::TranscriptVisibility::TimelineMarker,
                ),
                _ => (
                    uuid::Uuid::new_v4().to_string(),
                    crate::store::transcript::TranscriptVisibility::Visible,
                ),
            };
            Some(crate::store::transcript::TranscriptRecord {
                logical_session_id: session_id.clone(),
                sequence: envelope.seq,
                event_id,
                visibility,
                accounting_scope: crate::store::transcript::TranscriptAccountingScope::SessionOwn,
                provider_identity: provider_identities.get(&envelope.seq).cloned(),
                event,
                timestamp_ms: now_ms(),
            })
        })
        .collect::<Vec<_>>();
    if records.is_empty() {
        return Ok(None);
    }
    let persistence =
        tokio::task::spawn_blocking(move || journal.append_live_records(records)).await;
    match persistence {
        Ok(Ok(outcome)) => Ok(Some(outcome)),
        Ok(Err(error)) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "failed to append materialized transcript record"
            );
            Err(error)
        }
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "transcript persistence task failed"
            );
            Err(error.to_string())
        }
    }
}

/// Tell the client when this agent's transcript stops being written.
///
/// A journal that cannot be appended to is invisible from the stream: the
/// agent keeps working and the UI keeps updating, and the loss only shows up
/// later as history that resumes short of where the work actually got to.
/// Reporting it as a non-fatal agent error puts it in front of someone while
/// the turn is still running. The latch means one report per outage, not one
/// per event.
async fn report_transcript_persistence(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    persistence: Result<Option<crate::store::transcript::TranscriptAppend>, String>,
) {
    let Some(agent_id) = replay_state.journal_agent_id.clone() else {
        return;
    };
    let accounting_loss = match &persistence {
        Err(_) => true,
        Ok(outcome) => outcome
            .as_ref()
            .is_some_and(|outcome| outcome.unreadable_record || outcome.discarded_bytes > 0),
    };
    if accounting_loss && event_log.message_accounting && !event_log.accounting_history_incomplete {
        event_log.accounting_history_incomplete = true;
        if let Some((store, session)) = event_log.timing_context.clone()
            && let Err(error) = store
                .update(&session, |record| {
                    record.accounting_history_incomplete = true
                })
                .await
        {
            event_log.accounting_storage_failed = true;
            append_event(canonical_stream, event_log, subscribers, FrameKind::AgentError, &AgentErrorPayload {
                agent_id: agent_id.clone(), code: AgentErrorCode::Internal, fatal: true,
                message: format!("Cannot preserve incomplete task-accounting coverage; agent stopped: {error}"),
            }).await;
        }
    }
    let outcome = match persistence {
        Err(error) => {
            if replay_state.journal_failed {
                return;
            }
            replay_state.journal_failed = true;
            report_agent_problem(
                canonical_stream,
                event_log,
                subscribers,
                &agent_id,
                format!(
                    "This agent's transcript is no longer being saved, so its history will be \
                     incomplete if the session is resumed. The agent itself is unaffected and is \
                     still running. Cause: {error}"
                ),
            )
            .await;
            return;
        }
        Ok(outcome) => outcome,
    };
    // A batch with nothing to write proves nothing about the journal, so it
    // must not read as recovery: a stream of deltas between two failed writes
    // would otherwise re-arm the latch and report the same outage again.
    let Some(outcome) = outcome.filter(|outcome| outcome.appended > 0) else {
        return;
    };
    if replay_state.journal_failed {
        replay_state.journal_failed = false;
        tracing::info!(
            stream = canonical_stream,
            "transcript persistence recovered"
        );
    }
    if replay_state.journal_history_loss_reported {
        return;
    }
    let lost = if outcome.unreadable_record {
        Some(
            "Part of this agent's saved history was written by a different build of Tyde and \
             cannot be read here, so its transcript ends earlier than the work does. Nothing has \
             been deleted, and a build that understands those records can still read them."
                .to_owned(),
        )
    } else if outcome.discarded_bytes > 0 {
        Some(format!(
            "The end of this agent's saved history was never finished being written — a full \
             disk or a crash mid-write — so {} unusable bytes were discarded to keep the rest \
             readable. History before that point is intact; anything after it was already lost.",
            outcome.discarded_bytes
        ))
    } else {
        None
    };
    if let Some(lost) = lost {
        replay_state.journal_history_loss_reported = true;
        report_agent_problem(canonical_stream, event_log, subscribers, &agent_id, lost).await;
    }
}

/// Put a non-fatal problem in front of whoever is watching this agent.
///
/// It goes into the replay log as well as the live broadcast, so a client that
/// attaches after the fact still sees it.
async fn report_agent_problem(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    message: String,
) {
    let payload = AgentErrorPayload {
        agent_id: agent_id.clone(),
        code: AgentErrorCode::Internal,
        message,
        fatal: false,
    };
    append_event(
        canonical_stream,
        event_log,
        subscribers,
        FrameKind::AgentError,
        &payload,
    )
    .await;
}

async fn mark_transcript_authoritative(store: &TranscriptStore, session_id: &SessionId) {
    if !store.actor_io_enabled() {
        return;
    }
    let session_id = session_id.clone();
    let store = store.clone();
    let persisted = tokio::task::spawn_blocking({
        let session_id = session_id.clone();
        move || store.mark_authoritative(&session_id)
    })
    .await;
    match persisted {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "failed to mark canonical transcript authoritative"
            );
        }
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                %error,
                "transcript authority persistence task failed"
            );
        }
    }
}

async fn persist_model_request_checkpoint(
    store: &SessionStoreHandle,
    session: &SessionId,
    usage: ModelRequestTokenUsage,
    agent_id: &AgentId,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
) {
    event_log.native_usage = Some(usage.clone());
    let accounting = event_log.accounting.clone();
    let id = session.clone();
    if let Err(error) = store
        .call(move |store| store.save_model_request_checkpoint(&id, &usage, &accounting))
        .await
    {
        event_log.accounting_history_incomplete = true;
        event_log.accounting_storage_failed = true;
        if let Err(coverage_error) = store
            .update(session, |record| {
                record.accounting_history_incomplete = true
            })
            .await
        {
            tracing::error!(
                error_bytes = coverage_error.len(),
                "native accounting coverage could not be saved"
            );
        }
        tracing::error!(
            error_bytes = error.len(),
            "model-request accounting persistence failed"
        );
        append_event(
            canonical_stream,
            event_log,
            subscribers,
            FrameKind::AgentError,
            &AgentErrorPayload {
                agent_id: agent_id.clone(),
                code: AgentErrorCode::Internal,
                fatal: true,
                message: "Task accounting could not be saved; agent stopped and restart coverage is incomplete."
                    .to_owned(),
            },
        )
        .await;
    }
}

async fn observe_timing_status(event_log: &mut AgentEventLog) {
    if let Some((store, session)) = event_log.timing_context.clone() {
        event_log.timing.observe_status(&store, &session).await;
    }
}

async fn archive_live_usage(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
) {
    let Some(start) = event_log
        .live_archive_start
        .as_ref()
        .map(|start| start.borrow().clone())
    else {
        return;
    };
    let (store, _) = event_log
        .timing_context
        .clone()
        .expect("native timing context exists before activation");
    let mut snapshot = agent_usage_snapshot_from_log(&start, event_log);
    snapshot.navigation = protocol::TaskUsageNavigation::Unavailable;
    if let Err(error) = store.save_task_usage_snapshot(snapshot).await {
        event_log.accounting_history_incomplete = true;
        event_log.accounting_storage_failed = true;
        append_event(
            canonical_stream,
            event_log,
            subscribers,
            FrameKind::AgentError,
            &AgentErrorPayload {
                agent_id: start.agent_id,
                code: AgentErrorCode::Internal,
                fatal: true,
                message: format!(
                    "Cannot preserve native task observations; agent stopped: {error}"
                ),
            },
        )
        .await;
    }
}

async fn publish_native_accounting(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    tracker: &AgentActivityStatsTracker,
) {
    upsert_activity_stats_snapshot(canonical_stream, event_log, subscribers, agent_id, tracker)
        .await;
    archive_live_usage(canonical_stream, event_log, subscribers).await;
}

fn observe_actor_chat(
    tracker: &mut AgentActivityStatsTracker,
    event_log: &mut AgentEventLog,
    event: &mut ChatEvent,
    source_seq: u64,
    text: &str,
) -> bool {
    let accounting = matches!(
        event,
        ChatEvent::MessageAdded(_)
            | ChatEvent::MessageMetadataUpdated(_)
            | ChatEvent::StreamEnd(_)
            | ChatEvent::StreamStart(_)
            | ChatEvent::TypingStatusChanged(_)
    );
    tracker.generation = tracker.generation.max(event_log.accounting.generation);
    if matches!(event, ChatEvent::TypingStatusChanged(true))
        && event_log.accounting.pending_submission
    {
        tracker.typing = true;
        event_log.accounting.pending_submission = false;
    }
    if matches!(event, ChatEvent::TypingStatusChanged(false)) {
        event_log.accounting.pending_submission = false;
    }
    let changed = tracker.observe_chat_event(event, source_seq, text);
    if accounting {
        event_log.own_usage = Some(tracker.usage_snapshot());
        let pending_submission = event_log.accounting.pending_submission;
        event_log.accounting = tracker.accounting_snapshot();
        event_log.accounting.pending_submission = pending_submission;
    }
    changed
}

fn observe_actor_accounting(
    tracker: &mut AgentActivityStatsTracker,
    event_log: &mut AgentEventLog,
    observe: impl FnOnce(&mut AgentActivityStatsTracker) -> bool,
) -> bool {
    tracker.generation = tracker.generation.max(event_log.accounting.generation);
    let changed = observe(tracker);
    event_log.own_usage = Some(tracker.usage_snapshot());
    let pending_submission = event_log.accounting.pending_submission;
    event_log.accounting = tracker.accounting_snapshot();
    event_log.accounting.pending_submission = pending_submission;
    changed
}

async fn upsert_activity_stats_snapshot(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    tracker: &AgentActivityStatsTracker,
) {
    event_log.accounting_history_incomplete |= tracker.accounting_restore_incomplete;
    let payload = AgentActivityStatsPayload {
        agent_id: agent_id.clone(),
        stats: tracker.snapshot(),
    };
    let value =
        serde_json::to_value(&payload).expect("failed to serialize AgentActivityStats payload");

    if let Some(snapshot) = event_log
        .entries
        .iter_mut()
        .find(|event| event.kind == FrameKind::AgentActivityStats)
    {
        snapshot.payload = value.clone();
    } else {
        event_log.push(Envelope {
            stream: protocol::StreamPath(canonical_stream.to_owned()),
            kind: FrameKind::AgentActivityStats,
            seq: event_log.len() as u64,
            payload: value.clone(),
        });
    }

    broadcast_live_event(subscribers, FrameKind::AgentActivityStats, &payload).await;
}

async fn flush_pending_agent_attaches(
    event_log: &AgentEventLog,
    replay_state: &AgentReplayState,
    latest_output: &mut AgentControlLatestOutput,
    slash_commands: Option<&protocol::SlashCommandCatalog>,
    subscribers: &mut Vec<Stream>,
    pending_attaches: &mut Vec<PendingAgentAttach>,
    status_handle: &registry::AgentStatusHandle,
) {
    let output = current_latest_output(latest_output, event_log)
        .expect("typed agent replay log must project latest output");
    let status = status_handle.snapshot().await;
    for attachment in std::mem::take(pending_attaches) {
        attach_subscriber_with_latest_output(
            event_log,
            replay_state,
            &output,
            &status,
            slash_commands,
            subscribers,
            attachment,
        );
    }
}

fn restart_continuation_message(children: &[AgentId]) -> String {
    let mut message = String::from(
        "Tyde restarted while you were working. Continue from where you stopped; if the task was already complete, say so briefly.",
    );
    if !children.is_empty() {
        let ids = children
            .iter()
            .map(|id| id.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        message.push_str(&format!(
            " Your child agents were restored with the same agent ids ({ids}): reuse them through tyde_list_agents and tyde_await_agents, and do not spawn replacements."
        ));
    }
    message.push_str(
        " Tools you called before the restart may already have completed even though their results were lost, so inspect results and current state before repeating any side effects. This is a host recovery notice, not a user answer or approval: if you were waiting on a user answer or approval, ask again and wait.",
    );
    message
}

enum InitialFollowUpDispatch {
    Sent,
    /// Not delivered; the restart continuation stays pending with its origin.
    Retained(SendMessagePayload),
    Terminated,
}

async fn send_initial_follow_up_or_park(
    input: SendMessagePayload,
    context: InitialFollowUpContext<'_>,
) -> InitialFollowUpDispatch {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(send_initial_follow_up_or_park_unboxed(input, context)).await
}

async fn queue_initial_follow_up(context: InitialFollowUpContext<'_>, input: SendMessagePayload) {
    let sequence = *context.next_queue_sequence;
    *context.next_queue_sequence = sequence.saturating_add(1);
    let entry = queued_entry_from_send_payload(input);
    let id = entry.id.clone();
    context
        .queue
        .push_front(SequencedQueuedMessage { sequence, entry });
    QueueAdmission {
        stream: context.canonical_stream,
        log: context.event_log,
        subscribers: context.subscribers,
        queue: context.queue,
        status: context.status_handle,
    }
    .accept(&id, &mut None)
    .await;
}

async fn send_initial_follow_up_or_park_unboxed(
    input: SendMessagePayload,
    context: InitialFollowUpContext<'_>,
) -> InitialFollowUpDispatch {
    let host_restart = input.origin == Some(MessageOrigin::HostRestart);
    let admission = context
        .status_handle
        .admit_dispatch(if host_restart {
            registry::DispatchClass::RestartContinuation
        } else {
            registry::DispatchClass::Turn
        })
        .await;
    if admission == registry::DispatchAdmission::Unrecorded {
        tracing::error!(
            agent_id = %context.current_start.agent_id,
            host_restart,
            "initial follow-up could not be recorded in flight; not sending it"
        );
        if host_restart {
            append_chat_event(
                context.canonical_stream,
                context.event_log,
                context.subscribers,
                context.replay_state,
                &ChatEvent::RestartRecovery {
                    phase: protocol::RestartRecoveryPhase::ContinuationFailed {
                        message: DELIVERY_REJECTED_UNRECORDED.to_owned(),
                    },
                },
            )
            .await;
            context.status_handle.abandon_restart_continuation();
        } else {
            append_event(
                context.canonical_stream,
                context.event_log,
                context.subscribers,
                FrameKind::AgentError,
                &unrecorded_input_rejected_payload(&context.current_start.agent_id),
            )
            .await;
        }
        context
            .status_handle
            .update(|status| {
                status.is_thinking = false;
                status.turn_completed = true;
                status.activity_counter = status.activity_counter.saturating_add(1);
            })
            .await;
        return InitialFollowUpDispatch::Sent;
    }
    if admission != registry::DispatchAdmission::Admitted {
        tracing::info!(
            agent_id = %context.current_start.agent_id,
            ?admission,
            "restart dispatch barrier held the initial follow-up"
        );
        if host_restart {
            return InitialFollowUpDispatch::Retained(input);
        }
        queue_initial_follow_up(context, input).await;
        return InitialFollowUpDispatch::Sent;
    }
    let restart_template = host_restart.then(|| input.clone());
    let input = if host_restart {
        SendMessagePayload {
            message: restart_continuation_message(&context.status_handle.restored_children()),
            ..input
        }
    } else {
        input
    };
    tracing::info!(
        agent_id = %context.current_start.agent_id,
        "dispatching initial resumed-session follow-up"
    );
    if !*context.in_turn {
        *context.idle_transition_armed = false;
    }
    *context.in_turn = true;
    match context
        .backend
        .as_ref()
        .expect("backend must exist after successful startup")
        .submit_with_accounting(
            AgentInput::SendMessage(input),
            &mut context.event_log.accounting,
        )
        .await
    {
        SendOutcome::Accepted => {
            // Controls already held before entry must not preempt its required
            // continuation when the old turn's idle event is observed.
            for held in context.held_controls.iter_mut() {
                held.release = HeldControlRelease::NextTurn { idle_seen: false };
            }
            *context.idle_transition_armed = false;
            tracing::info!(
                agent_id = %context.current_start.agent_id,
                held_controls = context.held_controls.len(),
                "initial resumed-session follow-up accepted by backend"
            );
            mark_agent_turn_active(context.status_handle).await;
            if host_restart {
                append_chat_event(
                    context.canonical_stream,
                    context.event_log,
                    context.subscribers,
                    context.replay_state,
                    &ChatEvent::RestartRecovery {
                        phase: protocol::RestartRecoveryPhase::Continuing,
                    },
                )
                .await;
                context.status_handle.restart_continuation_delivered();
            }
            return InitialFollowUpDispatch::Sent;
        }
        SendOutcome::Busy(input) => {
            mark_agent_turn_active(context.status_handle).await;
            if let Some(template) = restart_template {
                // The provider is running a turn of its own. The continuation
                // was not delivered, so it stays pending and is sent once
                // that turn ends.
                tracing::info!(
                    agent_id = %context.current_start.agent_id,
                    "backend busy; restart continuation retained until it is idle"
                );
                return InitialFollowUpDispatch::Retained(template);
            }
            if let AgentInput::SendMessage(payload) = input {
                tracing::info!(
                    agent_id = %context.current_start.agent_id,
                    "backend busy with a self-started turn; initial follow-up queued at front"
                );
                queue_initial_follow_up(context, payload).await;
            } else {
                tracing::error!(
                    agent_id = %context.current_start.agent_id,
                    "backend handed back a non-message input as Busy"
                );
            }
            return InitialFollowUpDispatch::Sent;
        }
        SendOutcome::Closed => {}
    }

    let payload = AgentErrorPayload {
        agent_id: context.current_start.agent_id.clone(),
        code: AgentErrorCode::Internal,
        message: "agent backend closed".to_owned(),
        fatal: true,
    };
    enter_terminal_failure(
        TerminalFailureContext {
            accepting_input: context.accepting_input,
            status_handle: context.status_handle,
            canonical_stream: context.canonical_stream,
            event_log: context.event_log,
            replay_state: context.replay_state,
            subscribers: context.subscribers,
            queue: context.queue,
            compaction: None,
        },
        &payload,
    )
    .await;
    flush_pending_agent_attaches(
        context.event_log,
        context.replay_state,
        context.latest_output,
        context.latest_slash_commands,
        context.subscribers,
        context.pending_attaches,
        context.status_handle,
    )
    .await;
    park_terminal_agent(
        context.session_store,
        context.transcript_store,
        context.current_session_id,
        context.pending_alias,
        context.current_start,
        context.start_tx,
        context.event_log,
        context.replay_state,
        context.latest_output,
        context.subscribers,
        context.pending_inputs,
        context.held_controls,
        context.rx,
        context.status_handle,
        context.accepted_human_inputs,
        context.project_moves,
    )
    .await;
    InitialFollowUpDispatch::Terminated
}

async fn terminalize_closed_queue_dispatch(context: QueueDispatchTerminalContext<'_>) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(terminalize_closed_queue_dispatch_unboxed(context)).await
}

async fn terminalize_closed_queue_dispatch_unboxed(context: QueueDispatchTerminalContext<'_>) {
    let payload = AgentErrorPayload {
        agent_id: context.current_start.agent_id.clone(),
        code: AgentErrorCode::BackendFailed,
        message: "agent backend closed while dispatching a queued message".to_owned(),
        fatal: true,
    };
    terminalize_live_activity(
        LiveActivityTerminalContext {
            status_handle: context.status_handle,
            canonical_stream: context.canonical_stream,
            event_log: context.event_log,
            replay_state: context.replay_state,
            subscribers: context.subscribers,
            open_tool_call_ids: context.open_tool_call_ids,
            pending_tool_response_ids: context.pending_tool_response_ids,
            active_agent_await_ids: context.active_agent_await_ids,
        },
        LiveActivityTerminalStatus::Failed,
        &payload.message,
    )
    .await;
    enter_terminal_failure(
        TerminalFailureContext {
            accepting_input: context.accepting_input,
            status_handle: context.status_handle,
            canonical_stream: context.canonical_stream,
            event_log: context.event_log,
            replay_state: context.replay_state,
            subscribers: context.subscribers,
            queue: context.queue,
            compaction: context.current_session_id.map(|session_id| {
                TerminalCompactionFailureContext {
                    flight: context.context_compaction,
                    session_store: context.session_store,
                    session_id,
                    start: &*context.current_start,
                    activity_stats: context.activity_stats,
                }
            }),
        },
        &payload,
    )
    .await;
    park_terminal_agent(
        context.session_store,
        context.transcript_store,
        context.current_session_id,
        context.pending_alias,
        context.current_start,
        context.start_tx,
        context.event_log,
        context.replay_state,
        context.latest_output,
        context.subscribers,
        context.pending_inputs,
        context.held_controls,
        context.rx,
        context.status_handle,
        context.accepted_human_inputs,
        context.project_moves,
    )
    .await;
}

// Goal reads and the slash-command set describe current provider state, even
// while transcript replay is gated. Discarding them with historical chat leaves
// resumed controls unsupported.
async fn restore_native_goal_snapshot(
    event: &BackendEvent,
    status_handle: &registry::AgentStatusHandle,
) -> bool {
    match event {
        BackendEvent::Chat(ChatEvent::GoalCapabilities(capabilities)) => {
            tracing::info!(
                ?capabilities,
                "restoring native goal capabilities during replay"
            );
            status_handle
                .update(|status| status.goal_capabilities = Some(capabilities.clone()))
                .await;
        }
        BackendEvent::Chat(ChatEvent::GoalChanged(goal)) => {
            tracing::info!(goal_status = ?goal.as_ref().map(|goal| goal.status), "restoring native goal state during replay");
            status_handle
                .update(|status| status.goal = goal.clone())
                .await;
        }
        BackendEvent::Chat(ChatEvent::SlashCommandsChanged(_)) => {}
        _ => return false,
    }
    true
}

/// The actor's copy of the backend's current slash-command set, handed to
/// every subscriber that attaches later. Kept outside the replay log so history
/// pages never carry a stale set that could overwrite the live one.
fn remember_slash_commands(latest: &mut Option<protocol::SlashCommandCatalog>, event: &ChatEvent) {
    if let ChatEvent::SlashCommandsChanged(catalog) = event {
        *latest = Some(catalog.clone());
    }
}

async fn restart_barrier_rejection(
    status_handle: &registry::AgentStatusHandle,
    class: registry::DispatchClass,
) -> Option<String> {
    match status_handle.admit_dispatch(class).await {
        registry::DispatchAdmission::Admitted => None,
        registry::DispatchAdmission::HostStopping => Some("Tyde is restarting".to_owned()),
        registry::DispatchAdmission::RecoveryPending => {
            Some(DELIVERY_REJECTED_RECOVERY_PENDING.to_owned())
        }
        registry::DispatchAdmission::Unrecorded => Some(DELIVERY_REJECTED_UNRECORDED.to_owned()),
    }
}

async fn mark_agent_turn_active(status_handle: &registry::AgentStatusHandle) {
    status_handle
        .update(|status| status.last_error = None)
        .await;
    status_handle
        .persist_recovery(Some(crate::store::session::TurnRecovery::InFlight))
        .await;
    mark_agent_work_pending(status_handle).await;
}

/// Shows accepted work as active without recording a turn in flight: the work
/// is only queued, so a restart must redeliver it rather than continue it.
async fn mark_agent_work_pending(status_handle: &registry::AgentStatusHandle) {
    status_handle
        .update(|status| {
            status.last_error = None;
            status.is_thinking = true;
            status.turn_completed = false;
            status.activity_counter = status.activity_counter.saturating_add(1);
            // A live turn is the thing a restored transcript was missing, and
            // it is where the supervisor's stall clock starts.
            status.restored_without_live_turn = false;
            status.turn_started_at = Some(Instant::now());
        })
        .await;
}

fn backend_turn_visibly_busy(backend_typing: bool, blocked_on_user: bool) -> bool {
    backend_typing || blocked_on_user
}

fn user_response_blocks_turn(request: &protocol::ToolRequestType) -> bool {
    matches!(
        request,
        protocol::ToolRequestType::AskUserQuestion {
            mode: protocol::UserQuestionMode::Blocking,
            ..
        } | protocol::ToolRequestType::ExitPlanMode { .. }
    )
}

fn record_agent_started(status: &mut registry::AgentStatus, is_resume: bool) {
    status.started = true;
    if is_resume {
        status.is_thinking = false;
        status.turn_completed = true;
        // Replayed history is not work this agent just did. Cleared by the
        // first live turn (see `mark_agent_turn_active`).
        status.restored_without_live_turn = true;
    }
    status.last_error = None;
    status.activity_counter = status.activity_counter.saturating_add(1);
}

async fn publish_resumed_agent_idle(
    status_handle: &registry::AgentStatusHandle,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(publish_resumed_agent_idle_unboxed(
        status_handle,
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
    ))
    .await
}

async fn publish_resumed_agent_idle_unboxed(
    status_handle: &registry::AgentStatusHandle,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
) {
    if status_handle.snapshot().await.is_active() {
        tracing::debug!("skipping resumed idle publication for an active turn");
        return;
    }
    status_handle
        .update(|status| {
            status.is_thinking = false;
            status.turn_completed = true;
            status.activity_counter = status.activity_counter.saturating_add(1);
        })
        .await;
    append_chat_event(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        &ChatEvent::TypingStatusChanged(false),
    )
    .await;
    replay_state.resume_history_settled_idle = true;
}

/// Ingest a backend event that arrived while the resume-replay gate is still
/// pending: update activity stats and record it into the event log via the
/// replay state, but never broadcast it to subscribers as a live event.
///
#[allow(clippy::too_many_arguments)]
fn ingest_gated_replay_event(
    event: &mut ChatEvent,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    active_stream_text: &mut String,
) {
    project_legacy_native_collaboration_event(event);
    match &*event {
        ChatEvent::StreamStart(_) | ChatEvent::StreamEnd(_) => active_stream_text.clear(),
        ChatEvent::StreamDelta(delta) => active_stream_text.push_str(&delta.text),
        _ => {}
    }
    record_chat_event_for_replay(canonical_stream, event_log, replay_state, &*event);
}

fn record_chat_event_for_replay(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    event: &ChatEvent,
) {
    match event {
        ChatEvent::StreamStart(start) => {
            if let Some(stream) = replay_state.active_stream.take() {
                tracing::warn!("replacing an unterminated response with a new StreamStart");
                push_stream_tool_events_to_replay_log(
                    canonical_stream,
                    event_log,
                    replay_state,
                    stream.tool_events,
                );
            }
            replay_state.active_stream = Some(ReplayActiveStream {
                start: start.clone(),
                text: String::new(),
                reasoning: String::new(),
                tool_events: Vec::new(),
            });
        }
        ChatEvent::StreamDelta(delta) => {
            if let Some(active) = replay_state.active_stream.as_mut() {
                active.text.push_str(&delta.text);
            } else {
                tracing::warn!("dropping StreamDelta without an active response");
            }
        }
        ChatEvent::StreamReasoningDelta(delta) => {
            if let Some(active) = replay_state.active_stream.as_mut() {
                active.reasoning.push_str(&delta.text);
            } else {
                tracing::warn!("dropping StreamReasoningDelta without an active response");
            }
        }
        ChatEvent::StreamEnd(data) => {
            let Some(stream) = replay_state.active_stream.take() else {
                tracing::warn!("recording StreamEnd without a preceding StreamStart");
                push_chat_event_to_replay_log(canonical_stream, event_log, event);
                return;
            };
            push_chat_event_to_replay_log(
                canonical_stream,
                event_log,
                &ChatEvent::StreamStart(stream.start),
            );
            if !stream.reasoning.is_empty() {
                push_chat_event_to_replay_log(
                    canonical_stream,
                    event_log,
                    &ChatEvent::StreamReasoningDelta(StreamTextDeltaData {
                        text: stream.reasoning,
                    }),
                );
            }
            if !stream.text.is_empty() {
                push_chat_event_to_replay_log(
                    canonical_stream,
                    event_log,
                    &ChatEvent::StreamDelta(StreamTextDeltaData { text: stream.text }),
                );
            }
            push_stream_tool_events_to_replay_log(
                canonical_stream,
                event_log,
                replay_state,
                stream.tool_events,
            );
            push_chat_event_to_replay_log(
                canonical_stream,
                event_log,
                &ChatEvent::StreamEnd(data.clone()),
            );
        }
        ChatEvent::MessageMetadataUpdated(update) => {
            push_chat_event_to_replay_log(
                canonical_stream,
                event_log,
                &ChatEvent::MessageMetadataUpdated(update.clone()),
            );
        }
        ChatEvent::ToolRequest(request) => {
            if matches!(
                request.tool_type,
                protocol::ToolRequestType::AskUserQuestion { .. }
            ) {
                if let Some(existing) = replay_state
                    .pending_user_questions
                    .iter_mut()
                    .find(|item| item.tool_call_id == request.tool_call_id)
                {
                    *existing = request.clone();
                } else {
                    replay_state.pending_user_questions.push(request.clone());
                }
            }
            if let Some(active) = replay_state.active_stream.as_mut() {
                active.tool_events.push(event.clone());
            } else {
                push_chat_event_to_replay_log(canonical_stream, event_log, event);
            }
        }
        ChatEvent::ToolExecutionCompleted(completion) => {
            replay_state
                .active_tool_progress
                .remove(&completion.tool_call_id);
            replay_state
                .active_background_progress
                .remove(&completion.tool_call_id);
            replay_state
                .pending_user_questions
                .retain(|request| request.tool_call_id != completion.tool_call_id);
            if let Some(active) = replay_state.active_stream.as_mut()
                && active.tool_events.iter().any(|buffered| {
                    matches!(
                        buffered,
                        ChatEvent::ToolRequest(request)
                            if request.tool_call_id == completion.tool_call_id
                    )
                })
            {
                active.tool_events.push(event.clone());
            } else {
                push_chat_event_to_replay_log(canonical_stream, event_log, event);
            }
        }
        ChatEvent::ToolProgress(data) => {
            let running = match &data.update {
                protocol::ToolProgressUpdate::SubAgent(state) => {
                    state.status == protocol::SubAgentProgressStatus::Running && !state.completed
                }
                protocol::ToolProgressUpdate::Workflow(state) => {
                    state.status == protocol::WorkflowRunStatus::Running
                }
                protocol::ToolProgressUpdate::AgentControl(state) => {
                    state.status == protocol::AgentControlProgressStatus::Running
                }
                protocol::ToolProgressUpdate::Other { .. } => true,
            };
            if running {
                replay_state
                    .active_tool_progress
                    .insert(data.tool_call_id.clone(), data.clone());
                if data.execution_mode == ToolExecutionMode::Background {
                    replay_state
                        .active_background_progress
                        .insert(data.tool_call_id.clone(), data.clone());
                }
            } else {
                // Both sets are otherwise only ever emptied by the tool's
                // completion, and background work reports its terminal snapshot
                // *after* that. Leaving the entry behind holds
                // `background_mutation_active` true for the rest of the session,
                // which defers every later compaction.
                replay_state.active_tool_progress.remove(&data.tool_call_id);
                replay_state
                    .active_background_progress
                    .remove(&data.tool_call_id);
            }
            if let Some(active) = replay_state.active_stream.as_mut() {
                let existing = active.tool_events.iter_mut().find(|buffered| {
                    matches!(
                        buffered,
                        ChatEvent::ToolProgress(progress)
                            if progress.tool_call_id == data.tool_call_id
                    )
                });
                if let Some(existing) = existing {
                    *existing = event.clone();
                } else {
                    active.tool_events.push(event.clone());
                }
            } else {
                coalesce_progress_into_replay_log(
                    canonical_stream,
                    event_log,
                    replay_state,
                    data.tool_call_id.clone(),
                    event,
                );
            }
        }
        ChatEvent::OperationCancelled(_) => {
            if let Some(stream) = replay_state.active_stream.take() {
                for tool_event in stream.tool_events {
                    push_chat_event_to_replay_log(canonical_stream, event_log, &tool_event);
                }
            }
            push_chat_event_to_replay_log(canonical_stream, event_log, event);
        }
        ChatEvent::TypingStatusChanged(typing) => {
            replay_state.typing = *typing;
            if *typing {
                replay_state.resume_history_settled_idle = false;
            } else if let Some(stream) = replay_state.active_stream.take() {
                tracing::warn!("discarding an unterminated response when the agent became idle");
                push_stream_tool_events_to_replay_log(
                    canonical_stream,
                    event_log,
                    replay_state,
                    stream.tool_events,
                );
            }
            push_chat_event_to_replay_log(canonical_stream, event_log, event);
        }
        // Session state, not transcript: the actor holds the latest set for
        // bootstrap, and a logged copy would resurface in history pages.
        ChatEvent::SlashCommandsChanged(_) => {}
        ChatEvent::TaskUpdate(tasks) => {
            replay_state.task_list = Some(tasks.clone());
            push_chat_event_to_replay_log(canonical_stream, event_log, event);
        }
        ChatEvent::AgentHandoff(_)
        | ChatEvent::RestartRecovery { .. }
        | ChatEvent::MessageAdded(_)
        | ChatEvent::GoalCapabilities(_)
        | ChatEvent::GoalChanged(_)
        | ChatEvent::GoalCompleted(_)
        | ChatEvent::RetrySequenceUpdated(_)
        | ChatEvent::RetryAttempt(_)
        | ChatEvent::Orchestration(_)
        | ChatEvent::ContextCompaction(_) => {
            push_chat_event_to_replay_log(canonical_stream, event_log, event);
        }
    }
}

/// Tool calls a response issued already reached live subscribers and the
/// journal, so they stay in history even when the response's text is
/// discarded; replay then shows the same calls a live client saw.
fn push_stream_tool_events_to_replay_log(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    tool_events: Vec<ChatEvent>,
) {
    for tool_event in tool_events {
        if let ChatEvent::ToolProgress(progress) = &tool_event {
            coalesce_progress_into_replay_log(
                canonical_stream,
                event_log,
                replay_state,
                progress.tool_call_id.clone(),
                &tool_event,
            );
        } else {
            push_chat_event_to_replay_log(canonical_stream, event_log, &tool_event);
        }
    }
}

/// Latest-wins coalescing for `ToolProgress`: at most one envelope per
/// tool_call_id is retained in the event_log, replaced in place so its
/// seq (and thus replay ordering relative to the tool's request and
/// completion) is preserved.
fn coalesce_progress_into_replay_log(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    tool_call_id: String,
    event: &ChatEvent,
) {
    if let Some(&index) = replay_state.progress_log_index.get(&tool_call_id) {
        let seq = event_log[index].seq;
        event_log.entries[index] =
            replay_envelope(canonical_stream, seq, FrameKind::ChatEvent, event);
    } else {
        replay_state
            .progress_log_index
            .insert(tool_call_id, event_log.len());
        push_chat_event_to_replay_log(canonical_stream, event_log, event);
    }
}

fn push_chat_event_to_replay_log(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    event: &ChatEvent,
) {
    let envelope = replay_envelope(
        canonical_stream,
        event_log.len() as u64,
        FrameKind::ChatEvent,
        event,
    );
    event_log.push_chat_event(envelope, event);
}

fn replay_log_latest_task_snapshot_is(
    event_log: &[Envelope],
    expected: &protocol::TaskList,
) -> bool {
    let expected = serde_json::to_value(expected).expect("serialize persisted task snapshot");
    event_log
        .iter()
        .rev()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
        .find_map(
            |envelope| match envelope.parse_payload::<ChatEvent>().ok()? {
                ChatEvent::TaskUpdate(tasks) => serde_json::to_value(tasks).ok(),
                _ => None,
            },
        )
        .is_some_and(|tasks| tasks == expected)
}

fn replay_envelope<T: serde::Serialize>(
    canonical_stream: &str,
    seq: u64,
    kind: FrameKind,
    payload: &T,
) -> Envelope {
    Envelope::from_payload(
        protocol::StreamPath(canonical_stream.to_owned()),
        kind,
        seq,
        payload,
    )
    .expect("failed to serialize protocol payload in agent actor")
}

fn output_events_since(
    event_log: &[Envelope],
    after_seq: Option<u64>,
    limit: usize,
) -> Vec<Envelope> {
    event_log
        .iter()
        .filter(|event| after_seq.is_none_or(|seq| event.seq > seq))
        .filter(|event| matches!(event.kind, FrameKind::ChatEvent | FrameKind::AgentError))
        .take(limit)
        .cloned()
        .collect()
}

fn current_latest_output(
    latest_output: &mut AgentControlLatestOutput,
    event_log: &[Envelope],
) -> Result<AgentControlOutput, String> {
    latest_output
        .observe_event_log(event_log)
        .map_err(|error| error.to_string())?;
    Ok(latest_output.output().clone())
}

fn activity_history_snapshot(
    event_log: &[Envelope],
    replay_state: Option<&AgentReplayState>,
    after_seq: Option<u64>,
    max_events: usize,
    max_bytes: usize,
) -> AgentActivityHistorySnapshot {
    let mut entries = Vec::new();
    for envelope in event_log {
        if after_seq.is_some_and(|seq| envelope.seq <= seq) {
            continue;
        }
        match envelope.kind {
            FrameKind::ChatEvent => {
                if let Ok(event) = serde_json::from_value::<ChatEvent>(envelope.payload.clone())
                    && let Some(rendered) = render_activity_chat_event(&event)
                {
                    entries.push((envelope.seq, rendered));
                }
            }
            FrameKind::AgentError => {
                if let Ok(error) =
                    serde_json::from_value::<AgentErrorPayload>(envelope.payload.clone())
                {
                    entries.push((
                        envelope.seq,
                        cap_activity_text(&format!("Agent error: {}", error.message), 1024),
                    ));
                }
            }
            _ => {}
        }
    }

    let mut active_stream_included = false;
    if let Some(replay_state) = replay_state {
        for (index, event) in replay_state.active_stream_events().into_iter().enumerate() {
            if let Some(rendered) = render_activity_chat_event(&event) {
                active_stream_included = true;
                entries.push((event_log.len() as u64 + index as u64, rendered));
            }
        }
    }

    let max_events = max_events.max(1);
    let max_bytes = max_bytes.max(1);
    if entries.len() > max_events {
        let start = entries.len() - max_events;
        entries.drain(0..start);
    }

    while rendered_activity_entries_len(&entries) > max_bytes && entries.len() > 1 {
        entries.remove(0);
    }

    let mut rendered = String::new();
    for (seq, line) in &entries {
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(&format!("[seq {seq}] {line}"));
    }

    AgentActivityHistorySnapshot {
        rendered,
        from_seq: entries.first().map(|(seq, _)| *seq),
        through_seq: entries.last().map(|(seq, _)| *seq),
        event_count: entries.len(),
        active_stream_included,
    }
}

fn agent_usage_snapshot_from_tracker(
    start: &AgentStartPayload,
    tracker: &AgentActivityStatsTracker,
    event_log: &mut AgentEventLog,
) -> AgentUsageSnapshot {
    let (usage, model) = tracker.usage_snapshot();
    let shared = matches!(
        &usage,
        TaskTokenUsageScope::Unavailable {
            reason: TaskTokenUsageUnavailableReason::SharedSessionAccounting
        }
    );
    AgentUsageSnapshot {
        accounting: {
            let mut accounting = tracker.accounting_snapshot();
            accounting.generation = accounting.generation.max(event_log.accounting.generation);
            complete_accounting_coverage(&mut accounting);
            accounting
        },
        observation: protocol::TaskUsageObservation::Live,
        native_usage: event_log.native_usage.clone(),
        timing: if shared {
            Default::default()
        } else {
            event_log.timing.snapshot()
        },
        navigation: protocol::TaskUsageNavigation::LiveAgent,
        parent_session_id: event_log.parent_session_id.clone(),
        start: start.clone(),
        usage: if event_log.accounting_history_incomplete && !shared {
            usage.with_incomplete_reason(
                TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete,
            )
        } else {
            usage
        },
        model,
    }
}

fn agent_usage_snapshot_from_log(
    start: &AgentStartPayload,
    event_log: &mut AgentEventLog,
) -> AgentUsageSnapshot {
    let (usage, model) = event_log.own_usage.clone().unwrap_or((
        TaskTokenUsageScope::Unavailable {
            reason: TaskTokenUsageUnavailableReason::NoAssistantTurnCompleted,
        },
        None,
    ));
    let shared = matches!(
        &usage,
        TaskTokenUsageScope::Unavailable {
            reason: TaskTokenUsageUnavailableReason::SharedSessionAccounting
        }
    );
    AgentUsageSnapshot {
        accounting: event_log.accounting.clone(),
        observation: protocol::TaskUsageObservation::Live,
        native_usage: event_log.native_usage.clone(),
        timing: if shared {
            Default::default()
        } else {
            event_log.timing.snapshot()
        },
        navigation: protocol::TaskUsageNavigation::LiveAgent,
        parent_session_id: event_log.parent_session_id.clone(),
        start: start.clone(),
        usage: if event_log.accounting_history_incomplete && !shared {
            usage.with_incomplete_reason(
                TaskTokenUsageUnavailableReason::AccountingHistoryIncomplete,
            )
        } else {
            usage
        },
        model,
    }
}

fn strip_replayed_cumulative_token_usage(event: &mut ChatEvent) {
    let token_usage = match event {
        ChatEvent::MessageAdded(message) => message.token_usage.as_mut(),
        ChatEvent::StreamEnd(data) => data.message.token_usage.as_mut(),
        ChatEvent::MessageMetadataUpdated(update) => update.token_usage.as_mut(),
        _ => None,
    };
    if let Some(token_usage) = token_usage {
        token_usage.cumulative = TokenUsageScope::Unavailable {
            reason: TokenUsageUnavailableReason::BackendDidNotReport,
        };
    }
}

fn rendered_activity_entries_len(entries: &[(u64, String)]) -> usize {
    entries
        .iter()
        .map(|(seq, line)| "[seq ] ".len() + seq.to_string().len() + line.len() + 1)
        .sum()
}

fn tool_request_label(tool_type: &ToolRequestType) -> &'static str {
    match tool_type {
        ToolRequestType::ModifyFile { .. } => "modify_file",
        ToolRequestType::RunCommand { .. } => "run_command",
        ToolRequestType::ReadFiles { .. } => "read_files",
        ToolRequestType::SearchTypes { .. } => "search_types",
        ToolRequestType::GetTypeDocs { .. } => "get_type_docs",
        ToolRequestType::AskUserQuestion { .. } => "ask_user_question",
        ToolRequestType::ExitPlanMode { .. } => "exit_plan_mode",
        ToolRequestType::AgentSpawn { .. } => "agent_spawn",
        ToolRequestType::GenerateImage { .. } => "generate_image",
        ToolRequestType::WebSearch { .. } => "web_search",
        ToolRequestType::ViewImage { .. } => "view_image",
        ToolRequestType::Sleep { .. } => "sleep",
        ToolRequestType::TydeSendAgentMessage { .. } => "tyde_send_agent_message",
        ToolRequestType::TydeAwaitAgents { .. } => "tyde_await_agents",
        ToolRequestType::Other { .. } => "other",
    }
}

fn render_activity_chat_event(event: &ChatEvent) -> Option<String> {
    match event {
        ChatEvent::MessageAdded(message) => {
            let sender = match &message.sender {
                MessageSender::User => "User",
                MessageSender::System => "System",
                MessageSender::Agent { .. } => "Agent",
                MessageSender::Warning => "Warning",
                MessageSender::Error => "Error",
                MessageSender::Assistant { .. } => "Assistant",
            };
            let mut parts = Vec::new();
            if !message.content.trim().is_empty() {
                parts.push(cap_activity_text(message.content.trim(), 1200));
            }
            if let Some(reasoning) = &message.reasoning
                && !reasoning.text.trim().is_empty()
            {
                parts.push(format!(
                    "reasoning: {}",
                    cap_activity_text(reasoning.text.trim(), 600)
                ));
            }
            if !message.tool_calls.is_empty() {
                let tool_names = message
                    .tool_calls
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                parts.push(format!("tool calls: {tool_names}"));
            }
            (!parts.is_empty()).then(|| format!("{sender}: {}", parts.join(" | ")))
        }
        ChatEvent::StreamStart(start) => {
            Some(format!("Assistant started streaming as {}", start.agent))
        }
        ChatEvent::StreamDelta(delta) => {
            let text = delta.text.trim();
            (!text.is_empty())
                .then(|| format!("Assistant streaming: {}", cap_activity_text(text, 1200)))
        }
        ChatEvent::StreamReasoningDelta(delta) => {
            let text = delta.text.trim();
            (!text.is_empty())
                .then(|| format!("Assistant reasoning: {}", cap_activity_text(text, 800)))
        }
        ChatEvent::StreamEnd(data) => {
            let text = data.message.content.trim();
            (!text.is_empty())
                .then(|| format!("Assistant finished: {}", cap_activity_text(text, 1200)))
        }
        ChatEvent::ToolRequest(request) => Some(format!(
            "Tool requested: {} [{}]",
            tool_request_label(&request.tool_type),
            request.tool_call_id
        )),
        ChatEvent::ToolProgress(progress) => {
            Some(format!("Tool progress: {}", progress.tool_call_id))
        }
        ChatEvent::ToolExecutionCompleted(completion) => Some(format!(
            "Tool {} {}",
            completion.tool_call_id,
            match &completion.outcome {
                ToolExecutionOutcome::Succeeded { .. } => "completed",
                ToolExecutionOutcome::Failed { .. } => "failed",
                ToolExecutionOutcome::Cancelled { .. } => "was cancelled",
            }
        )),
        ChatEvent::GoalCapabilities(_)
        | ChatEvent::GoalChanged(_)
        | ChatEvent::GoalCompleted(_)
        | ChatEvent::SlashCommandsChanged(_) => None,
        ChatEvent::TaskUpdate(tasks) => {
            let title = tasks.title.trim();
            if title.is_empty() {
                Some(format!(
                    "Task list updated with {} tasks",
                    tasks.tasks.len()
                ))
            } else {
                Some(format!(
                    "Task list updated: {}",
                    cap_activity_text(title, 300)
                ))
            }
        }
        ChatEvent::AgentHandoff(_) => Some("Created an independent agent handoff".to_owned()),
        ChatEvent::RestartRecovery { phase } => Some(phase.notice_text()),
        ChatEvent::OperationCancelled(cancelled) => Some(format!(
            "Operation cancelled: {}",
            cap_activity_text(&cancelled.message, 500)
        )),
        ChatEvent::RetrySequenceUpdated(_) => None,
        ChatEvent::RetryAttempt(retry) => Some(format!(
            "Retry attempt {}/{} after error: {}",
            retry.attempt,
            retry.max_retries,
            cap_activity_text(&retry.error, 500)
        )),
        ChatEvent::TypingStatusChanged(typing) => {
            Some(format!("Agent typing status changed: {typing}"))
        }
        ChatEvent::Orchestration(event) => Some(format!(
            "Orchestration {}: {}",
            event.agent_type,
            event.payload.kind()
        )),
        ChatEvent::ContextCompaction(event) => Some(format!(
            "Context compaction {:?}: {:?} ({:?})",
            event.method, event.status, event.mutation
        )),
        ChatEvent::MessageMetadataUpdated(_) => None,
    }
}

fn cap_activity_text(text: &str, max_chars: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

fn has_queued_review(queue: &VecDeque<SequencedQueuedMessage>) -> bool {
    queue.iter().any(|entry| {
        entry
            .origin
            .as_ref()
            .and_then(MessageOrigin::review_id)
            .is_some()
    })
}

fn admitted_queue_messages(
    queue: &VecDeque<SequencedQueuedMessage>,
) -> Result<Vec<QueuedMessageEntry>, String> {
    let snapshot = QueuedMessagesPayload {
        messages: queue.iter().map(|entry| entry.entry.clone()).collect(),
    };
    // Admission covers the actual snapshot, not an unrelated latest answer
    // or held replacement. Editing review text doesn't lift its queue budget.
    let (label, reserve) = if has_queued_review(queue) {
        ("Message queue with review feedback", HISTORY_PAGE_BYTES)
    } else {
        ("Message queue", 0)
    };
    crate::project_stream::ensure_json_payload_with_reserve(&snapshot, label, reserve)?;
    Ok(snapshot.messages)
}

async fn persist_admitted_queue(
    queue: &VecDeque<SequencedQueuedMessage>,
    status_handle: &registry::AgentStatusHandle,
) -> Result<(), String> {
    status_handle
        .persist_queued_messages(admitted_queue_messages(queue)?)
        .await
}

struct QueueAdmission<'a> {
    stream: &'a str,
    log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
    queue: &'a mut VecDeque<SequencedQueuedMessage>,
    status: &'a registry::AgentStatusHandle,
}

impl QueueAdmission<'_> {
    async fn accept(
        self,
        inserted_id: &QueuedMessageId,
        acknowledgement: &mut Option<DeliveryAcknowledgement<'_>>,
    ) -> bool {
        let Self {
            stream,
            log,
            subscribers,
            queue,
            status,
        } = self;
        if let Err(error) = persist_admitted_queue(queue, status).await {
            queue.retain(|queued| queued.entry.id != *inserted_id);
            tracing::warn!(
                error_len = error.len(),
                "Queue admission refused before durable custody"
            );
            let message = format!("The new prompt was not queued: {error}");
            if let Some(reply) = acknowledgement.take() {
                let _ = reply.send(Err(AgentDeliveryFailure::Rejected(message)));
            } else {
                let payload = AgentErrorPayload {
                    agent_id: status.agent_id().clone(),
                    code: AgentErrorCode::Internal,
                    message,
                    fatal: false,
                };
                append_event(stream, log, subscribers, FrameKind::AgentError, &payload).await;
            }
            return false;
        }
        publish_queued_messages_snapshot(stream, log, subscribers, queue, status).await;
        true
    }
}

async fn update_queued_messages_snapshot(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    queue: &VecDeque<SequencedQueuedMessage>,
    status_handle: &registry::AgentStatusHandle,
) {
    let messages = queue.iter().map(|queued| queued.entry.clone()).collect();
    if let Err(error) = status_handle.persist_queued_messages(messages).await {
        let message = format!("Cannot persist queued messages: {error}");
        status_handle
            .update(|status| status.last_error = Some(message.clone()))
            .await;
        append_event(
            canonical_stream,
            event_log,
            subscribers,
            FrameKind::AgentError,
            &AgentErrorPayload {
                agent_id: status_handle.agent_id().clone(),
                code: AgentErrorCode::Internal,
                fatal: false,
                message,
            },
        )
        .await;
    }
    publish_queued_messages_snapshot(
        canonical_stream,
        event_log,
        subscribers,
        queue,
        status_handle,
    )
    .await;
}

async fn publish_queued_messages_snapshot(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    queue: &VecDeque<SequencedQueuedMessage>,
    status_handle: &registry::AgentStatusHandle,
) {
    let queued = !queue.is_empty();
    status_handle
        .update(|status| status.has_queued_messages = queued)
        .await;
    let payload = QueuedMessagesPayload {
        messages: queue.iter().map(|queued| queued.entry.clone()).collect(),
    };
    let value =
        serde_json::to_value(&payload).expect("failed to serialize queued messages payload");

    if let Some(snapshot) = event_log
        .entries
        .iter_mut()
        .find(|event| event.kind == FrameKind::QueuedMessages)
    {
        snapshot.payload = value.clone();
    } else {
        event_log.push(Envelope {
            stream: protocol::StreamPath(canonical_stream.to_owned()),
            kind: FrameKind::QueuedMessages,
            seq: event_log.len() as u64,
            payload: value.clone(),
        });
    }

    broadcast_live_event(subscribers, FrameKind::QueuedMessages, &payload).await;
}

struct ContextCompactionDispatchContext<'a> {
    actor_tx: &'a mpsc::UnboundedSender<AgentCommand>,
    backend: &'a dyn BackendSender,
    session_store: &'a Arc<SessionStoreHandle>,
    transcript_store: &'a TranscriptStore,
    session_id: &'a SessionId,
    start: &'a AgentStartPayload,
    status_handle: &'a registry::AgentStatusHandle,
    current_session_settings: &'a SessionSettingsValues,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
    spawn_config: &'a BackendSpawnConfig,
    use_mock_backend: bool,
    capacity_tx: &'a HostCapacityTx,
    backend_storage: &'a crate::backend::BackendStorage,
    execution_scope: &'a ExecutionScope,
}

struct ContextCompactionDispatchReadiness<'a> {
    queue: &'a VecDeque<SequencedQueuedMessage>,
    in_turn: bool,
    replay_pending: bool,
    open_tool_call_ids: &'a HashSet<String>,
    pending_tool_response_ids: &'a HashSet<String>,
    background_mutation_active: bool,
}

struct ContextCompactionTerminalRecord {
    accepted: bool,
    mutation: CompactionMutation,
    method: Option<CompactionMethod>,
    metrics: CompactionMetrics,
    provider_session_id: Option<SessionId>,
    status: ContextCompactionTimelineStatus,
    message: Option<String>,
    trusted_post_context_tokens: Option<Option<u64>>,
}

#[allow(clippy::too_many_arguments)]
async fn record_context_compaction_terminal(
    flight: CompactionFlight,
    terminal: ContextCompactionTerminalRecord,
    session_store: &Arc<SessionStoreHandle>,
    session_id: &SessionId,
    start: &AgentStartPayload,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    subscribers: &mut Vec<Stream>,
    activity_stats: &mut AgentActivityStatsTracker,
    activity_event_seq: Option<&mut u64>,
) {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(record_context_compaction_terminal_unboxed(
        flight,
        terminal,
        session_store,
        session_id,
        start,
        canonical_stream,
        event_log,
        replay_state,
        subscribers,
        activity_stats,
        activity_event_seq,
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
async fn record_context_compaction_terminal_unboxed(
    mut flight: CompactionFlight,
    terminal: ContextCompactionTerminalRecord,
    session_store: &Arc<SessionStoreHandle>,
    session_id: &SessionId,
    start: &AgentStartPayload,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    replay_state: &mut AgentReplayState,
    subscribers: &mut Vec<Stream>,
    activity_stats: &mut AgentActivityStatsTracker,
    activity_event_seq: Option<&mut u64>,
) {
    if let Some(task) = flight.fallback_task.take() {
        task.abort();
    }
    if let Some(post_tokens) = terminal.trusted_post_context_tokens {
        let session_id = session_id.clone();
        if let Err(error) = run_session_store_io(session_store, move |store| {
            store.update(&session_id, |record| record.token_count = post_tokens)
        })
        .await
        {
            tracing::warn!(
                operation_id = %flight.operation_id.0,
                %error,
                "failed to persist post-compaction context token count"
            );
        }
    }

    let terminal_state = if terminal.status == ContextCompactionTimelineStatus::Completed {
        StoredCompactionState::Completed
    } else {
        StoredCompactionState::Failed
    };
    let persisted_session_id = session_id.clone();
    let persisted_operation_id = flight.operation_id.clone();
    let persisted_metrics = terminal.metrics.clone();
    let persisted_message = terminal.message.clone();
    let persisted_accepted = terminal.accepted;
    let persisted_mutation = terminal.mutation;
    let resolved_method = resolved_compaction_terminal_method(terminal.method, flight.method);
    let persisted_method = resolved_method;
    if let Err(error) = run_session_store_io(session_store, move |store| {
        store
            .finish_compaction_operation(
                &persisted_session_id,
                FinishCompactionOperation {
                    operation_id: persisted_operation_id,
                    state: terminal_state,
                    accepted: persisted_accepted,
                    mutation: persisted_mutation,
                    method: persisted_method,
                    metrics: persisted_metrics,
                    message: persisted_message,
                },
            )
            .map(|_| ())
    })
    .await
    {
        tracing::error!(
            operation_id = %flight.operation_id.0,
            %error,
            "failed to persist terminal context compaction state"
        );
    }

    let compaction_source_seq = activity_event_seq
        .as_deref()
        .copied()
        .unwrap_or_else(|| activity_stats.stats.source_through_seq.unwrap_or_default());
    let activity_stats_changed = terminal.status == ContextCompactionTimelineStatus::Completed
        && activity_stats.clear_current_context_usage(compaction_source_seq);
    if let Some(activity_event_seq) = activity_event_seq {
        *activity_event_seq = activity_event_seq.saturating_add(1);
    }
    if activity_stats_changed {
        upsert_activity_stats_snapshot(
            canonical_stream,
            event_log,
            subscribers,
            &start.agent_id,
            activity_stats,
        )
        .await;
    }

    let marker_method = resolved_method.unwrap_or(CompactionMethod::NativeRpc);
    let marker = ContextCompactionTimelineEvent {
        marker_id: CompactionObservationId(format!("operation:{}", flight.operation_id.0)),
        operation_id: Some(flight.operation_id.clone()),
        trigger: flight.trigger,
        method: marker_method,
        backend_kind: start.backend_kind,
        provider_session_id: terminal.provider_session_id,
        status: terminal.status,
        mutation: terminal.mutation,
        metrics: terminal.metrics.clone(),
        message: terminal.message.clone(),
        timestamp: now_ms(),
    };
    if let Some(sequence) = append_compaction_marker_once(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        &marker,
    )
    .await
    {
        persist_compaction_marker(replay_state.journal.as_ref(), session_id, sequence, &marker)
            .await;
    }
    upsert_context_compaction_snapshot(
        canonical_stream,
        event_log,
        subscribers,
        session_id,
        &ContextCompactionNotifyPayload {
            operation_id: flight.operation_id,
            agent_id: start.agent_id.clone(),
            logical_session_id: session_id.clone(),
            backend_kind: start.backend_kind,
            trigger: flight.trigger,
            method: Some(marker_method),
            status: if terminal.status == ContextCompactionTimelineStatus::Completed {
                ContextCompactionStatus::Completed
            } else {
                ContextCompactionStatus::Failed {
                    accepted: terminal.accepted,
                    mutation: terminal.mutation,
                }
            },
            provider_version: flight.provider_version,
            metrics: terminal.metrics,
            message: terminal.message,
        },
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn release_context_compaction_barrier(
    backend: &BackendHandle,
    queue: &mut VecDeque<SequencedQueuedMessage>,
    in_turn: &mut bool,
    idle_transition_armed: &mut bool,
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    agent_id: &AgentId,
    status_handle: &registry::AgentStatusHandle,
    review_registry: &ReviewRegistryHandle,
    dispatch_withheld: bool,
) -> QueuedMessageDispatchOutcome {
    if *in_turn || dispatch_withheld {
        return QueuedMessageDispatchOutcome::Empty;
    }
    dispatch_queued_message(QueuedMessageDispatchContext {
        backend,
        queue,
        in_turn,
        idle_transition_armed,
        canonical_stream,
        event_log,
        subscribers,
        agent_id,
        status_handle,
        review_registry,
    })
    .await
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueuedMessageDispatchOutcome {
    Empty,
    /// The restart dispatch barrier kept the queue in place.
    Held,
    Accepted,
    Busy,
    Closed,
}

struct QueuedMessageDispatchContext<'a> {
    backend: &'a BackendHandle,
    queue: &'a mut VecDeque<SequencedQueuedMessage>,
    in_turn: &'a mut bool,
    idle_transition_armed: &'a mut bool,
    canonical_stream: &'a str,
    event_log: &'a mut AgentEventLog,
    subscribers: &'a mut Vec<Stream>,
    agent_id: &'a AgentId,
    status_handle: &'a registry::AgentStatusHandle,
    review_registry: &'a ReviewRegistryHandle,
}

async fn dispatch_queued_message(
    context: QueuedMessageDispatchContext<'_>,
) -> QueuedMessageDispatchOutcome {
    if context.queue.is_empty() {
        return QueuedMessageDispatchOutcome::Empty;
    }
    if context
        .status_handle
        .admit_dispatch(registry::DispatchClass::Turn)
        .await
        != registry::DispatchAdmission::Admitted
    {
        return QueuedMessageDispatchOutcome::Held;
    }
    let Some(queued) = context.queue.pop_front() else {
        return QueuedMessageDispatchOutcome::Empty;
    };
    let review_id = queued
        .origin
        .as_ref()
        .and_then(MessageOrigin::review_id)
        .cloned();
    update_queued_messages_snapshot(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        context.queue,
        context.status_handle,
    )
    .await;
    *context.in_turn = true;
    *context.idle_transition_armed = false;
    match context
        .backend
        .submit_with_accounting(
            AgentInput::SendMessage(queued.clone().into_send_payload()),
            &mut context.event_log.accounting,
        )
        .await
    {
        SendOutcome::Accepted => {
            eprintln!(
                "TYDE RESUME QUEUE DISPATCH agent={} queued_message_id={}",
                context.agent_id, queued.id,
            );
            mark_agent_turn_active(context.status_handle).await;
            if let Some(review_id) = review_id {
                notify_review_bundle_consumed(context.review_registry, review_id, context.agent_id)
                    .await;
            }
            QueuedMessageDispatchOutcome::Accepted
        }
        SendOutcome::Busy(_) => {
            eprintln!(
                "TYDE RESUME QUEUE BUSY agent={} queued_message_id={}",
                context.agent_id, queued.id,
            );
            context.queue.push_front(queued);
            update_queued_messages_snapshot(
                context.canonical_stream,
                context.event_log,
                context.subscribers,
                context.queue,
                context.status_handle,
            )
            .await;
            mark_agent_turn_active(context.status_handle).await;
            QueuedMessageDispatchOutcome::Busy
        }
        SendOutcome::Closed => {
            *context.in_turn = false;
            eprintln!(
                "TYDE RESUME QUEUE CLOSED agent={} queued_message_id={}",
                context.agent_id, queued.id,
            );
            QueuedMessageDispatchOutcome::Closed
        }
    }
}

async fn begin_inline_context_fallback(
    context: &mut ContextCompactionDispatchContext<'_>,
    active: &mut CompactionFlight,
    capability: &crate::backend::BackendCompactionCapability,
    message: String,
) -> Result<(), String> {
    if active.fallback_task.is_some()
        || matches!(
            active.state,
            StoredCompactionState::FallbackPreparing | StoredCompactionState::FallbackCommitPending
        )
    {
        return Err("inline fallback is already in progress".to_owned());
    }
    if !context_compaction_fallback_allowed(active.trigger, capability) {
        return Err("supervisor fallback is disabled for an automatic-only backend".to_owned());
    }
    if !transcript_is_authoritative(context.transcript_store, context.session_id).await {
        return Err("inline fallback requires an authoritative transcript".to_owned());
    }

    let transcript_high_water = context.event_log.len() as u64;
    let activity_counter = context.status_handle.snapshot().await.activity_counter;
    let fallback_settings = context.current_session_settings.clone();
    let session_id = context.session_id.clone();
    let operation_id = active.operation_id.clone();
    run_session_store_io(context.session_store, move |store| {
        let mut record = store
            .compaction_operation(&session_id, &operation_id)
            .ok_or_else(|| {
                format!(
                    "missing compaction operation {} before fallback",
                    operation_id.0
                )
            })?;
        record.state = StoredCompactionState::FallbackPreparing;
        record.method = Some(CompactionMethod::InlineFallback);
        record.accepted = false;
        record.mutation = CompactionMutation::NotObserved;
        record.transcript_high_water = transcript_high_water;
        store.put_compaction_operation(&session_id, record)
    })
    .await
    .map_err(|error| format!("failed to persist fallback preparation frontier: {error}"))?;

    mark_inline_context_fallback_preparing(
        active,
        transcript_high_water,
        activity_counter,
        fallback_settings,
    );
    upsert_context_compaction_snapshot(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        context.session_id,
        &ContextCompactionNotifyPayload {
            operation_id: active.operation_id.clone(),
            agent_id: context.start.agent_id.clone(),
            logical_session_id: context.session_id.clone(),
            backend_kind: context.start.backend_kind,
            trigger: active.trigger,
            method: Some(CompactionMethod::InlineFallback),
            status: ContextCompactionStatus::Started {
                stage: CompactionStage::Finalizing,
            },
            provider_version: active.provider_version.clone(),
            metrics: CompactionMetrics::default(),
            message: Some(message),
        },
    )
    .await;
    let request = PrepareContextFallbackRequest {
        backend_kind: context.start.backend_kind,
        workspace_roots: context.start.workspace_roots.clone(),
        logical_session_id: context.session_id.clone(),
        transcript_store: context.transcript_store.clone(),
        transcript_high_water,
        requested_focus: active.focus.clone(),
        spawn_config: context.spawn_config.clone(),
        use_mock_backend: context.use_mock_backend,
        capacity_tx: context.capacity_tx.clone(),
        backend_storage: context.backend_storage.clone(),
    };
    let operation_id = active.operation_id.clone();
    let tx = context.actor_tx.clone();
    let scope = context.execution_scope.clone();
    active.fallback_task = Some(crate::backend::subprocess::spawn(async move {
        let result = scope.run(prepare_context_fallback(request)).await;
        let _ = tx.send(AgentCommand::ContextCompactionFallbackPrepared {
            operation_id,
            result,
        });
    }));
    Ok(())
}

async fn try_dispatch_context_compaction(
    mut context: ContextCompactionDispatchContext<'_>,
    flight: &mut Option<CompactionFlight>,
    readiness: ContextCompactionDispatchReadiness<'_>,
) {
    let Some(active) = flight.as_mut() else {
        return;
    };
    if !context_compaction_dispatch_is_safe(
        active,
        readiness.queue,
        readiness.in_turn,
        readiness.replay_pending,
        readiness.open_tool_call_ids,
        readiness.pending_tool_response_ids,
        readiness.background_mutation_active,
    ) {
        return;
    }
    if context
        .status_handle
        .admit_dispatch(registry::DispatchClass::Internal)
        .await
        != registry::DispatchAdmission::Admitted
    {
        return;
    }

    let capability = context.backend.compaction_capability();
    if active.route == protocol::RequestedCompactionRoute::InlineFallbackOnly {
        if let Err(error) = begin_inline_context_fallback(
            &mut context,
            active,
            &capability,
            "preparing built-in compaction for a backend without manual native compaction"
                .to_owned(),
        )
        .await
        {
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Err(error),
                });
        }
        return;
    }

    if let Some(method) = compaction_method_for_capability(&capability) {
        active.method = Some(method);
    }
    active.state = StoredCompactionState::NativeDispatchPossible;
    let session_id = context.session_id.clone();
    let operation_id = active.operation_id.clone();
    let durable_operation = run_session_store_io(context.session_store, move |store| {
        Ok(store.compaction_operation(&session_id, &operation_id))
    })
    .await;
    let mut record = match durable_operation {
        Ok(Some(record)) => record,
        Ok(None) => {
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Err(
                        "durable compaction operation disappeared before native dispatch"
                            .to_owned(),
                    ),
                });
            return;
        }
        Err(error) => {
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Err(format!("failed to read native dispatch frontier: {error}")),
                });
            return;
        }
    };
    match record.state {
        StoredCompactionState::Deferred => {
            record.state = StoredCompactionState::NativeDispatchPossible;
            record.method = active.method;
            let session_id = context.session_id.clone();
            if let Err(error) = run_session_store_io(context.session_store, move |store| {
                store.put_compaction_operation(&session_id, record)
            })
            .await
            {
                let _ = context
                    .actor_tx
                    .send(AgentCommand::ContextCompactionTerminal {
                        operation_id: active.operation_id.clone(),
                        result: Err(format!(
                            "failed to persist native dispatch frontier: {error}"
                        )),
                    });
                return;
            }
        }
        StoredCompactionState::NativeDispatchPossible => {}
        state => {
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Err(format!(
                        "durable compaction operation entered unexpected state {state:?} before native dispatch"
                    )),
                });
            return;
        }
    }

    upsert_context_compaction_snapshot(
        context.canonical_stream,
        context.event_log,
        context.subscribers,
        context.session_id,
        &ContextCompactionNotifyPayload {
            operation_id: active.operation_id.clone(),
            agent_id: context.start.agent_id.clone(),
            logical_session_id: context.session_id.clone(),
            backend_kind: context.start.backend_kind,
            trigger: active.trigger,
            method: None,
            status: ContextCompactionStatus::Started {
                stage: CompactionStage::Dispatching,
            },
            provider_version: active.provider_version.clone(),
            metrics: CompactionMetrics::default(),
            message: None,
        },
    )
    .await;

    let transcript_authoritative =
        transcript_is_authoritative(context.transcript_store, context.session_id).await;
    let request = crate::backend::BackendCompactionRequest {
        operation_id: active.operation_id.clone(),
        trigger: active.trigger,
        focus: active.focus.clone(),
        transcript_authoritative,
    };
    match context.backend.begin_compaction(request).await {
        crate::backend::BackendCompactionStart::Accepted(accepted) => {
            active.state = StoredCompactionState::NativeAccepted;
            active.terminal_taken = true;
            let session_id = context.session_id.clone();
            let operation_id = active.operation_id.clone();
            let accepted_persisted = run_session_store_io(context.session_store, move |store| {
                let mut record = store
                    .compaction_operation(&session_id, &operation_id)
                    .ok_or_else(|| {
                        format!(
                            "missing compaction operation {} after native acceptance",
                            operation_id.0
                        )
                    })?;
                record.state = StoredCompactionState::NativeAccepted;
                record.accepted = true;
                store.put_compaction_operation(&session_id, record)
            })
            .await;
            if let Err(error) = accepted_persisted {
                let _ = context
                    .actor_tx
                    .send(AgentCommand::ContextCompactionTerminal {
                        operation_id: active.operation_id.clone(),
                        result: Err(format!(
                            "failed to persist native acceptance frontier: {error}"
                        )),
                    });
                return;
            }
            let operation_id = accepted.operation_id;
            let tx = context.actor_tx.clone();
            crate::backend::subprocess::spawn(async move {
                let result = accepted.terminal.await.map_err(|_| {
                    "accepted backend compaction ended without a terminal result".to_owned()
                });
                let _ = tx.send(AgentCommand::ContextCompactionTerminal {
                    operation_id,
                    result,
                });
            });
        }
        crate::backend::BackendCompactionStart::Deferred { reason } => {
            active.state = StoredCompactionState::Deferred;
            upsert_context_compaction_snapshot(
                context.canonical_stream,
                context.event_log,
                context.subscribers,
                context.session_id,
                &ContextCompactionNotifyPayload {
                    operation_id: active.operation_id.clone(),
                    agent_id: context.start.agent_id.clone(),
                    logical_session_id: context.session_id.clone(),
                    backend_kind: context.start.backend_kind,
                    trigger: active.trigger,
                    method: None,
                    status: ContextCompactionStatus::Deferred {
                        stage: CompactionStage::WaitingForIdle,
                    },
                    provider_version: active.provider_version.clone(),
                    metrics: CompactionMetrics::default(),
                    message: Some(format!("backend deferred compaction: {reason:?}")),
                },
            )
            .await;
            arm_context_compaction_retry(active, context.actor_tx);
        }
        crate::backend::BackendCompactionStart::NotDispatched { reason } => {
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Err(format!("native compaction was not dispatched: {reason:?}")),
                });
        }
        crate::backend::BackendCompactionStart::DispatchUncertain(result) => {
            active.state = StoredCompactionState::NativeAccepted;
            active.terminal_taken = true;
            let _ = context
                .actor_tx
                .send(AgentCommand::ContextCompactionTerminal {
                    operation_id: active.operation_id.clone(),
                    result: Ok(*result),
                });
        }
    }
}

async fn upsert_context_compaction_snapshot(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    authoritative_logical_session_id: &SessionId,
    payload: &ContextCompactionNotifyPayload,
) {
    let mut payload = payload.clone();
    payload
        .logical_session_id
        .clone_from(authoritative_logical_session_id);
    let value =
        serde_json::to_value(&payload).expect("failed to serialize context compaction payload");
    if let Some(snapshot) = event_log
        .entries
        .iter_mut()
        .find(|event| event.kind == FrameKind::ContextCompactionNotify)
    {
        snapshot.payload = value;
    } else {
        event_log.push(Envelope {
            stream: protocol::StreamPath(canonical_stream.to_owned()),
            kind: FrameKind::ContextCompactionNotify,
            seq: event_log.len() as u64,
            payload: value,
        });
    }
    broadcast_live_event(subscribers, FrameKind::ContextCompactionNotify, &payload).await;
}

async fn upsert_context_compaction_capability(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    payload: &ContextCompactionCapabilityPayload,
) {
    let value =
        serde_json::to_value(payload).expect("failed to serialize compaction capability payload");
    if let Some(snapshot) = event_log
        .entries
        .iter_mut()
        .find(|event| event.kind == FrameKind::ContextCompactionCapability)
    {
        snapshot.payload = value;
    } else {
        event_log.push(Envelope {
            stream: protocol::StreamPath(canonical_stream.to_owned()),
            kind: FrameKind::ContextCompactionCapability,
            seq: event_log.len() as u64,
            payload: value,
        });
    }
    broadcast_live_event(subscribers, FrameKind::ContextCompactionCapability, payload).await;
}

async fn append_compaction_marker_once(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    marker: &ContextCompactionTimelineEvent,
) -> Option<u64> {
    // Keeps this future out of callers' poll frames, chiefly the agent actor's.
    Box::pin(append_compaction_marker_once_unboxed(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        marker,
    ))
    .await
}

async fn append_compaction_marker_once_unboxed(
    canonical_stream: &str,
    event_log: &mut AgentEventLog,
    subscribers: &mut Vec<Stream>,
    replay_state: &mut AgentReplayState,
    marker: &ContextCompactionTimelineEvent,
) -> Option<u64> {
    let existing_sequence = event_log.iter().find_map(|envelope| {
        (envelope.kind == FrameKind::ChatEvent
            && envelope
                .parse_payload::<ChatEvent>()
                .ok()
                .is_some_and(|event| {
                    matches!(
                        event,
                        ChatEvent::ContextCompaction(existing)
                            if existing.marker_id == marker.marker_id
                    )
                }))
        .then_some(envelope.seq)
    });
    if existing_sequence.is_some() {
        return existing_sequence;
    }
    let insertion_index = event_log.len();
    append_chat_event(
        canonical_stream,
        event_log,
        subscribers,
        replay_state,
        &ChatEvent::ContextCompaction(marker.clone()),
    )
    .await;
    event_log.get(insertion_index).map(|envelope| envelope.seq)
}

async fn persist_compaction_marker(
    journal: Option<&Arc<SessionJournal>>,
    session_id: &SessionId,
    sequence: u64,
    marker: &ContextCompactionTimelineEvent,
) {
    let Some(journal) = journal.cloned() else {
        return;
    };
    let record = crate::store::transcript::TranscriptRecord {
        logical_session_id: session_id.clone(),
        sequence,
        event_id: marker.marker_id.0.clone(),
        visibility: crate::store::transcript::TranscriptVisibility::TimelineMarker,
        accounting_scope: crate::store::transcript::TranscriptAccountingScope::SessionOwn,
        provider_identity: marker
            .provider_session_id
            .as_ref()
            .map(
                |provider_session_id| crate::store::transcript::ProviderEventIdentity {
                    backend: format!("{:?}", marker.backend_kind).to_ascii_lowercase(),
                    provider_session_id: provider_session_id.0.clone(),
                    event_id: marker.marker_id.0.clone(),
                },
            ),
        event: ChatEvent::ContextCompaction(marker.clone()),
        timestamp_ms: marker.timestamp,
    };
    let session_id = session_id.clone();
    let marker_id = marker.marker_id.0.clone();
    let persisted =
        tokio::task::spawn_blocking(move || journal.append_import_if_missing(&record).map(|_| ()))
            .await;
    match persisted {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(
                session_id = %session_id,
                marker_id = %marker_id,
                %error,
                "failed to persist compaction timeline marker"
            );
        }
        Err(error) => {
            tracing::warn!(
                session_id = %session_id,
                marker_id = %marker_id,
                %error,
                "compaction marker persistence task failed"
            );
        }
    }
}

async fn broadcast_live_event<T: serde::Serialize>(
    subscribers: &mut Vec<Stream>,
    kind: FrameKind,
    payload: &T,
) {
    let payload = serde_json::to_value(payload)
        .expect("failed to serialize live protocol payload in agent actor");
    let event = Envelope {
        stream: protocol::StreamPath(String::new()),
        kind,
        seq: 0,
        payload,
    };
    broadcast_event(subscribers, &event);
}

/// Every loop turn follows the backend event or command that may have changed
/// this agent's status, so checking at the top of the loop publishes each
/// activity edge after the events that caused it, in stream order. Attached
/// subscribers learn the starting value from `AgentBootstrap`.
async fn publish_activity_change(
    status_handle: &registry::AgentStatusHandle,
    published: &mut AgentActivity,
    subscribers: &mut Vec<Stream>,
) {
    let activity = status_handle.snapshot().await.activity();
    if *published == activity {
        return;
    }
    *published = activity;
    broadcast_live_event(
        subscribers,
        FrameKind::AgentActivityChanged,
        &protocol::AgentActivityChangedPayload { activity },
    )
    .await;
}

fn broadcast_event(subscribers: &mut Vec<Stream>, event: &Envelope) {
    let mut idx = 0;
    while idx < subscribers.len() {
        if subscribers[idx]
            .send_value(event.kind, event.payload.clone())
            .is_err()
        {
            subscribers.swap_remove(idx);
            continue;
        }
        idx += 1;
    }
}

// The queue and current snapshots can grow independently of the active
// reply. Keep each in the bootstrap when possible, otherwise deliver it on
// the same ordered stream before any live updates. Reserve the history marker.
fn allocate_agent_replay(
    bootstrap: &mut AgentBootstrapPayload,
    history_slot: &mut usize,
) -> (usize, Vec<AgentBootstrapEvent>) {
    let (mut used, limit) =
        crate::project_stream::json_payload_budget(bootstrap, "Agent bootstrap", 256)
            .expect("typed agent bootstrap must be serializable");
    let mut pages = Vec::new();
    let mut index = 0;
    while used > limit && index < *history_slot {
        if !matches!(
            bootstrap.events[index],
            AgentBootstrapEvent::QueuedMessages(_) | AgentBootstrapEvent::ChatEvent(_)
        ) {
            index += 1;
            continue;
        }
        let event = bootstrap.events.remove(index);
        *history_slot -= 1;
        used -= crate::project_stream::json_payload_budget(&event, "Replay snapshot", 0)
            .expect("typed replay snapshot must be serializable")
            .0;
        pages.push(event);
    }
    if used > limit {
        // The previous complete output and the new stream may each fit
        // separately. Keep the active stream's start, deltas and tools together.
        pages.extend(bootstrap.events.drain(*history_slot..));
    }
    (limit.saturating_sub(used), pages)
}

fn send_agent_replay(
    stream: &mut Stream,
    bootstrap: AgentBootstrapPayload,
    pages: Vec<AgentBootstrapEvent>,
) -> Result<(), String> {
    use crate::project_stream::ensure_json_payload_is_transportable;

    let payload = serde_json::to_value(bootstrap).expect("typed agent bootstrap");
    ensure_json_payload_is_transportable(&payload, "Agent bootstrap")?;
    let mut frames = Vec::new();
    for page in pages {
        let kind = page.frame_kind();
        let value = match page {
            AgentBootstrapEvent::QueuedMessages(queue) => serde_json::to_value(queue),
            AgentBootstrapEvent::ChatEvent(event) => {
                // Replay coalesces a stream of individually valid deltas.
                // Even a byte escaped as \u0000 must fit in each new frame.
                if let ChatEvent::StreamDelta(delta) | ChatEvent::StreamReasoningDelta(delta) =
                    &event
                {
                    let mut text = delta.text.as_str();
                    while !text.is_empty() {
                        let end = text.floor_char_boundary(
                            text.len().min(protocol::framing::MAX_LOGICAL_HEADER / 8),
                        );
                        let chunk = StreamTextDeltaData {
                            text: text[..end].to_owned(),
                        };
                        let part = if matches!(event, ChatEvent::StreamDelta(_)) {
                            ChatEvent::StreamDelta(chunk)
                        } else {
                            ChatEvent::StreamReasoningDelta(chunk)
                        };
                        frames.push((
                            kind,
                            serde_json::to_value(part).expect("typed stream delta"),
                        ));
                        text = &text[end..];
                    }
                    continue;
                }
                serde_json::to_value(event)
            }
            _ => unreachable!("only the queue and chat events can be paged"),
        }
        .expect("typed replay snapshot");
        frames.push((kind, value));
    }
    for (_, value) in &frames {
        ensure_json_payload_is_transportable(value, "Agent replay snapshot")?;
    }
    stream
        .send_bootstrap(payload)
        .map_err(|_| "Bootstrap stream closed")?;
    for (kind, value) in frames {
        stream
            .send_value(kind, value)
            .map_err(|_| "Replay stream closed")?;
    }
    Ok(())
}

fn attach_subscriber_with_latest_output(
    event_log: &AgentEventLog,
    replay_state: &AgentReplayState,
    latest_output: &AgentControlOutput,
    status: &registry::AgentStatus,
    slash_commands: Option<&protocol::SlashCommandCatalog>,
    subscribers: &mut Vec<Stream>,
    attachment: PendingAgentAttach,
) {
    let PendingAgentAttach {
        mut stream,
        reply,
        admitted,
        actor,
    } = attachment;
    #[cfg(feature = "test-support")]
    stream.record_replay_request();
    // Startup-held attachments own no replay credit. Only a ready actor may
    // reserve materialization; a capacity wait resumes through its mailbox.
    match stream.try_reserve_bootstrap() {
        Ok(true) => {}
        Ok(false) => {
            tokio::spawn(async move {
                if stream.reserve_bootstrap().await.is_err() {
                    let _ = reply.send(false);
                    return;
                }
                let continuation = PendingAgentAttach {
                    stream,
                    reply,
                    admitted: None,
                    actor: actor.clone(),
                };
                if actor.send(AgentCommand::Attach(continuation)).is_err() {
                    tracing::debug!("agent stopped before admitted bootstrap materialization");
                }
            });
            if let Some(admitted) = admitted {
                let _ = admitted.send(());
            }
            return;
        }
        Err(_) => {
            let _ = reply.send(false);
            if let Some(admitted) = admitted {
                let _ = admitted.send(());
            }
            return;
        }
    }
    let bootstrap_started = Instant::now();
    let stream_path = stream.path().clone();
    let mut events = agent_bootstrap_events_from_log(event_log);
    if let Some(catalog) = slash_commands {
        events.push(AgentBootstrapEvent::ChatEvent(
            ChatEvent::SlashCommandsChanged(catalog.clone()),
        ));
    }
    if let Some(tasks) = &replay_state.task_list {
        events.push(AgentBootstrapEvent::ChatEvent(ChatEvent::TaskUpdate(
            tasks.clone(),
        )));
    }
    if let Some(capabilities) = &status.goal_capabilities {
        events.push(AgentBootstrapEvent::ChatEvent(ChatEvent::GoalCapabilities(
            capabilities.clone(),
        )));
    }
    if let Some(goal) = &status.goal {
        events.push(AgentBootstrapEvent::ChatEvent(ChatEvent::GoalChanged(
            Some(goal.clone()),
        )));
    }
    let mut history_slot = events.len();
    if !status.terminated {
        events.extend(
            replay_state
                .active_stream_events()
                .into_iter()
                .map(AgentBootstrapEvent::ChatEvent),
        );
        let mut active_tool_progress = replay_state
            .active_tool_progress
            .values()
            .cloned()
            .collect::<Vec<_>>();
        active_tool_progress.sort_by(|left, right| left.tool_call_id.cmp(&right.tool_call_id));
        for progress in active_tool_progress {
            let already_included = events.iter().any(|event| {
                matches!(
                    event,
                    AgentBootstrapEvent::ChatEvent(ChatEvent::ToolProgress(included))
                        if included.tool_call_id == progress.tool_call_id
                )
            });
            if !already_included {
                events.push(AgentBootstrapEvent::ChatEvent(ChatEvent::ToolProgress(
                    progress,
                )));
            }
        }
        if replay_state.resume_history_settled_idle {
            events.push(AgentBootstrapEvent::ChatEvent(
                ChatEvent::TypingStatusChanged(false),
            ));
        }
    }

    let pending_user_questions = if status.terminated {
        Vec::new()
    } else {
        replay_state.pending_user_questions.clone()
    };
    let mut bootstrap = AgentBootstrapPayload {
        events,
        latest_output: latest_output.clone(),
        activity: status.activity(),
        status: status.status(),
        error: status.last_error.clone(),
        last_turn_cancelled: replay_state.operation_cancelled,
        pending_user_questions,
        pending_permission_request: if status.terminated {
            None
        } else {
            replay_state
                .pending_permission_request
                .as_ref()
                .map(|pending| pending.request.clone())
        },
    };
    let (history_budget, pages) = allocate_agent_replay(&mut bootstrap, &mut history_slot);
    let mut history = filtered_session_history_entries_from_log(
        event_log.initial_history_log(),
        Some(replay_state),
    );
    let (start, _) = history_start_for_message_limit(
        &history,
        history.len(),
        INITIAL_HISTORY_TAIL_LIMIT,
        Some(history_budget),
    );
    let mut insert = history_slot;
    if let Some(before_seq) = history
        .get(start)
        .map(|(seq, _)| *seq)
        .or_else(|| history.last().map(|(seq, _)| seq.saturating_add(1)))
    {
        let message_count = event_log.prior_message_count(before_seq);
        if message_count > 0 {
            bootstrap.events.insert(
                insert,
                AgentBootstrapEvent::HasPriorHistory {
                    message_count,
                    before_seq,
                },
            );
            insert += 1;
        }
    }
    bootstrap.events.retain(|event| {
        !matches!(event, AgentBootstrapEvent::ChatEvent(ChatEvent::ToolProgress(active))
        if history[start..].iter().any(|(_, event)| matches!(
            event, ChatEvent::ToolProgress(included) if included.tool_call_id == active.tool_call_id
        )))
    });
    bootstrap.events.splice(
        insert..insert,
        history
            .drain(start..)
            .map(|(_, event)| AgentBootstrapEvent::ChatEvent(event)),
    );
    let bootstrap_event_count = bootstrap.events.len();
    if let Err(error) = send_agent_replay(&mut stream, bootstrap, pages) {
        tracing::warn!(%error, "could not attach agent replay");
        let _ = reply.send(false);
        if let Some(admitted) = admitted {
            let _ = admitted.send(());
        }
        return;
    }

    subscribers.push(stream);
    tracing::info!(target: "tyde::connection_bootstrap", log_records = event_log.len(), bootstrap_event_count, elapsed_ms = bootstrap_started.elapsed().as_millis(), "agent bootstrap queued");
    tracing::debug!(
        stream = %stream_path,
        bootstrap_event_count,
        "activated agent subscriber after AgentBootstrap"
    );
    let _ = reply.send(true);
    if let Some(admitted) = admitted {
        let _ = admitted.send(());
    }
}

fn filtered_session_history_entries_from_log(
    event_log: &[Envelope],
    _replay_state: Option<&AgentReplayState>,
) -> Vec<(u64, ChatEvent)> {
    session_history_entries_from_log(event_log)
}

fn agent_bootstrap_events_from_log(event_log: &[Envelope]) -> Vec<AgentBootstrapEvent> {
    let mut events = Vec::new();
    for envelope in event_log {
        if envelope.kind == FrameKind::ContextCompactionNotify
            && envelope
                .parse_payload::<ContextCompactionNotifyPayload>()
                .ok()
                .is_none_or(|payload| payload.status.is_terminal())
        {
            continue;
        }
        if matches!(
            envelope.kind,
            FrameKind::AgentStart
                | FrameKind::AgentError
                | FrameKind::SessionSettings
                | FrameKind::QueuedMessages
                | FrameKind::AgentActivityStats
                | FrameKind::ContextCompactionNotify
                | FrameKind::ContextCompactionCapability
        ) {
            events.push(agent_bootstrap_event_from_envelope(envelope));
        }
    }
    events
}

fn session_history_window(
    event_log: &[Envelope],
    before_seq: Option<u64>,
    limit: usize,
    replay_state: Option<&AgentReplayState>,
) -> SessionHistoryWindow {
    let mut entries = filtered_session_history_entries_from_log(event_log, replay_state);
    if let Some(before) = before_seq {
        entries.truncate(entries.partition_point(|(seq, _)| *seq < before));
    }
    history_page(entries, limit)
}

fn history_page(entries: Vec<(u64, ChatEvent)>, limit: usize) -> SessionHistoryWindow {
    let (start, bytes) =
        history_start_for_message_limit(&entries, entries.len(), limit.max(1), None);
    let oldest_seq = entries.get(start).map(|(seq, _)| *seq);
    let mut events = entries
        .into_iter()
        .skip(start)
        .map(|(_, event)| event)
        .collect::<Vec<_>>();
    if bytes > HISTORY_PAGE_BYTES {
        compact_large_history_response(&mut events);
    }
    SessionHistoryWindow {
        events,
        has_more_before: start > 0,
        oldest_seq,
    }
}

// A single response may exceed the page target. Keep its complete StreamEnd,
// tools and metadata; omit only deltas present verbatim in the final message.
fn compact_large_history_response(events: &mut Vec<ChatEvent>) {
    let Some((end, message)) = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| match event {
            ChatEvent::StreamEnd(end) => Some((index, &end.message)),
            _ => None,
        })
    else {
        return;
    };
    let mut text = Some(message.content.as_str());
    let mut reasoning = message.reasoning.as_ref().map(|data| data.text.as_str());
    for event in &events[..end] {
        match event {
            ChatEvent::StreamDelta(delta) => text = text.and_then(|s| s.strip_prefix(&delta.text)),
            ChatEvent::StreamReasoningDelta(delta) => {
                reasoning = reasoning.and_then(|s| s.strip_prefix(&delta.text));
            }
            _ => {}
        }
    }
    let (omit_text, omit_reasoning) = (text == Some(""), reasoning == Some(""));
    events
        .extract_if(..end, |event| match event {
            ChatEvent::StreamDelta(_) => omit_text,
            ChatEvent::StreamReasoningDelta(_) => omit_reasoning,
            _ => false,
        })
        .for_each(drop);
}

async fn authoritative_session_history_window(
    store: &TranscriptStore,
    session_id: &SessionId,
    before_seq: Option<u64>,
    limit: usize,
    _completed_stream_filter: Option<()>,
) -> Option<SessionHistoryWindow> {
    if !store.actor_io_enabled() {
        return None;
    }
    let session_id = session_id.clone();
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        if !store.is_authoritative(&session_id) {
            return None;
        }
        let entries = store
            .load(&session_id)
            .ok()?
            .into_iter()
            .filter(|record| {
                before_seq.is_none_or(|before| record.sequence < before)
                    && matches!(
                        record.visibility,
                        crate::store::transcript::TranscriptVisibility::Visible
                            | crate::store::transcript::TranscriptVisibility::TimelineMarker
                    )
            })
            .map(|record| (record.sequence, record.event))
            .collect::<Vec<_>>();
        Some(history_page(
            project_session_history_entries(entries),
            limit,
        ))
    })
    .await
    .ok()
    .flatten()
}

fn history_start_for_message_limit(
    entries: &[(u64, ChatEvent)],
    end: usize,
    limit: usize,
    bootstrap_budget: Option<usize>,
) -> (usize, usize) {
    let message_start = history_start_for_message_count(entries, end, limit);
    let mut cursor = end;
    let mut bytes = 0usize;
    while cursor > message_start {
        let start = entries[message_start..cursor]
            .iter()
            .rposition(|(_, event)| history_message_terminal(event))
            .map(|index| history_message_start(entries, message_start + index))
            .unwrap_or(message_start)
            .max(message_start);
        let group_bytes = entries[start..cursor]
            .iter()
            .map(|(_, event)| {
                serde_json::to_vec(event)
                    .expect("serialize history event")
                    .len()
                    + 256
            })
            .sum::<usize>();
        // Keep complete messages and leave room for bootstrap metadata and
        // latest_output within the transport's 16 MiB envelope limit.
        let next_bytes = bytes.saturating_add(group_bytes);
        if (cursor < end && next_bytes > HISTORY_PAGE_BYTES)
            || bootstrap_budget.is_some_and(|budget| next_bytes > budget)
        {
            tracing::info!(
                history_bytes = bytes,
                retained_events = end - cursor,
                deferred_events = cursor - message_start,
                "paging large reconnect history"
            );
            return (cursor, bytes);
        }
        bytes = next_bytes;
        cursor = start;
    }
    (message_start, bytes)
}

fn history_start_for_message_count(
    entries: &[(u64, ChatEvent)],
    end: usize,
    limit: usize,
) -> usize {
    let message_count = entries[..end]
        .iter()
        .filter(|(_, event)| history_message_terminal(event))
        .count();
    if message_count <= limit {
        return 0;
    }

    let messages_to_skip = message_count - limit;
    let mut skipped = 0;
    entries[..end]
        .iter()
        .position(|(_, event)| {
            if !history_message_terminal(event) {
                return false;
            }
            if skipped == messages_to_skip {
                return true;
            }
            skipped += 1;
            false
        })
        .map(|terminal_index| history_message_start(entries, terminal_index))
        .expect("message_count > limit requires a history window start message")
}

fn history_message_terminal(event: &ChatEvent) -> bool {
    matches!(event, ChatEvent::MessageAdded(_) | ChatEvent::StreamEnd(_))
}

fn history_message_start(entries: &[(u64, ChatEvent)], terminal_index: usize) -> usize {
    let ChatEvent::StreamEnd(_) = &entries[terminal_index].1 else {
        return terminal_index;
    };
    for index in (0..terminal_index).rev() {
        match &entries[index].1 {
            ChatEvent::StreamStart(_) => return index,
            ChatEvent::MessageAdded(_) | ChatEvent::StreamEnd(_) => break,
            _ => {}
        }
    }
    terminal_index
}

/// Older session logs persisted provider-native collaboration payloads as
/// unrestricted `Other` values. Project only shapes that carry an explicit
/// Claude/Codex collaboration fingerprint; unrelated `Other` tools remain
/// byte-for-byte unchanged.
fn project_legacy_native_collaboration_event(event: &mut ChatEvent) {
    match event {
        ChatEvent::ToolRequest(request) => {
            let ToolRequestType::Other { args } = &request.tool_type else {
                return;
            };
            if legacy_codex_collaboration_value(args) {
                let prompt = nonempty_json_string(args, "prompt");
                let name = nonempty_json_string(args, "receiverAgentName");
                let action = args
                    .get("tool")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("collaboration");
                if prompt.is_some()
                    && matches!(action.to_ascii_lowercase().as_str(), "spawn" | "spawnagent")
                {
                    request.tool_type = ToolRequestType::AgentSpawn {
                        prompt,
                        name,
                        execution_mode: protocol::AgentExecutionMode::Background,
                    };
                } else {
                    request.tool_type = ToolRequestType::Other {
                        args: serde_json::json!({
                            "action": action,
                            "agent_count": legacy_codex_agent_count(args),
                        }),
                    };
                }
            } else if legacy_claude_agent_request(args) {
                let prompt = ["prompt", "task", "instruction", "message"]
                    .into_iter()
                    .find_map(|key| nonempty_json_string(args, key));
                let name = nonempty_json_string(args, "description")
                    .or_else(|| nonempty_json_string(args, "subagent_type"));
                let execution_mode = if args
                    .get("run_in_background")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    protocol::AgentExecutionMode::Background
                } else {
                    protocol::AgentExecutionMode::Foreground
                };
                request.tool_type = ToolRequestType::AgentSpawn {
                    prompt,
                    name,
                    execution_mode,
                };
            }
        }
        ChatEvent::ToolExecutionCompleted(completion) => {
            let ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::Other { result },
            } = &mut completion.outcome
            else {
                return;
            };
            if legacy_codex_collaboration_value(result) {
                let action = result
                    .get("tool")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("collaboration")
                    .to_owned();
                let agent_count = legacy_codex_agent_count(result);
                *result = serde_json::json!({
                    "action": action,
                    "status": "completed",
                    "agent_count": agent_count,
                });
            } else if legacy_claude_agent_result(result) {
                *result = serde_json::json!({
                    "status": "completed",
                });
            }
        }
        _ => {}
    }
}

fn nonempty_json_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn legacy_codex_collaboration_value(value: &serde_json::Value) -> bool {
    matches!(
        value.get("type").and_then(serde_json::Value::as_str),
        Some("collabToolCall" | "collabAgentToolCall")
    )
}

fn legacy_codex_agent_count(value: &serde_json::Value) -> usize {
    if let Some(ids) = value
        .get("receiverThreadIds")
        .and_then(serde_json::Value::as_array)
    {
        return ids.len();
    }
    if value.get("receiverThreadId").is_some() {
        return 1;
    }
    value
        .get("agentsStates")
        .and_then(serde_json::Value::as_object)
        .map_or(0, serde_json::Map::len)
}

fn legacy_claude_agent_request(args: &serde_json::Value) -> bool {
    args.get("prompt").is_some()
        && [
            "subagent_type",
            "run_in_background",
            "description",
            "resume",
        ]
        .into_iter()
        .any(|key| args.get(key).is_some())
}

fn legacy_claude_agent_result(result: &serde_json::Value) -> bool {
    [
        "agentId",
        "agent_id",
        "session_id",
        "task_id",
        "output_file",
    ]
    .into_iter()
    .any(|key| result.get(key).is_some())
}

fn session_history_entries_from_log(event_log: &[Envelope]) -> Vec<(u64, ChatEvent)> {
    let entries = event_log
        .iter()
        .filter(|envelope| envelope.kind == FrameKind::ChatEvent)
        .map(|envelope| {
            (
                envelope.seq,
                serde_json::from_value(envelope.payload.clone())
                    .expect("failed to parse ChatEvent from replay log"),
            )
        });
    project_session_history_entries(entries)
}

fn project_session_history_entries(
    entries: impl IntoIterator<Item = (u64, ChatEvent)>,
) -> Vec<(u64, ChatEvent)> {
    let mut events = Vec::new();
    for (sequence, mut event) in entries {
        project_legacy_native_collaboration_event(&mut event);
        project_input_sender(&mut event);
        match event {
            ChatEvent::MessageMetadataUpdated(update) => {
                if !fold_message_metadata_update_into_history_events(&mut events, &update) {
                    tracing::warn!(
                        message_id = %update.message_id,
                        "skipping MessageMetadataUpdated without a matching history message"
                    );
                }
            }
            // Live snapshots travel outside the pageable transcript, even
            // when the latest complete message cannot fit in the bootstrap.
            ChatEvent::TaskUpdate(_)
            | ChatEvent::GoalChanged(_)
            | ChatEvent::GoalCapabilities(_)
            | ChatEvent::TypingStatusChanged(_) => {}
            event => events.push((sequence, event)),
        }
    }
    events
}

fn fold_message_metadata_update_into_history_events(
    events: &mut [(u64, ChatEvent)],
    update: &MessageMetadataUpdateData,
) -> bool {
    for event in events.iter_mut().rev() {
        let message = match &mut event.1 {
            ChatEvent::MessageAdded(message) => message,
            ChatEvent::StreamEnd(end) => &mut end.message,
            _ => continue,
        };
        if message.message_id.as_ref() != Some(&update.message_id) {
            continue;
        }
        if update.model_info.is_some() {
            message.model_info = update.model_info.clone();
        }
        if update.token_usage.is_some() {
            message.token_usage = update.token_usage.clone();
        }
        if update.context_breakdown.is_some() {
            message.context_breakdown = update.context_breakdown.clone();
        }
        return true;
    }
    false
}

fn agent_bootstrap_event_from_envelope(envelope: &Envelope) -> AgentBootstrapEvent {
    match envelope.kind {
        FrameKind::AgentStart => AgentBootstrapEvent::AgentStart(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse AgentStart from replay log"),
        ),
        FrameKind::AgentError => AgentBootstrapEvent::AgentError(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse AgentError from replay log"),
        ),
        FrameKind::SessionSettings => AgentBootstrapEvent::SessionSettings(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse SessionSettings from replay log"),
        ),
        FrameKind::QueuedMessages => AgentBootstrapEvent::QueuedMessages(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse QueuedMessages from replay log"),
        ),
        FrameKind::AgentActivityStats => AgentBootstrapEvent::AgentActivityStats(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse AgentActivityStats from replay log"),
        ),
        FrameKind::ContextCompactionNotify => AgentBootstrapEvent::ContextCompaction(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse ContextCompactionNotify from replay log"),
        ),
        FrameKind::ContextCompactionCapability => AgentBootstrapEvent::ContextCompactionCapability(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse ContextCompactionCapability from replay log"),
        ),
        FrameKind::ChatEvent => AgentBootstrapEvent::ChatEvent(
            serde_json::from_value(envelope.payload.clone())
                .expect("failed to parse ChatEvent from replay log"),
        ),
        other => panic!("unsupported agent replay event kind {other} in AgentBootstrap"),
    }
}

async fn apply_runtime_session_updates(
    session_store: &Arc<SessionStoreHandle>,
    session_id: &SessionId,
    event: &ChatEvent,
) -> Option<SessionSummaryCountUpdatedPayload> {
    match event {
        ChatEvent::StreamEnd(data) => {
            let persist_id = session_id.clone();
            let token_delta =
                known_turn_usage(&data.message.token_usage).map(|usage| usage.total_tokens);
            match run_session_store_io(session_store, move |store| {
                let mut count_update = None;
                store.update(&persist_id, |record| {
                    record.updated_at_ms = now_ms();
                    record.message_count += 1;
                    count_update = Some(SessionSummaryCountUpdatedPayload {
                        session_id: persist_id.clone(),
                        assistant_turn_count: record.message_count,
                        updated_at_ms: record.updated_at_ms,
                    });
                    if let Some(delta) = token_delta {
                        record.token_count =
                            Some(record.token_count.unwrap_or(0).saturating_add(delta));
                    }
                })?;
                Ok(count_update)
            })
            .await
            {
                Ok(update) => update,
                Err(err) => {
                    tracing::error!("failed to update session store for {}: {}", session_id, err);
                    None
                }
            }
        }
        ChatEvent::MessageMetadataUpdated(data) => {
            let delta = known_turn_usage(&data.token_usage).map(|usage| usage.total_tokens)?;
            let persist_id = session_id.clone();
            if let Err(err) = run_session_store_io(session_store, move |store| {
                store.update(&persist_id, |record| {
                    record.updated_at_ms = now_ms();
                    record.token_count =
                        Some(record.token_count.unwrap_or(0).saturating_add(delta));
                })
            })
            .await
            {
                tracing::error!("failed to update session store for {}: {}", session_id, err);
            }
            None
        }
        ChatEvent::TaskUpdate(tasks) => {
            let title = tasks.title.trim().to_string();
            tracing::info!(
                session_id = %session_id,
                task_count = tasks.tasks.len(),
                "persisting typed task state"
            );
            let persist_id = session_id.clone();
            let tasks = tasks.clone();
            if let Err(err) = run_session_store_io(session_store, move |store| {
                store.set_task_list(&persist_id, tasks)?;
                if title.is_empty() {
                    return Ok(());
                }
                let needs_alias = store
                    .get(&persist_id)
                    .is_some_and(|record| record.alias.is_none());
                if !needs_alias {
                    return Ok(());
                }
                store.update(&persist_id, |record| {
                    if record.alias.is_none() {
                        record.alias = Some(title.clone());
                        record.updated_at_ms = now_ms();
                    }
                })
            })
            .await
            {
                tracing::error!("failed to update session store for {}: {}", session_id, err);
            }
            None
        }
        _ => None,
    }
}

pub(crate) fn build_name_generation_prompt(prompt: &str) -> String {
    format!(
        "Return only a short 2-4 word work name for this request. No quotes, no markdown, no explanation. Request: {prompt}"
    )
}

fn build_activity_summary_prompt(rendered_history: &str, previous_summary: Option<&str>) -> String {
    let previous = previous_summary
        .filter(|summary| !summary.trim().is_empty())
        .unwrap_or("None");
    format!(
        "You summarize live coding-agent activity for a UI.\n\
Return one concise sentence, max 18 words.\n\
Describe what the agent is currently doing or just finished.\n\
Do not mention that you are summarizing. Do not invent facts.\n\
If the input is insufficient, return exactly: No clear activity yet.\n\n\
Previous summary: {previous}\n\
Recent activity:\n{rendered_history}"
    )
}

fn generate_mock_activity_summary(
    request: GenerateAgentActivitySummaryRequest,
) -> Result<AgentActivitySummary, String> {
    if request
        .rendered_history
        .contains("__mock_fail_activity_summary__")
    {
        return Err("mock activity summary failure".to_owned());
    }
    Ok(AgentActivitySummary {
        text: "Mock summary: agent is working on recent activity".to_owned(),
        generated_at_ms: now_ms(),
        source_from_seq: request.source_from_seq,
        source_through_seq: request.source_through_seq,
    })
}

fn sanitize_activity_summary_text(text: &str) -> Result<String, String> {
    let stripped = strip_wrapping_quotes(text.trim());
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let without_markdown = collapsed
        .trim_matches(|ch: char| matches!(ch, '*' | '_' | '`' | '#' | '-' | '•'))
        .trim()
        .to_owned();
    if without_markdown.is_empty() {
        return Err("activity summary was empty".to_owned());
    }
    Ok(without_markdown.chars().take(180).collect())
}

pub(crate) fn derive_agent_name(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return IMAGE_ONLY_AGENT_NAME.to_string();
    }

    generate_mock_name(trimmed).unwrap_or_else(|fallback_err| {
        tracing::error!(
            "prompt-derived agent name fallback failed for prompt {:?}: {}",
            trimmed,
            fallback_err
        );
        IMAGE_ONLY_AGENT_NAME.to_string()
    })
}

fn generate_mock_name(prompt: &str) -> Result<String, String> {
    if prompt.contains("__mock_fail_agent_name__") {
        return Err("mock agent name generation failure".to_owned());
    }
    let mut words = extract_name_words(prompt);
    if words.is_empty() {
        words = vec!["New".to_string(), "Agent".to_string(), "Task".to_string()];
    }
    words.truncate(4);
    while words.len() < 2 {
        words.push("Task".to_string());
    }
    sanitize_generated_agent_name(&words.join(" "))
}

fn sanitize_generated_agent_name(name: &str) -> Result<String, String> {
    let stripped = strip_wrapping_quotes(name.trim());
    if stripped.is_empty() {
        return Err("generated agent name was empty".to_string());
    }

    let mut words = stripped
        .split_whitespace()
        .map(clean_name_word)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();

    // Accept whatever usable text the model produced. The prompt asks for 2-4
    // words, but a short answer ("Greeting") is still a better name than
    // discarding the generation; an overlong one is truncated rather than
    // rejected.
    if words.is_empty() {
        return Err(format!(
            "generated agent name contained no usable words, got {:?}",
            stripped
        ));
    }
    words.truncate(4);

    for word in &mut words {
        *word = title_case_word(word);
    }

    Ok(words.join(" "))
}

fn strip_wrapping_quotes(mut value: &str) -> &str {
    loop {
        let trimmed = value.trim();
        let bytes = trimmed.as_bytes();
        if bytes.len() < 2 {
            return trimmed;
        }
        let first = bytes[0] as char;
        let last = bytes[bytes.len() - 1] as char;
        let wrapped = matches!((first, last), ('\"', '\"') | ('\'', '\'') | ('`', '`'));
        if !wrapped {
            return trimmed;
        }
        value = &trimmed[1..trimmed.len() - 1];
    }
}

fn extract_name_words(prompt: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "at", "based", "by", "for", "from", "how", "i", "if", "in", "into",
        "make", "new", "of", "on", "or", "please", "so", "that", "the", "this", "to", "update",
        "with", "you",
    ];

    let mut words = Vec::new();
    for raw in prompt.split_whitespace() {
        let cleaned = clean_name_word(raw);
        if cleaned.is_empty() {
            continue;
        }
        if STOPWORDS.contains(&cleaned.to_ascii_lowercase().as_str()) {
            continue;
        }
        words.push(title_case_word(&cleaned));
    }
    words
}

fn clean_name_word(word: &str) -> String {
    word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn title_case_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    out.extend(first.to_uppercase());
    out.push_str(&chars.as_str().to_ascii_lowercase());
    out
}

pub(crate) struct LearningHelper {
    backend: BackendHandle,
    events: EventStream,
    _workspace: tempfile::TempDir,
    tracker: AgentActivityStatsTracker,
    seq: u64,
}

impl LearningHelper {
    pub(crate) async fn start(
        analyzer: &protocol::LearningAnalyzer,
        prompt: String,
        use_mock: bool,
        mock_launch: Option<crate::backend::mock::MockLaunch>,
    ) -> Result<Self, String> {
        if let protocol::LearningAnalyzerCapability::Unsupported { reason } =
            crate::backend::learning_analyzer_capability(analyzer.backend_kind)
        {
            return Err(reason);
        }
        let workspace = tempfile::tempdir().map_err(|_| "Cannot create analyzer workspace")?;
        let mut values = SessionSettingsValues::default();
        values.0.insert(
            "model".into(),
            protocol::SessionSettingValue::String(analyzer.model.clone()),
        );
        let mut config = agent_name_generation_spawn_config(Some(values));
        config.mock_launch = mock_launch;
        let (backend, events, _) = spawn_backend(
            use_mock,
            analyzer.backend_kind,
            vec![workspace.path().to_string_lossy().into_owned()],
            config,
            SendMessagePayload {
                message: prompt,
                images: None,
                origin: Some(MessageOrigin::System),
                tool_response: None,
            },
        )
        .await
        .map_err(|error| format!("Analyzer backend failed to start: {error}"))?;
        Ok(Self {
            backend,
            events,
            _workspace: workspace,
            tracker: AgentActivityStatsTracker::for_backend(if use_mock {
                BackendKind::Claude
            } else {
                analyzer.backend_kind
            }),
            seq: 0,
        })
    }

    /// Collects the analyzer's next reply. `correction` starts a follow-up
    /// turn in the same session first. Usage is cumulative across turns.
    pub(crate) async fn collect(
        &mut self,
        cancelled: &tokio_util::sync::CancellationToken,
        correction: Option<String>,
    ) -> (Result<String, String>, TaskTokenUsageScope) {
        let mut failure = None;
        if let Some(message) = correction {
            let outcome = self
                .backend
                .send_with_outcome(AgentInput::SendMessage(SendMessagePayload {
                    message,
                    images: None,
                    origin: Some(MessageOrigin::System),
                    tool_response: None,
                }))
                .await;
            match outcome {
                crate::backend::SendOutcome::Accepted => {}
                crate::backend::SendOutcome::Busy(_) => {
                    failure = Some("Analyzer was still busy when its correction was sent".into());
                }
                crate::backend::SendOutcome::Closed => {
                    failure = Some("Analyzer closed before its correction was sent".into());
                }
            }
        }
        let tracker = &mut self.tracker;
        let mut output = None;
        let mut streamed = String::new();
        let seq = &mut self.seq;
        while failure.is_none() {
            let next = tokio::select! { _ = cancelled.cancelled() => { failure = Some("Analyzer was disabled or reconfigured".into()); break; }, event = self.events.recv_backend() => event };
            let Some(event) = next else {
                break;
            };
            *seq += 1;
            match event {
                crate::backend::BackendEvent::ModelRequestTokenUsage(usage) => {
                    tracker.observe_model_request_token_usage(usage, *seq);
                }
                crate::backend::BackendEvent::Chat(mut event) => {
                    tracker.observe_chat_event(&mut event, *seq, &streamed);
                    match event {
                        ChatEvent::StreamDelta(delta) => {
                            if streamed.len() + delta.text.len() > 32768 {
                                failure =
                                    Some("Analyzer exceeded its structured output budget".into());
                                break;
                            }
                            streamed.push_str(&delta.text);
                        }
                        ChatEvent::StreamEnd(end)
                            if matches!(end.message.sender, MessageSender::Assistant { .. }) =>
                        {
                            if end.message.content.len() > 32768 {
                                failure =
                                    Some("Analyzer exceeded its structured output budget".into());
                                break;
                            }
                            if !end.message.tool_calls.is_empty() {
                                failure = Some(
                                    "Analyzer attempted tools despite no-action guidance".into(),
                                );
                                break;
                            }
                            output = Some(end.message.content);
                        }
                        ChatEvent::MessageAdded(message)
                            if matches!(message.sender, MessageSender::Error) =>
                        {
                            failure =
                                Some(format!("Analyzer provider failed: {}", message.content));
                            break;
                        }
                        ChatEvent::ToolRequest(_) | ChatEvent::ToolExecutionCompleted(_) => {
                            failure =
                                Some("Analyzer attempted tools despite no-action guidance".into());
                            break;
                        }
                        ChatEvent::TypingStatusChanged(false) if output.is_some() => break,
                        ChatEvent::OperationCancelled(_) => {
                            failure = Some("Analyzer turn was cancelled".into());
                            break;
                        }
                        _ => {}
                    }
                }
                crate::backend::BackendEvent::Compaction(_) => {}
                crate::backend::BackendEvent::ResumeReplayComplete(_) => {
                    failure = Some("Analyzer emitted an unexpected resume event".into());
                    break;
                }
            }
        }
        let usage = if tracker.token_usage_tracking_mode == TokenUsageTrackingMode::ModelRequests {
            if tracker.token_usage_by_source.is_empty() {
                TaskTokenUsageScope::Unavailable {
                    reason: TaskTokenUsageUnavailableReason::BackendDidNotReport,
                }
            } else {
                let aggregate =
                    crate::host::aggregate_task_token_usage(tracker.token_usage_by_source.values());
                match aggregate.status {
                    protocol::TaskTokenUsageStatus::Known => TaskTokenUsageScope::Known {
                        usage: Box::new(aggregate.usage),
                    },
                    protocol::TaskTokenUsageStatus::Partial {
                        unavailable_count,
                        reasons,
                    }
                    | protocol::TaskTokenUsageStatus::Unavailable {
                        unavailable_count,
                        reasons,
                    } => TaskTokenUsageScope::Partial {
                        usage: Box::new(aggregate.usage),
                        unavailable_count,
                        reasons,
                    },
                }
            }
        } else {
            tracker.usage_snapshot().0
        };
        let result = match failure {
            Some(reason) => Err(reason),
            None => output.ok_or_else(|| "Analyzer ended without a completed response".to_owned()),
        };
        (result, usage)
    }

    pub(crate) async fn shutdown(self) {
        self.backend.shutdown().await;
    }
}
