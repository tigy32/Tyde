use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use protocol::{
    AgentActivity, AgentControlStatus, AgentErrorCode, AgentId, AgentOrigin, AgentStartPayload,
    AgentWorkflowMetadata, BackendAccessMode, BackendKind, CustomAgentId, ProjectId,
    SendMessagePayload, SessionId, SessionSettingsSchema, SessionSettingsValues, SpawnCostHint,
    TeamId, TeamMemberId,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::agent::customization::ResolvedSpawnConfig;
use crate::agent::timing::{TimingEdge, TimingLifecycle};
use crate::agent::{
    AgentActorRuntimeResources, AgentHandle, RelayAgentRuntimeResources, RelayEventReceivers,
    now_ms, spawn_agent_actor, spawn_relay_agent_actor,
};
use crate::agent_control_mcp::{
    AGENT_CONTROL_AWAIT_MCP_SERVER_NAME, AGENT_CONTROL_MCP_SERVER_NAME,
    AgentControlDiscoveryCatalog, AgentControlDiscoveryEntry, AgentControlDiscoveryScope,
    AgentControlMcpHandle,
};
use crate::host::mcp_url_for_agent;
use crate::review_mcp::REVIEW_FEEDBACK_MCP_SERVER_NAME;
use crate::tychat_mcp::TYCHAT_MCP_SERVER_NAME;
use crate::workflows::mcp::WORKFLOW_PROGRESS_MCP_SERVER_NAME;
use protocol::McpTransportConfig;

/// Bounded so a stalled consumer cannot grow the queue without limit. A
/// consumer that overruns it sees `Lagged` and reports the gap.
const AGENT_STATUS_TRANSITION_CAPACITY: usize = 256;

pub(crate) struct AgentRegistry {
    agents: HashMap<AgentId, AgentEntry>,
    /// Owners the actors have not saved yet. They already count, so a sub-agent
    /// spawned meanwhile inherits the new owner. Kept when an agent closes:
    /// its saved chat must still change hands.
    pending_owners: HashMap<AgentId, PendingOwner>,
    owner_changes: u64,
    /// Published with every registration and removal, before an agent's
    /// actor can start, so agent-control discovery never waits on HostState.
    discovery_tx: watch::Sender<AgentControlDiscoveryCatalog>,
    status_change_tx: watch::Sender<u64>,
    status_change_counter: Arc<AtomicU64>,
    transition_tx: broadcast::Sender<AgentStatusTransition>,
}

/// An agent crossing from one `AgentControlStatus` to another, or its
/// liveness (`AgentStatus::is_active`) flipping while the status holds — an
/// unanswered async question reports `Thinking` while work continues and
/// `AwaitingUser` once the turn ends.
/// The registry owns the status, so it computes the edge where the status is
/// mutated; consumers that need edges rather than levels subscribe here
/// instead of mirroring every agent's last known status.
#[derive(Clone, Debug)]
pub(crate) struct AgentStatusTransition {
    pub agent_id: AgentId,
    pub from: AgentControlStatus,
    pub goal: Option<protocol::NativeGoal>,
    pub goal_status_changed: bool,
    pub to: AgentControlStatus,
    pub pending_user_response: Option<PendingUserResponseKind>,
    pub has_queued_messages: bool,
    pub has_background_work: bool,
    pub restored_without_live_turn: bool,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AgentStatus {
    pub started: bool,
    pub terminated: bool,
    pub is_thinking: bool,
    pub turn_completed: bool,
    pub goal: Option<protocol::NativeGoal>,
    pub goal_capabilities: Option<protocol::GoalCapabilities>,
    pub pending_user_response: Option<PendingUserResponseKind>,
    /// Derived by the actor from unanswered canonical requests, not card presence.
    pub blocked_on_user_response: bool,
    pub awaiting_permission_decision: bool,
    pub last_error: Option<String>,
    pub close_recovery_error: Option<String>,
    pub activity_counter: u64,
    /// This agent's transcript was replayed from a saved session and no live
    /// turn has begun since. The supervisor reads it to leave reopened history
    /// alone until the agent actually works, unless the host opts into
    /// supervising restored agents.
    pub restored_without_live_turn: bool,
    /// The agent has messages queued behind the current turn, so reaching
    /// `Idle` means "between turns", not "finished". Maintained wherever the
    /// queue snapshot is published.
    pub has_queued_messages: bool,
    pub has_background_work: bool,
    /// When the current or most recent live turn started. The supervisor's
    /// stall clock starts here, so a turn whose backend never emits anything is
    /// still measured from the moment it began rather than from an older event.
    pub turn_started_at: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingUserResponseKind {
    UserQuestion,
    PlanApproval,
}

impl AgentStatus {
    pub fn is_active(&self) -> bool {
        !self.terminated && (!self.started || self.is_thinking || !self.turn_completed)
    }

    /// Activity published to clients. A turn blocked on the user's answer
    /// stays open but has stopped typing, so it is never `Thinking`. An
    /// unanswered async question does not hold the turn: while work continues
    /// the agent is `Thinking`, and once the turn ends the user's answer is
    /// what the agent is waiting for.
    pub fn activity(&self) -> AgentActivity {
        if self.terminated {
            AgentActivity::Idle
        } else if self.blocked_on_user_response || self.awaiting_permission_decision {
            AgentActivity::AwaitingUser
        } else if self.is_active() {
            AgentActivity::Thinking
        } else if self.pending_user_response.is_some() {
            AgentActivity::AwaitingUser
        } else {
            AgentActivity::Idle
        }
    }

    pub fn timing_lifecycle(&self) -> TimingLifecycle {
        if self.terminated {
            return TimingLifecycle::Terminated;
        }
        match self.activity() {
            AgentActivity::AwaitingUser => TimingLifecycle::AwaitingUser,
            AgentActivity::Thinking if !self.started => TimingLifecycle::Starting,
            AgentActivity::Thinking => TimingLifecycle::Working,
            AgentActivity::Idle if self.has_queued_messages => TimingLifecycle::Queued,
            AgentActivity::Idle => TimingLifecycle::Idle,
        }
    }

    pub fn is_user_response_pending(&self) -> bool {
        self.pending_user_response.is_some() || self.awaiting_permission_decision
    }

    pub fn status(&self) -> AgentControlStatus {
        if self.terminated && self.last_error.is_some() {
            return AgentControlStatus::Failed;
        }
        match self.activity() {
            AgentActivity::Idle => AgentControlStatus::Idle,
            AgentActivity::Thinking => AgentControlStatus::Thinking,
            AgentActivity::AwaitingUser => AgentControlStatus::AwaitingUser,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContinuationState {
    NotRequired,
    Pending,
    Delivered,
    Abandoned,
}

/// One restored agent's place in host restart recovery. The host activates
/// the agent only after every restored child has settled, and the agent
/// settles once its replay boundary has made its single continuation
/// attempt — or it failed, timed out, or left — so one held subtree never
/// stalls another. When a restored parent waits on this agent, startup after
/// activation is bounded by `startup_timeout`, so a hung startup fails instead
/// of holding its parent.
pub(crate) struct RestorationAdmission {
    pub agent_id: Option<AgentId>,
    pub startup_timeout: Option<std::time::Duration>,
    activation: tokio_util::sync::CancellationToken,
    settled: watch::Sender<bool>,
    continuation: std::sync::Mutex<ContinuationState>,
    restored_children: std::sync::Mutex<Vec<AgentId>>,
}

impl RestorationAdmission {
    pub fn new(
        agent_id: Option<AgentId>,
        startup_timeout: Option<std::time::Duration>,
    ) -> Arc<Self> {
        Arc::new(Self {
            agent_id,
            startup_timeout,
            activation: tokio_util::sync::CancellationToken::new(),
            settled: watch::channel(false).0,
            continuation: std::sync::Mutex::new(ContinuationState::NotRequired),
            restored_children: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn record_restored_child(&self, child: AgentId) {
        self.restored_children
            .lock()
            .expect("restored children mutex")
            .push(child);
    }

    pub fn restored_children(&self) -> Vec<AgentId> {
        self.restored_children
            .lock()
            .expect("restored children mutex")
            .clone()
    }

    pub fn activate(&self) {
        self.activation.cancel();
    }

    pub async fn wait_for_activation(&self) {
        self.activation.cancelled().await;
    }

    pub async fn wait_until_settled(&self) {
        let mut settled = self.settled.subscribe();
        while !*settled.borrow_and_update() {
            if settled.changed().await.is_err() {
                return;
            }
        }
    }

    fn settle(&self) {
        self.settled.send_replace(true);
    }

    /// The host could not reconstruct this agent, so nothing will settle it.
    pub fn abandon(&self) {
        self.resolve_continuation(ContinuationState::Abandoned);
        self.settle();
    }

    fn continuation_state(&self) -> ContinuationState {
        *self.continuation.lock().expect("continuation state mutex")
    }

    fn resolve_continuation(&self, outcome: ContinuationState) {
        let mut state = self.continuation.lock().expect("continuation state mutex");
        if *state == ContinuationState::Pending {
            *state = outcome;
        }
    }
}

/// Abandons a still-pending continuation and settles the admission when the
/// actor leaves by any path, so a parent never waits on an actor that is gone.
pub(crate) struct RestorationCompletionGuard(Arc<RestorationAdmission>);

impl Drop for RestorationCompletionGuard {
    fn drop(&mut self) {
        self.0.resolve_continuation(ContinuationState::Abandoned);
        self.0.settle();
    }
}

/// The class of provider work asking to cross the restart dispatch barrier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchClass {
    /// A new user-visible turn; recorded in flight before the provider sees it.
    Turn,
    /// The host's restart continuation; the only turn allowed while it is
    /// pending.
    RestartContinuation,
    /// A tool response inside an already recorded turn.
    ToolResponse,
    /// Redirecting an already recorded turn (steering into it, or cancelling
    /// it for a queued send-now); it starts no turn of its own.
    Redirect,
    /// Host-initiated provider work (compaction) that is not a user turn.
    Internal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchAdmission {
    Admitted,
    /// A restart stop has begun; no new provider work may start.
    HostStopping,
    /// The restart continuation has not been delivered yet; ordinary work
    /// must wait behind it.
    RecoveryPending,
    /// The turn could not be durably recorded in flight, so a restart could
    /// not recover it; it must not start.
    Unrecorded,
}

/// Where this actor durably records its turn recovery state and queue: its
/// session once the provider created one, and before that the startup
/// reservation of a new or forked agent.
enum RecoveryBinding {
    Session {
        store: Arc<crate::store::session::SessionStoreHandle>,
        id: SessionId,
    },
    Reservation {
        store: Arc<crate::store::session::SessionStoreHandle>,
    },
}

#[cfg(feature = "test-support")]
pub(crate) struct RecoveryDispatchTestGates {
    pub dispatch: Arc<crate::host::SpawnOperationTestGateInner>,
    pub withdrawing: Arc<crate::host::SpawnOperationTestGateInner>,
}

// Recovery I/O must keep making progress when startup is suspended to
// service Close or StopForRestart. Only this mailbox owns the binding.
enum RecoveryCommand {
    Bind {
        store: Arc<crate::store::session::SessionStoreHandle>,
        id: SessionId,
        restoration: Option<crate::store::session::SessionRestoreState>,
        parent_agent_id: Option<AgentId>,
        reply: oneshot::Sender<Result<crate::store::session::AgentRecoveryState, String>>,
    },
    Reserve {
        store: Arc<crate::store::session::SessionStoreHandle>,
        reservation: Box<crate::store::session::StartupReservation>,
        reply: oneshot::Sender<Result<Vec<protocol::QueuedMessageEntry>, String>>,
    },
    Promote {
        store: Arc<crate::store::session::SessionStoreHandle>,
        id: SessionId,
        restore_state: Option<crate::store::session::SessionRestoreState>,
        parent_agent_id: Option<AgentId>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Queue {
        messages: Vec<protocol::QueuedMessageEntry>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Withdraw {
        queued_at: std::time::Instant,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Admit {
        class: DispatchClass,
        reply: oneshot::Sender<Result<DispatchAdmission, String>>,
    },
    Persist {
        marker: Option<crate::store::session::TurnRecovery>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    PrepareRestart {
        reply: oneshot::Sender<Result<(), String>>,
    },
}

async fn write_recovery_marker(
    binding: &Option<RecoveryBinding>,
    agent_id: &AgentId,
    marker: Option<crate::store::session::TurnRecovery>,
) -> Result<(), String> {
    match binding {
        Some(RecoveryBinding::Session { store, id }) => {
            let id = id.clone();
            let agent = agent_id.clone();
            store
                .call(move |store| {
                    store.update_agent_recovery(&id, &agent, move |record| {
                        record.turn_recovery = marker
                    })
                })
                .await
        }
        Some(RecoveryBinding::Reservation { store }) => {
            store
                .update_startup_reservation(agent_id, move |reservation| {
                    reservation.turn_recovery = marker
                })
                .await
        }
        None if marker.is_none() => Ok(()),
        None => Err("the agent has no durable session or startup reservation".to_owned()),
    }
}

async fn run_recovery_actor(
    mut commands: mpsc::Receiver<RecoveryCommand>,
    agent_id: AgentId,
    restarting: Arc<std::sync::atomic::AtomicBool>,
    restoration: Arc<std::sync::OnceLock<Arc<RestorationAdmission>>>,
    restart_requested: tokio_util::sync::CancellationToken,
    #[cfg(feature = "test-support")] recovery_test_gates: Arc<
        std::sync::OnceLock<RecoveryDispatchTestGates>,
    >,
) {
    let mut binding = None;
    while let Some(command) = commands.recv().await {
        match command {
            RecoveryCommand::Bind {
                store,
                id,
                restoration,
                parent_agent_id,
                reply,
            } => {
                let session = id.clone();
                let agent = agent_id.clone();
                let result = store
                    .call(move |store| {
                        store.bind_agent_recovery(&session, &agent, restoration, parent_agent_id)
                    })
                    .await;
                if result.is_ok() {
                    binding = Some(RecoveryBinding::Session { store, id });
                }
                let _ = reply.send(result);
            }
            RecoveryCommand::Reserve {
                store,
                reservation,
                reply,
            } => {
                let result = store.reserve_startup(*reservation).await;
                if result.is_ok() {
                    binding = Some(RecoveryBinding::Reservation { store });
                }
                let _ = reply.send(result);
            }
            RecoveryCommand::Promote {
                store,
                id,
                restore_state,
                parent_agent_id,
                reply,
            } => {
                let result = if matches!(binding, Some(RecoveryBinding::Reservation { .. })) {
                    store
                        .promote_startup_reservation(&agent_id, &id, restore_state, parent_agent_id)
                        .await
                } else if let Some(restore_state) = restore_state {
                    store
                        .set_restore_state(&id, restore_state, parent_agent_id)
                        .await
                } else {
                    Ok(())
                };
                if result.is_ok() {
                    binding = Some(RecoveryBinding::Session { store, id });
                }
                let _ = reply.send(result);
            }
            RecoveryCommand::Queue { messages, reply } => {
                let result = match &binding {
                    Some(RecoveryBinding::Session { store, id }) => {
                        let id = id.clone();
                        let agent = agent_id.clone();
                        store
                            .call(move |store| {
                                store.update_agent_recovery(&id, &agent, move |record| {
                                    record.queued_messages = messages
                                })
                            })
                            .await
                    }
                    Some(RecoveryBinding::Reservation { store }) => {
                        store
                            .update_startup_reservation(&agent_id, move |reservation| {
                                reservation.queued_messages = messages
                            })
                            .await
                    }
                    None if messages.is_empty() => Ok(()),
                    None => {
                        Err("the agent has no durable session or startup reservation".to_owned())
                    }
                };
                let _ = reply.send(result);
            }
            RecoveryCommand::Withdraw { queued_at, reply } => {
                let started = std::time::Instant::now();
                tracing::info!(target: "server::agent_close", queue_wait_ms = queued_at.elapsed().as_millis(), "recovery storage entered");
                let result = match &binding {
                    Some(RecoveryBinding::Session { store, id }) => {
                        let session = id.clone();
                        let agent = agent_id.clone();
                        store
                            .call(move |store| store.withdraw_agent_recovery(&session, &agent))
                            .await
                    }
                    Some(RecoveryBinding::Reservation { store }) => {
                        let result = store.remove_startup_reservation(&agent_id).await;
                        if result.is_ok() {
                            binding = None;
                        }
                        result
                    }
                    None => Ok(()),
                };
                tracing::info!(target: "server::agent_close", elapsed_ms = started.elapsed().as_millis(), success = result.is_ok(), "recovery storage finished");
                let _ = reply.send(result);
            }
            RecoveryCommand::Admit { class, reply } => {
                let result = if restarting.load(Ordering::Acquire) {
                    Ok(DispatchAdmission::HostStopping)
                } else if matches!(
                    class,
                    DispatchClass::Turn | DispatchClass::Internal | DispatchClass::Redirect
                ) && restoration.get().is_some_and(|admission| {
                    admission.continuation_state() == ContinuationState::Pending
                }) {
                    Ok(DispatchAdmission::RecoveryPending)
                } else if matches!(
                    class,
                    DispatchClass::Turn | DispatchClass::RestartContinuation
                ) {
                    #[cfg(feature = "test-support")]
                    if let Some(gates) = recovery_test_gates.get() {
                        tracing::info!("recovery dispatch boundary entered");
                        crate::host::wait_for_spawn_operation_test_gate_inner(&gates.dispatch)
                            .await;
                        tracing::info!("recovery dispatch boundary released");
                    }
                    write_recovery_marker(
                        &binding,
                        &agent_id,
                        Some(crate::store::session::TurnRecovery::InFlight),
                    )
                    .await
                    .map(|()| DispatchAdmission::Admitted)
                } else {
                    Ok(DispatchAdmission::Admitted)
                };
                let _ = reply.send(result);
            }
            RecoveryCommand::Persist { marker, reply } => {
                let result = if restarting.load(Ordering::Acquire)
                    && marker != Some(crate::store::session::TurnRecovery::InterruptedByRestart)
                {
                    Ok(())
                } else {
                    write_recovery_marker(&binding, &agent_id, marker).await
                };
                let _ = reply.send(result);
            }
            RecoveryCommand::PrepareRestart { reply } => {
                restarting.store(true, Ordering::Release);
                let result = match &binding {
                    Some(RecoveryBinding::Session { store, id }) => {
                        let id = id.clone();
                        let agent = agent_id.clone();
                        store.call(move |store| store.update_agent_recovery(&id, &agent, |record| {
                            if record.turn_recovery.is_some() {
                                record.turn_recovery = Some(crate::store::session::TurnRecovery::InterruptedByRestart);
                            }
                        })).await
                    }
                    Some(RecoveryBinding::Reservation { store }) => {
                        store
                            .update_startup_reservation(&agent_id, |reservation| {
                                if reservation.turn_recovery.is_some() {
                                    reservation.turn_recovery = Some(
                                        crate::store::session::TurnRecovery::InterruptedByRestart,
                                    );
                                }
                            })
                            .await
                    }
                    None => Ok(()),
                };
                restart_requested.cancel();
                let _ = reply.send(result);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct AgentStatusHandle {
    #[cfg(feature = "test-support")]
    pub recovery_test_gates: Arc<std::sync::OnceLock<RecoveryDispatchTestGates>>,
    recovery: mpsc::Sender<RecoveryCommand>,
    restoration: Arc<std::sync::OnceLock<Arc<RestorationAdmission>>>,
    restarting: Arc<std::sync::atomic::AtomicBool>,
    restart_requested: tokio_util::sync::CancellationToken,
    agent_id: AgentId,
    status: watch::Sender<AgentStatus>,
    status_change_tx: watch::Sender<u64>,
    status_change_counter: Arc<AtomicU64>,
    transition_tx: broadcast::Sender<AgentStatusTransition>,
    timing_edges: watch::Sender<Option<mpsc::UnboundedSender<TimingEdge>>>,
}

impl AgentStatusHandle {
    fn with_notifier(
        agent_id: AgentId,
        status_change_tx: watch::Sender<u64>,
        status_change_counter: Arc<AtomicU64>,
        transition_tx: broadcast::Sender<AgentStatusTransition>,
    ) -> Self {
        let (recovery, commands) = mpsc::channel(32);
        let handle = Self {
            #[cfg(feature = "test-support")]
            recovery_test_gates: Arc::new(std::sync::OnceLock::new()),
            recovery,
            restoration: Arc::new(std::sync::OnceLock::new()),
            restarting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            restart_requested: tokio_util::sync::CancellationToken::new(),
            agent_id,
            status: watch::channel(AgentStatus::default()).0,
            status_change_tx,
            status_change_counter,
            transition_tx,
            timing_edges: watch::channel(None).0,
        };
        tokio::spawn(run_recovery_actor(
            commands,
            handle.agent_id.clone(),
            Arc::clone(&handle.restarting),
            Arc::clone(&handle.restoration),
            handle.restart_requested.clone(),
            #[cfg(feature = "test-support")]
            Arc::clone(&handle.recovery_test_gates),
        ));
        handle
    }

    pub fn bind_restoration(
        &self,
        admission: Arc<RestorationAdmission>,
        continuation: bool,
    ) -> RestorationCompletionGuard {
        *admission
            .continuation
            .lock()
            .expect("continuation state mutex") = if continuation {
            ContinuationState::Pending
        } else {
            ContinuationState::NotRequired
        };
        if self.restoration.set(Arc::clone(&admission)).is_err() {
            tracing::error!("restoration admission was bound twice");
        }
        RestorationCompletionGuard(admission)
    }

    pub fn pending_restart_continuation(&self) -> bool {
        self.restoration
            .get()
            .is_some_and(|admission| admission.continuation_state() == ContinuationState::Pending)
    }

    /// The provider accepted the restart continuation, or the resumed session
    /// was already running the interrupted turn.
    pub fn restart_continuation_delivered(&self) {
        if let Some(admission) = self.restoration.get() {
            admission.resolve_continuation(ContinuationState::Delivered);
            admission.settle();
        }
    }

    pub fn abandon_restart_continuation(&self) {
        if let Some(admission) = self.restoration.get() {
            admission.resolve_continuation(ContinuationState::Abandoned);
            admission.settle();
        }
    }

    /// The replay boundary has made its continuation attempt; the parent may
    /// activate even if this agent's continuation is still held.
    pub fn settle_restoration(&self) {
        if let Some(admission) = self.restoration.get() {
            admission.settle();
        }
    }

    pub fn restored_children(&self) -> Vec<AgentId> {
        self.restoration
            .get()
            .map(|admission| admission.restored_children())
            .unwrap_or_default()
    }

    async fn recovery_request<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<T, String>>) -> RecoveryCommand,
    ) -> Result<T, String> {
        let (reply, result) = oneshot::channel();
        self.recovery
            .send(request(reply))
            .await
            .map_err(|_| "agent recovery actor stopped".to_owned())?;
        result
            .await
            .map_err(|_| "agent recovery operation was not acknowledged".to_owned())?
    }

    async fn report_recovery_failure(&self, error: String) {
        tracing::error!(%error, "agent recovery persistence failed");
        self.update(|status| {
            status.last_error = Some(format!("Cannot persist agent recovery: {error}"));
        })
        .await;
    }

    pub async fn bind_recovery(
        &self,
        store: Arc<crate::store::session::SessionStoreHandle>,
        id: SessionId,
        restoration: Option<crate::store::session::SessionRestoreState>,
        parent_agent_id: Option<AgentId>,
    ) -> Result<crate::store::session::AgentRecoveryState, String> {
        self.recovery_request(|reply| RecoveryCommand::Bind {
            store,
            id,
            restoration,
            parent_agent_id,
            reply,
        })
        .await
    }

    pub async fn reserve_startup(
        &self,
        store: Arc<crate::store::session::SessionStoreHandle>,
        reservation: crate::store::session::StartupReservation,
    ) -> Result<Vec<protocol::QueuedMessageEntry>, String> {
        self.recovery_request(|reply| RecoveryCommand::Reserve {
            store,
            reservation: Box::new(reservation),
            reply,
        })
        .await
    }

    pub async fn promote_reservation(
        &self,
        store: Arc<crate::store::session::SessionStoreHandle>,
        id: SessionId,
        restore_state: Option<crate::store::session::SessionRestoreState>,
        parent_agent_id: Option<AgentId>,
    ) -> Result<(), String> {
        self.recovery_request(|reply| RecoveryCommand::Promote {
            store,
            id,
            restore_state,
            parent_agent_id,
            reply,
        })
        .await
    }

    pub async fn persist_queued_messages(
        &self,
        messages: Vec<protocol::QueuedMessageEntry>,
    ) -> Result<(), String> {
        let result = self
            .recovery_request(|reply| RecoveryCommand::Queue { messages, reply })
            .await;
        if let Err(error) = &result {
            tracing::error!(%error, "cannot persist queued messages");
        }
        result
    }

    pub async fn withdraw_recovery(&self) {
        let started = std::time::Instant::now();
        tracing::info!(target: "server::agent_close", "recovery withdrawal requested");
        #[cfg(feature = "test-support")]
        if let Some(gates) = self.recovery_test_gates.get() {
            crate::host::notify_spawn_operation_test_gate_inner(&gates.withdrawing);
        }
        let result = self
            .recovery_request(|reply| RecoveryCommand::Withdraw {
                queued_at: std::time::Instant::now(),
                reply,
            })
            .await;
        self.update(|status| status.close_recovery_error = result.as_ref().err().cloned())
            .await;
        if let Err(error) = result {
            self.report_recovery_failure(error).await;
        }
        tracing::info!(target: "server::agent_close", elapsed_ms = started.elapsed().as_millis(), "recovery withdrawal acknowledged");
    }

    pub async fn admit_dispatch(&self, class: DispatchClass) -> DispatchAdmission {
        match self
            .recovery_request(|reply| RecoveryCommand::Admit { class, reply })
            .await
        {
            Ok(admission) => admission,
            Err(error) => {
                self.report_recovery_failure(error).await;
                DispatchAdmission::Unrecorded
            }
        }
    }

    pub async fn persist_recovery(&self, marker: Option<crate::store::session::TurnRecovery>) {
        if let Err(error) = self
            .recovery_request(|reply| RecoveryCommand::Persist { marker, reply })
            .await
        {
            self.report_recovery_failure(error).await;
        }
    }

    pub async fn prepare_restart(&self) {
        if let Err(error) = self
            .recovery_request(|reply| RecoveryCommand::PrepareRestart { reply })
            .await
        {
            self.report_recovery_failure(error).await;
        }
    }

    pub async fn wait_for_restart(&self) {
        self.restart_requested.cancelled().await;
    }

    /// A restart stop has begun for this agent, so no new backend work may
    /// start even if its current turn ends before the stop command arrives.
    pub fn restarting(&self) -> bool {
        self.restarting.load(Ordering::Acquire)
    }

    pub async fn update<F>(&self, update: F)
    where
        F: FnOnce(&mut AgentStatus),
    {
        self.status.send_modify(|status| {
            let lifecycle = status.timing_lifecycle();
            let from = status.status();
            let was_active = status.is_active();
            let had_background_work = status.has_background_work;
            let prior_goal_status = status.goal.as_ref().map(|goal| goal.status);
            update(status);
            let to = status.status();
            let goal_status_changed = prior_goal_status.is_some()
                && prior_goal_status != status.goal.as_ref().map(|goal| goal.status);
            if from != to
                || was_active != status.is_active()
                || goal_status_changed
                || had_background_work != status.has_background_work
            {
                let _ = self.transition_tx.send(AgentStatusTransition {
                    agent_id: self.agent_id.clone(),
                    from,
                    to,
                    goal: status.goal.clone(),
                    goal_status_changed,
                    pending_user_response: status.pending_user_response,
                    has_queued_messages: status.has_queued_messages,
                    has_background_work: status.has_background_work,
                    restored_without_live_turn: status.restored_without_live_turn,
                });
            }
            // Stamped under the status write so edges keep mutation order.
            let next_lifecycle = status.timing_lifecycle();
            if next_lifecycle != lifecycle
                && let Some(edges) = self.timing_edges.borrow().as_ref()
            {
                let _ = edges.send(TimingEdge {
                    at: tokio::time::Instant::now(),
                    lifecycle: next_lifecycle,
                });
            }
        });

        let next = self.status_change_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.status_change_tx.send(next);
    }

    pub async fn snapshot(&self) -> AgentStatus {
        self.current()
    }

    pub fn agent_id(&self) -> &AgentId {
        &self.agent_id
    }

    pub fn current(&self) -> AgentStatus {
        self.status.borrow().clone()
    }

    /// Routes every later lifecycle edge to `edges`, starting with the
    /// current lifecycle, replacing any previous actor's receiver.
    pub fn attach_timing(&self, edges: mpsc::UnboundedSender<TimingEdge>) {
        self.status.send_if_modified(|status| {
            let _ = edges.send(TimingEdge {
                at: tokio::time::Instant::now(),
                lifecycle: status.timing_lifecycle(),
            });
            self.timing_edges.send_replace(Some(edges));
            false
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InitialAgentAlias {
    pub name: String,
    pub persistence: InitialAgentAliasPersistence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InitialAgentAliasPersistence {
    User,
    GeneratedIfNoUserAlias,
}

/// A new provider session whose chat opens with another session's transcript.
pub(crate) struct InheritedHistory {
    pub session_id: SessionId,
    /// Told whether the transcript was copied.
    pub imported: oneshot::Sender<Result<(), String>>,
}

pub(crate) struct ResolvedSpawnRequest {
    /// Owner of a top-level chat. A sub-agent takes its live parent's owner.
    pub owner: Option<protocol::ProfileId>,
    pub tyde_permissions: protocol::AgentTydePermissions,
    pub restoration: Option<Arc<RestorationAdmission>>,
    pub name: String,
    pub origin: AgentOrigin,
    pub custom_agent_id: Option<CustomAgentId>,
    pub team_id: Option<TeamId>,
    pub team_member_id: Option<TeamMemberId>,
    pub workflow: Option<AgentWorkflowMetadata>,
    pub parent_agent_id: Option<AgentId>,
    pub parent_session_id: Option<SessionId>,
    pub project_id: Option<ProjectId>,
    pub backend_kind: BackendKind,
    pub launch_profile_id: Option<protocol::LaunchProfileId>,
    pub workspace_roots: Vec<String>,
    pub initial_input: Option<SendMessagePayload>,
    pub cost_hint: Option<SpawnCostHint>,
    pub session_settings: Option<SessionSettingsValues>,
    pub session_settings_schema: Option<SessionSettingsSchema>,
    pub backend_config: protocol::BackendConfigValues,
    /// Which ACP agent to launch, resolved from `launch_profile_id`. Only set
    /// for [`BackendKind::Kiro`].
    pub acp_agent: Option<protocol::AcpAgentSpec>,
    pub resolved_spawn_config: ResolvedSpawnConfig,
    pub resume_session_id: Option<SessionId>,
    pub fork_from_session_id: Option<SessionId>,
    pub inherited_history: Option<InheritedHistory>,
    pub startup_warning: Option<String>,
    pub startup_failure: Option<AgentStartupFailure>,
    pub initial_alias: Option<InitialAgentAlias>,
    /// When true, all backend spawns use MockBackend regardless of backend_kind.
    /// Set by the test fixture.
    pub use_mock_backend: bool,
    /// Test-only behavior reserved for this mock backend launch.
    pub mock_launch: Option<crate::backend::mock::MockLaunch>,
}

#[derive(Clone, Debug)]
pub(crate) struct AgentStartupFailure {
    pub code: AgentErrorCode,
    pub message: String,
}

impl AgentStartupFailure {
    pub fn backend_failed(message: impl Into<String>) -> Self {
        Self {
            code: AgentErrorCode::BackendFailed,
            message: message.into(),
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: AgentErrorCode::Internal,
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

pub(crate) struct RelaySpawnRequest {
    pub created_at_ms: u64,
    pub name: String,
    pub input_origin: protocol::MessageOrigin,
    pub origin: AgentOrigin,
    pub custom_agent_id: Option<CustomAgentId>,
    pub parent_agent_id: AgentId,
    pub project_id: Option<ProjectId>,
    pub backend_kind: BackendKind,
    pub workspace_roots: Vec<String>,
    pub session_id: SessionId,
    pub workflow: Option<AgentWorkflowMetadata>,
}

pub(crate) struct SpawnedAgent {
    pub start: AgentStartPayload,
    pub handle: AgentHandle,
    pub session_binding_rx: oneshot::Receiver<Result<SessionId, String>>,
}

pub(crate) struct SpawnedRelayAgent {
    pub start: AgentStartPayload,
    pub handle: AgentHandle,
}

struct AgentEntry {
    handle: AgentHandle,
    status_handle: AgentStatusHandle,
    access_mode: BackendAccessMode,
    parent_agent_id: Option<AgentId>,
}

struct PendingOwner {
    change: u64,
    owner: Option<protocol::ProfileId>,
    handle: AgentHandle,
}

/// One live agent's part of an ownership change, until it is saved.
pub(crate) struct OwnerChange {
    pub agent_id: AgentId,
    pub owner: Option<protocol::ProfileId>,
    pub handle: AgentHandle,
    /// Closes without an answer when the agent stopped before saving.
    pub saved: oneshot::Receiver<Result<(), String>>,
    change: u64,
}

pub(crate) struct LiveChat {
    pub agent_id: AgentId,
    pub start: AgentStartPayload,
    pub owner: Option<protocol::ProfileId>,
}

impl AgentRegistry {
    pub fn new() -> Self {
        let (status_change_tx, _status_change_rx) = watch::channel(0);
        let (transition_tx, _transition_rx) = broadcast::channel(AGENT_STATUS_TRANSITION_CAPACITY);
        Self {
            agents: HashMap::new(),
            pending_owners: HashMap::new(),
            owner_changes: 0,
            discovery_tx: watch::channel(AgentControlDiscoveryCatalog::new()).0,
            status_change_tx,
            status_change_counter: Arc::new(AtomicU64::new(0)),
            transition_tx,
        }
    }

    pub fn spawn(
        &mut self,
        mut request: ResolvedSpawnRequest,
        resumed_identity: Option<AgentId>,
        agent_control_mcp: &AgentControlMcpHandle,
        runtime: AgentActorRuntimeResources,
    ) -> SpawnedAgent {
        let agent_id = request
            .restoration
            .as_ref()
            .and_then(|admission| admission.agent_id.clone())
            .or(resumed_identity)
            .unwrap_or_else(|| AgentId(Uuid::new_v4().to_string()));
        for server in &mut request.resolved_spawn_config.mcp_servers {
            if !matches!(
                server.name.as_str(),
                AGENT_CONTROL_MCP_SERVER_NAME
                    | AGENT_CONTROL_AWAIT_MCP_SERVER_NAME
                    | TYCHAT_MCP_SERVER_NAME
                    | "tyde-config"
                    | REVIEW_FEEDBACK_MCP_SERVER_NAME
                    | WORKFLOW_PROGRESS_MCP_SERVER_NAME
            ) {
                continue;
            }
            let McpTransportConfig::Http { url, headers, .. } = &mut server.transport else {
                panic!("Tyde injected MCP servers must use HTTP transport");
            };
            if matches!(
                server.name.as_str(),
                AGENT_CONTROL_MCP_SERVER_NAME
                    | AGENT_CONTROL_AWAIT_MCP_SERVER_NAME
                    | TYCHAT_MCP_SERVER_NAME
                    | "tyde-config"
            ) {
                headers.insert(
                    axum::http::header::AUTHORIZATION.as_str().to_owned(),
                    agent_control_mcp.caller(&agent_id).authorization,
                );
            } else if matches!(
                server.name.as_str(),
                REVIEW_FEEDBACK_MCP_SERVER_NAME | WORKFLOW_PROGRESS_MCP_SERVER_NAME
            ) {
                *url = mcp_url_for_agent(url, &agent_id);
            }
        }
        let start = AgentStartPayload {
            owner: self.owner_of(request.parent_agent_id.as_ref(), request.owner.take()),
            tyde_permissions: request.tyde_permissions,
            swarm_membership: request
                .resolved_spawn_config
                .swarm_binding
                .as_ref()
                .map(|binding| binding.membership.clone()),
            agent_id: agent_id.clone(),
            name: request.name.clone(),
            origin: request.origin,
            backend_kind: request.backend_kind,
            launch_profile_id: request.launch_profile_id.clone(),
            workspace_roots: request.workspace_roots.clone(),
            custom_agent_id: request.custom_agent_id.clone(),
            team_id: request.team_id.clone(),
            team_member_id: request.team_member_id.clone(),
            workflow: request.workflow.clone(),
            project_id: request.project_id.clone(),
            parent_agent_id: request.parent_agent_id.clone(),
            session_id: request.resume_session_id.clone(),
            created_at_ms: now_ms(),
        };

        let access_mode = request.resolved_spawn_config.access_mode;
        let scope = match &request.resolved_spawn_config.swarm_binding {
            Some(binding) => AgentControlDiscoveryScope::Swarm(binding.workspace_policy),
            None => AgentControlDiscoveryScope::Ordinary,
        };
        let start_tx = self.publish_discovery(&start, scope);
        let status_handle = self.next_status_handle(agent_id.clone());
        let (handle, session_binding_rx) = spawn_agent_actor(
            agent_id.clone(),
            start_tx,
            request,
            runtime.with_status(status_handle.clone()),
        );

        let previous = self.agents.insert(
            agent_id.clone(),
            AgentEntry {
                handle: handle.clone(),
                status_handle,
                access_mode,
                parent_agent_id: start.parent_agent_id.clone(),
            },
        );
        assert!(
            previous.is_none(),
            "agent registry attempted to insert duplicate agent_id {}",
            agent_id
        );

        SpawnedAgent {
            start,
            handle,
            session_binding_rx,
        }
    }

    pub fn spawn_relay(
        &mut self,
        request: RelaySpawnRequest,
        receivers: RelayEventReceivers,
        runtime: RelayAgentRuntimeResources,
    ) -> SpawnedRelayAgent {
        let agent_id = AgentId(Uuid::new_v4().to_string());
        let start = AgentStartPayload {
            owner: self.owner_of(Some(&request.parent_agent_id), None),
            tyde_permissions: Default::default(),
            swarm_membership: None,
            agent_id: agent_id.clone(),
            name: request.name.clone(),
            origin: request.origin,
            backend_kind: request.backend_kind,
            launch_profile_id: None,
            workspace_roots: request.workspace_roots.clone(),
            custom_agent_id: request.custom_agent_id.clone(),
            team_id: None,
            team_member_id: None,
            workflow: request.workflow.clone(),
            project_id: request.project_id.clone(),
            parent_agent_id: Some(request.parent_agent_id.clone()),
            session_id: Some(request.session_id.clone()),
            created_at_ms: request.created_at_ms,
        };

        let start_tx = self.publish_discovery(&start, AgentControlDiscoveryScope::Ordinary);
        let status_handle = self.next_status_handle(agent_id.clone());
        let handle = spawn_relay_agent_actor(
            agent_id.clone(),
            start_tx,
            request.input_origin,
            receivers,
            runtime,
            request.session_id,
            status_handle.clone(),
        );

        let previous = self.agents.insert(
            agent_id.clone(),
            AgentEntry {
                handle: handle.clone(),
                status_handle,
                access_mode: BackendAccessMode::Unrestricted,
                parent_agent_id: start.parent_agent_id.clone(),
            },
        );
        assert!(
            previous.is_none(),
            "agent registry attempted to insert duplicate relay agent_id {}",
            agent_id
        );

        SpawnedRelayAgent { start, handle }
    }

    fn owner_of(
        &self,
        parent: Option<&AgentId>,
        requested: Option<protocol::ProfileId>,
    ) -> Option<protocol::ProfileId> {
        match parent.and_then(|parent| self.live_chat(parent)) {
            Some(parent) => parent.owner,
            None => requested,
        }
    }

    fn live_chat(&self, agent_id: &AgentId) -> Option<LiveChat> {
        let start = self.agents.get(agent_id)?.handle.snapshot();
        Some(LiveChat {
            agent_id: agent_id.clone(),
            owner: match self.pending_owners.get(agent_id) {
                Some(pending) => pending.owner.clone(),
                None => start.owner.clone(),
            },
            start,
        })
    }

    pub fn live_chats(&self) -> Vec<LiveChat> {
        self.agents
            .keys()
            .filter_map(|agent_id| self.live_chat(agent_id))
            .collect()
    }

    /// Asks a live agent to save and publish its new owner. The caller must
    /// settle the returned change.
    pub fn change_owner(
        &mut self,
        agent_id: &AgentId,
        owner: Option<protocol::ProfileId>,
    ) -> Option<OwnerChange> {
        let handle = self.agents.get(agent_id)?.handle.clone();
        if let Some(session) = handle.snapshot().session_id {
            self.supersede_owner_changes(&HashSet::from([session]));
        }
        self.owner_changes += 1;
        self.pending_owners.insert(
            agent_id.clone(),
            PendingOwner {
                change: self.owner_changes,
                owner: owner.clone(),
                handle: handle.clone(),
            },
        );
        Some(OwnerChange {
            agent_id: agent_id.clone(),
            saved: handle.set_owner(owner.clone()),
            owner,
            handle,
            change: self.owner_changes,
        })
    }

    /// A later change to these saved chats wins over any still being saved.
    pub fn supersede_owner_changes(&mut self, sessions: &HashSet<SessionId>) {
        self.pending_owners.retain(|_, pending| {
            pending
                .handle
                .snapshot()
                .session_id
                .is_none_or(|session| !sessions.contains(&session))
        });
    }

    /// From here on the agent's own owner counts again. False when a later
    /// change already took over.
    pub fn settle_owner_change(&mut self, change: &OwnerChange) -> bool {
        let current = self
            .pending_owners
            .get(&change.agent_id)
            .is_some_and(|pending| pending.change == change.change);
        if current {
            self.pending_owners.remove(&change.agent_id);
        }
        current
    }

    fn publish_discovery(
        &self,
        start: &AgentStartPayload,
        scope: AgentControlDiscoveryScope,
    ) -> watch::Sender<AgentStartPayload> {
        let (start_tx, start_rx) = watch::channel(start.clone());
        self.discovery_tx.send_modify(|catalog| {
            let previous = catalog.insert(
                start.agent_id.clone(),
                AgentControlDiscoveryEntry {
                    start: start_rx,
                    parent_agent_id: start.parent_agent_id.clone(),
                    scope,
                },
            );
            assert!(
                previous.is_none(),
                "agent-control discovery attempted to publish duplicate agent_id {}",
                start.agent_id
            );
        });
        start_tx
    }

    pub(crate) fn subscribe_agent_control_discovery(
        &self,
    ) -> watch::Receiver<AgentControlDiscoveryCatalog> {
        self.discovery_tx.subscribe()
    }

    pub fn remove_agent(&mut self, agent_id: &AgentId) -> Option<AgentHandle> {
        self.discovery_tx
            .send_if_modified(|catalog| catalog.remove(agent_id).is_some());
        let removed = self.agents.remove(agent_id).map(|entry| entry.handle);
        if removed.is_some() {
            let next = self.status_change_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let _ = self.status_change_tx.send(next);
        }
        removed
    }

    pub fn agent_handle(&self, agent_id: &AgentId) -> Option<AgentHandle> {
        self.agents.get(agent_id).map(|entry| entry.handle.clone())
    }

    pub fn agent_status_handle(&self, agent_id: &AgentId) -> Option<AgentStatusHandle> {
        self.agents
            .get(agent_id)
            .map(|entry| entry.status_handle.clone())
    }

    pub fn agent_access_mode(&self, agent_id: &AgentId) -> Option<BackendAccessMode> {
        self.agents.get(agent_id).map(|entry| entry.access_mode)
    }

    pub fn parent_agent_id(&self, agent_id: &AgentId) -> Option<AgentId> {
        self.agents.get(agent_id)?.parent_agent_id.clone()
    }

    /// Moves an agent's live children to its replacement and returns them.
    /// Native sub-agents stay: they live inside the old provider process.
    pub(crate) fn reparent_children(
        &mut self,
        from: &AgentId,
        to: &AgentId,
    ) -> Vec<(AgentId, AgentHandle)> {
        let mut moved = Vec::new();
        for (agent_id, entry) in &mut self.agents {
            if agent_id != to
                && entry.parent_agent_id.as_ref() == Some(from)
                && !entry.handle.is_closing()
                && entry.handle.snapshot().origin != AgentOrigin::BackendNative
            {
                entry.parent_agent_id = Some(to.clone());
                moved.push((agent_id.clone(), entry.handle.clone()));
            }
        }
        self.discovery_tx.send_if_modified(|catalog| {
            for (agent_id, _) in &moved {
                if let Some(entry) = catalog.get_mut(agent_id) {
                    entry.parent_agent_id = Some(to.clone());
                }
            }
            !moved.is_empty()
        });
        moved
    }

    pub fn has_background_work(&self, agent_id: &AgentId) -> bool {
        let Some(entry) = self.agents.get(agent_id) else {
            return false;
        };
        let status = entry.status_handle.current();
        if status.terminated {
            return false;
        }
        if status.has_background_work {
            return true;
        }
        for child in self.agents.values() {
            if child.parent_agent_id.as_ref() == Some(agent_id)
                && child.status_handle.current().is_active()
            {
                return true;
            }
        }
        false
    }

    pub fn agent_ids(&self) -> Vec<AgentId> {
        self.agents.keys().cloned().collect()
    }

    pub fn agent_depth(&self, agent_id: &AgentId) -> Option<u8> {
        let mut current = agent_id;
        let mut depth = 1_u8;
        let mut visited = HashSet::new();
        loop {
            if !visited.insert(current.clone()) {
                return None;
            }
            let entry = self.agents.get(current)?;
            let Some(parent_agent_id) = entry.parent_agent_id.as_ref() else {
                return Some(depth);
            };
            depth = depth.checked_add(1)?;
            current = parent_agent_id;
        }
    }

    pub fn agent_subtree_post_order(&self, agent_id: &AgentId) -> Vec<(AgentId, AgentHandle)> {
        if !self.agents.contains_key(agent_id) {
            return Vec::new();
        }

        let mut children_by_parent: HashMap<AgentId, Vec<AgentId>> = HashMap::new();
        for (candidate_id, entry) in &self.agents {
            if let Some(parent_agent_id) = &entry.parent_agent_id {
                children_by_parent
                    .entry(parent_agent_id.clone())
                    .or_default()
                    .push(candidate_id.clone());
            }
        }
        for children in children_by_parent.values_mut() {
            children.sort_by(|left, right| left.0.cmp(&right.0));
        }

        let mut visited = HashSet::new();
        let mut ordered = Vec::new();
        collect_agent_subtree_post_order(
            agent_id,
            &self.agents,
            &children_by_parent,
            &mut visited,
            &mut ordered,
        );
        ordered
    }

    pub fn notify_usage_changed(&self) {
        let next = self.status_change_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.status_change_tx.send(next);
    }

    pub fn subscribe_status_changes(&self) -> watch::Receiver<u64> {
        self.status_change_tx.subscribe()
    }

    pub fn subscribe_status_transitions(&self) -> broadcast::Receiver<AgentStatusTransition> {
        self.transition_tx.subscribe()
    }

    fn next_status_handle(&self, agent_id: AgentId) -> AgentStatusHandle {
        AgentStatusHandle::with_notifier(
            agent_id,
            self.status_change_tx.clone(),
            Arc::clone(&self.status_change_counter),
            self.transition_tx.clone(),
        )
    }
}

fn collect_agent_subtree_post_order(
    agent_id: &AgentId,
    agents: &HashMap<AgentId, AgentEntry>,
    children_by_parent: &HashMap<AgentId, Vec<AgentId>>,
    visited: &mut HashSet<AgentId>,
    ordered: &mut Vec<(AgentId, AgentHandle)>,
) {
    if !visited.insert(agent_id.clone()) {
        return;
    }

    if let Some(children) = children_by_parent.get(agent_id) {
        for child_id in children {
            collect_agent_subtree_post_order(
                child_id,
                agents,
                children_by_parent,
                visited,
                ordered,
            );
        }
    }

    if let Some(entry) = agents.get(agent_id) {
        ordered.push((agent_id.clone(), entry.handle.clone()));
    }
}
