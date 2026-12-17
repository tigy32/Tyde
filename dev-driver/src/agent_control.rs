use settings_model::{HostBootstrapPayload, HostSettingsPayload};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use client::ClientConfig;
use protocol::{
    AGENT_CONTROL_DEFAULT_READ_LIMIT, AGENT_CONTROL_DEFAULT_READ_MAX_BYTES,
    AGENT_CONTROL_MAX_READ_LIMIT, AGENT_CONTROL_MAX_READ_MAX_BYTES, AgentActivity,
    AgentActivityChangedPayload, AgentBootstrapEvent, AgentBootstrapPayload,
    AgentControlLatestOutput, AgentControlReadDebugResult, AgentControlReadResult,
    AgentControlStatus, AgentErrorPayload, AgentId, AgentRenamedPayload, AgentStartPayload,
    BackendAccessMode, BackendCapacityPayload, BackendCapacitySnapshot, BackendCapacityState,
    BackendConfigSchemasPayload, BackendKind, CapacityReport, ChatEvent,
    ContextCompactionCapabilityPayload, ContextCompactionNotifyPayload, Envelope, FrameKind,
    LaunchProfileCatalog, LaunchProfileCatalogPayload, LaunchProfileEntry, LaunchProfileId,
    MessageSender, NewAgentPayload, ProjectId, SendMessagePayload, SessionId, SessionSchemaEntry,
    SessionSchemasPayload, SessionSettingsValues, SpawnAgentParams, SpawnAgentPayload,
    SpawnCostHint, StreamPath, TeamContextCompactionNotifyPayload, cap_agent_control_events,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use settings_model::HostSettings;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use uuid::Uuid;

const SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
const BOOTSTRAP_QUIET_PERIOD: Duration = Duration::from_millis(50);
const COMMAND_BUFFER: usize = 32;
const AGENT_CONTROL_HOST_BIND_ENV: &str = "TYDE_AGENT_CONTROL_HOST_BIND_ADDR";
const LEGACY_DEV_HOST_BIND_ENV: &str = "TYDE_DEV_HOST_BIND_ADDR";
const AGENT_CONTROL_HOST_UDS_ENV: &str = "TYDE_AGENT_CONTROL_HOST_UDS_PATH";

#[derive(Debug, Clone)]
struct AgentState {
    agent_id: AgentId,
    name: String,
    backend_kind: BackendKind,
    workspace_roots: Vec<String>,
    project_id: Option<ProjectId>,
    parent_agent_id: Option<AgentId>,
    logical_session_id: Option<SessionId>,
    created_at_ms: u64,
    instance_stream: StreamPath,
    /// True between StreamStart and StreamEnd.
    is_thinking: bool,
    /// True after at least one turn has completed since the last send/spawn.
    turn_completed: bool,
    /// The server's published activity for the agent.
    activity: AgentActivity,
    /// Set when a fatal AgentError arrives.
    terminated: bool,
    last_error: Option<String>,
    activity_counter: u64,
    event_log: Vec<Envelope>,
    latest_output: AgentControlLatestOutput,
}

impl AgentState {
    /// An agent is "active" (worth waiting on) if it's currently thinking
    /// or hasn't completed its first turn yet and hasn't terminated.
    fn is_active(&self) -> bool {
        !self.terminated && (self.is_thinking || !self.turn_completed)
    }

    /// Derived status for MCP API responses.
    fn status(&self) -> AgentControlStatus {
        if self.terminated && self.last_error.is_some() {
            AgentControlStatus::Failed
        } else if !self.terminated && self.activity == AgentActivity::AwaitingUser {
            AgentControlStatus::AwaitingUser
        } else if self.is_active() {
            AgentControlStatus::Thinking
        } else {
            AgentControlStatus::Idle
        }
    }
}

#[derive(Debug, Clone, Default)]
struct SnapshotState {
    host_settings: Option<HostSettings>,
    launch_profile_catalog: LaunchProfileCatalog,
    session_schemas: Vec<SessionSchemaEntry>,
    backend_capacity: HashMap<BackendKind, BackendCapacitySnapshot>,
    agents: HashMap<AgentId, AgentState>,
    direct_agent_ids: HashSet<AgentId>,
    connection_error: Option<String>,
    version: u64,
}

#[derive(Debug)]
struct PendingSpawn {
    expected_name: Option<String>,
    expected_backend_kind: BackendKind,
    expected_workspace_roots: Vec<String>,
    expected_project_id: Option<ProjectId>,
    expected_parent_agent_id: Option<AgentId>,
    reply: oneshot::Sender<Result<SpawnAgentResult, String>>,
}

impl PendingSpawn {
    fn matches(&self, payload: &NewAgentPayload) -> bool {
        self.expected_name
            .as_ref()
            .is_none_or(|expected_name| payload.name == *expected_name)
            && payload.backend_kind == self.expected_backend_kind
            && payload.workspace_roots == self.expected_workspace_roots
            && payload.project_id == self.expected_project_id
            && payload.parent_agent_id == self.expected_parent_agent_id
    }
}

struct RuntimeState {
    snapshot: SnapshotState,
    pending_spawn: Option<PendingSpawn>,
}

impl RuntimeState {
    fn new() -> Self {
        Self {
            snapshot: SnapshotState::default(),
            pending_spawn: None,
        }
    }
}

enum Command {
    Spawn {
        request: SpawnRequest,
        reply: oneshot::Sender<Result<SpawnAgentResult, String>>,
    },
    SendMessage {
        agent_id: AgentId,
        message: String,
        interrupt: bool,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Interrupt {
        agent_id: AgentId,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

#[derive(Debug, Clone)]
pub enum AgentControlTarget {
    Tcp(SocketAddr),
    Uds(PathBuf),
}

impl AgentControlTarget {
    pub fn from_args_env(args: &[String]) -> Result<Self, String> {
        match args {
            [flag, value] if flag == "--tcp" => {
                let addr = value
                    .parse::<SocketAddr>()
                    .map_err(|err| format!("invalid --tcp address '{value}': {err}"))?;
                Ok(Self::Tcp(addr))
            }
            [flag, value] if flag == "--uds" => Ok(Self::Uds(PathBuf::from(value))),
            [] => Self::from_env(),
            _ => Err(
                "usage: tyde-dev-driver agent-control [--tcp 127.0.0.1:7777 | --uds /path/to/socket]"
                    .to_string(),
            ),
        }
    }

    fn from_env() -> Result<Self, String> {
        let tcp = std::env::var(AGENT_CONTROL_HOST_BIND_ENV)
            .ok()
            .or_else(|| std::env::var(LEGACY_DEV_HOST_BIND_ENV).ok());
        let uds = std::env::var(AGENT_CONTROL_HOST_UDS_ENV).ok();

        match (tcp, uds) {
            (Some(addr), None) => {
                let addr = addr.parse::<SocketAddr>().map_err(|err| {
                    format!(
                        "invalid {AGENT_CONTROL_HOST_BIND_ENV}/{LEGACY_DEV_HOST_BIND_ENV} value '{addr}': {err}"
                    )
                })?;
                Ok(Self::Tcp(addr))
            }
            (None, Some(path)) => Ok(Self::Uds(PathBuf::from(path))),
            (Some(_), Some(_)) => Err(format!(
                "set either {AGENT_CONTROL_HOST_BIND_ENV} or {AGENT_CONTROL_HOST_UDS_ENV}, not both"
            )),
            (None, None) => Err(format!(
                "missing target endpoint; pass --tcp/--uds or set {AGENT_CONTROL_HOST_BIND_ENV}"
            )),
        }
    }
}

#[derive(Clone)]
pub struct AgentControlHandle {
    command_tx: mpsc::Sender<Command>,
    snapshot_rx: watch::Receiver<SnapshotState>,
    enforce_direct_targets: bool,
}

impl AgentControlHandle {
    pub async fn connect(target: AgentControlTarget) -> Result<Self, String> {
        let connection = match target {
            AgentControlTarget::Tcp(addr) => {
                let stream = TcpStream::connect(addr)
                    .await
                    .map_err(|err| format!("failed to connect to host endpoint {addr}: {err}"))?;
                client::connect(&ClientConfig::current(), stream)
                    .await
                    .map_err(|err| format!("Tyde host handshake failed: {err:?}"))?
            }
            AgentControlTarget::Uds(path) => client::connect_uds(&path, &ClientConfig::current())
                .await
                .map_err(|err| {
                    format!("Tyde host handshake failed for {}: {err:?}", path.display())
                })?,
        };

        Self::from_connection_with_scope(connection, true).await
    }

    pub async fn from_connection(connection: client::Connection) -> Result<Self, String> {
        Self::from_connection_with_scope(connection, false).await
    }

    async fn from_connection_with_scope(
        connection: client::Connection,
        enforce_direct_targets: bool,
    ) -> Result<Self, String> {
        let (command_tx, command_rx) = mpsc::channel(COMMAND_BUFFER);
        let (snapshot_tx, snapshot_rx) = watch::channel(SnapshotState::default());
        let (ready_tx, ready_rx) = oneshot::channel();

        tokio::spawn(async move {
            run_runtime(connection, command_rx, snapshot_tx, ready_tx).await;
        });

        ready_rx
            .await
            .map_err(|_| "agent-control runtime exited before bootstrap completed".to_string())??;

        Ok(Self {
            command_tx,
            snapshot_rx,
            enforce_direct_targets,
        })
    }

    pub async fn spawn_agent(&self, request: SpawnRequest) -> Result<SpawnAgentResult, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(Command::Spawn {
                request,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "agent-control runtime is not available".to_string())?;

        timeout(SPAWN_TIMEOUT, reply_rx)
            .await
            .map_err(|_| "timed out waiting for Tyde to announce the new agent".to_string())?
            .map_err(|_| "agent-control runtime dropped spawn response".to_string())?
    }

    pub async fn send_message(&self, agent_id: AgentId, message: String) -> Result<(), String> {
        self.send_message_with_interrupt(agent_id, message, false)
            .await
    }

    pub async fn send_message_with_interrupt(
        &self,
        agent_id: AgentId,
        message: String,
        interrupt: bool,
    ) -> Result<(), String> {
        self.authorize_target(&agent_id)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(Command::SendMessage {
                agent_id,
                message,
                interrupt,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "agent-control runtime is not available".to_string())?;

        reply_rx
            .await
            .map_err(|_| "agent-control runtime dropped send_message response".to_string())?
    }

    pub async fn interrupt(&self, agent_id: AgentId) -> Result<(), String> {
        self.authorize_target(&agent_id)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.command_tx
            .send(Command::Interrupt {
                agent_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "agent-control runtime is not available".to_string())?;

        reply_rx
            .await
            .map_err(|_| "agent-control runtime dropped interrupt response".to_string())?
    }

    fn snapshot(&self) -> SnapshotState {
        self.snapshot_rx.borrow().clone()
    }

    fn authorize_target(&self, agent_id: &AgentId) -> Result<(), String> {
        if self.enforce_direct_targets {
            ensure_direct_agent(&self.snapshot(), agent_id)
        } else {
            Ok(())
        }
    }

    pub async fn list_agents(&self) -> Vec<AgentOverview> {
        let snapshot = self.snapshot();
        direct_agent_overviews(&snapshot)
    }

    pub fn list_launch_options(&self) -> ListLaunchOptionsResult {
        let snapshot = self.snapshot();
        let mut backend_limits = snapshot
            .backend_capacity
            .into_values()
            .filter_map(|snapshot| {
                let report = match snapshot.state {
                    BackendCapacityState::Known { report }
                    | BackendCapacityState::Stale { report, .. } => report,
                    _ => return None,
                };
                Some(BackendKnownLimits {
                    backend_kind: snapshot.backend_kind,
                    report,
                    retrieved_at_ms: snapshot.retrieved_at_ms,
                })
            })
            .collect::<Vec<_>>();
        backend_limits.sort_by_key(|limits| match limits.backend_kind {
            BackendKind::Kiro => 0,
            BackendKind::Claude => 1,
            BackendKind::Codex => 2,
            BackendKind::Antigravity => 3,
            BackendKind::Hermes => 4,
            BackendKind::Grok => 5,
            BackendKind::Bob => 9,
            BackendKind::Opencode => 6,
            BackendKind::Muse => 7,
            BackendKind::Tycode => 8,
        });
        ListLaunchOptionsResult {
            catalog: snapshot.launch_profile_catalog,
            default_backend: snapshot
                .host_settings
                .as_ref()
                .and_then(|settings| settings.default_backend),
            session_schemas: snapshot.session_schemas,
            launch_profile_preference: snapshot
                .host_settings
                .as_ref()
                .map(|settings| settings.delegation_launch_profile_order.clone())
                .unwrap_or_default(),
            backend_limits,
        }
    }

    pub async fn read_agent(&self, agent_id: AgentId) -> Result<AgentControlReadResult, String> {
        let snapshot = self.snapshot();
        if self.enforce_direct_targets {
            ensure_direct_agent(&snapshot, &agent_id)?;
        }
        let agent = snapshot
            .agents
            .get(&agent_id)
            .ok_or_else(|| format!("unknown agent_id {}", agent_id.0))?;
        Ok(AgentControlReadResult {
            agent_id,
            status: agent.status(),
            output: agent.latest_output.output().clone(),
        })
    }

    pub async fn read_agent_debug(
        &self,
        agent_id: AgentId,
        after_seq: Option<u64>,
        limit: Option<u32>,
        max_bytes: Option<u32>,
    ) -> Result<AgentControlReadDebugResult, String> {
        let limit = limit
            .map(|value| value as usize)
            .unwrap_or(AGENT_CONTROL_DEFAULT_READ_LIMIT);
        if limit == 0 {
            return Err("limit must be greater than zero".to_string());
        }
        if limit > AGENT_CONTROL_MAX_READ_LIMIT {
            return Err(format!("limit must be <= {AGENT_CONTROL_MAX_READ_LIMIT}"));
        }
        let max_bytes = max_bytes
            .map(|value| value as usize)
            .unwrap_or(AGENT_CONTROL_DEFAULT_READ_MAX_BYTES);
        if max_bytes == 0 {
            return Err("max_bytes must be greater than zero".to_string());
        }
        if max_bytes > AGENT_CONTROL_MAX_READ_MAX_BYTES {
            return Err(format!(
                "max_bytes must be <= {AGENT_CONTROL_MAX_READ_MAX_BYTES}"
            ));
        }

        let snapshot = self.snapshot();
        if self.enforce_direct_targets {
            ensure_direct_agent(&snapshot, &agent_id)?;
        }
        let agent = snapshot
            .agents
            .get(&agent_id)
            .ok_or_else(|| format!("unknown agent_id {}", agent_id.0))?;
        let events = agent
            .event_log
            .iter()
            .filter(|event| after_seq.is_none_or(|seq| event.seq > seq))
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        let capped = cap_agent_control_events(events, max_bytes, after_seq)
            .map_err(|error| format!("failed to size agent output events: {error}"))?;

        Ok(AgentControlReadDebugResult {
            agent_id,
            events: capped.events,
            next_after_seq: capped.next_after_seq,
            max_bytes,
            omitted_events: capped.omitted_events,
            omitted_event_bytes: capped.omitted_event_bytes,
        })
    }

    pub async fn await_agents(
        &self,
        requested_ids: Option<Vec<AgentId>>,
    ) -> Result<AwaitAgentsResult, String> {
        if requested_ids.as_ref().is_some_and(|ids| ids.is_empty()) {
            return Err("agent_ids must contain at least one agent_id".to_string());
        }

        let mut snapshot_rx = self.snapshot_rx.clone();

        loop {
            let snapshot = snapshot_rx.borrow().clone();
            let watched_ids = resolve_watched_ids(&snapshot, requested_ids.as_deref())?;
            if self.enforce_direct_targets {
                for agent_id in &watched_ids {
                    ensure_direct_agent(&snapshot, agent_id)?;
                }
            }
            let ready = ready_agents_from_snapshot(&snapshot, &watched_ids);
            let still_thinking = still_thinking_agents_from_snapshot(&snapshot, &watched_ids);

            if !ready.is_empty() || still_thinking.is_empty() {
                return Ok(AwaitAgentsResult {
                    ready,
                    still_thinking,
                });
            }

            if snapshot_rx.changed().await.is_err() {
                let error = snapshot_rx
                    .borrow()
                    .connection_error
                    .clone()
                    .unwrap_or_else(|| "agent-control runtime stopped".to_string());
                return Err(error);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub workspace_roots: Vec<String>,
    pub prompt: String,
    pub backend_kind: BackendKind,
    pub launch_profile_id: Option<LaunchProfileId>,
    pub session_settings: Option<SessionSettingsValues>,
    pub parent_agent_id: Option<AgentId>,
    pub project_id: Option<ProjectId>,
    pub name: Option<String>,
    pub cost_hint: Option<SpawnCostHint>,
    pub access_mode: BackendAccessMode,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpawnAgentResult {
    pub agent_id: String,
    pub name: String,
    pub status: AgentControlStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct AwaitAgentStatus {
    pub agent_id: String,
    pub status: AgentControlStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct AwaitAgentsResult {
    pub ready: Vec<AwaitAgentStatus>,
    pub still_thinking: Vec<AwaitAgentStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListLaunchOptionsResult {
    pub catalog: LaunchProfileCatalog,
    pub default_backend: Option<BackendKind>,
    pub session_schemas: Vec<SessionSchemaEntry>,
    pub launch_profile_preference: Vec<LaunchProfileId>,
    pub backend_limits: Vec<BackendKnownLimits>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendKnownLimits {
    pub backend_kind: BackendKind,
    pub report: CapacityReport,
    pub retrieved_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentOverview {
    pub agent_id: String,
    pub name: String,
    pub backend_kind: BackendKind,
    pub status: AgentControlStatus,
    pub workspace_roots: Vec<String>,
    pub parent_agent_id: Option<String>,
    pub project_id: Option<String>,
    pub created_at_ms: u64,
}

fn await_status_from_state(state: &AgentState) -> AwaitAgentStatus {
    AwaitAgentStatus {
        agent_id: state.agent_id.0.clone(),
        status: state.status(),
    }
}

fn agent_overview_from_state(state: &AgentState) -> AgentOverview {
    AgentOverview {
        agent_id: state.agent_id.0.clone(),
        name: state.name.clone(),
        backend_kind: state.backend_kind,
        status: state.status(),
        workspace_roots: state.workspace_roots.clone(),
        parent_agent_id: state.parent_agent_id.as_ref().map(|value| value.0.clone()),
        project_id: state.project_id.as_ref().map(|value| value.0.clone()),
        created_at_ms: state.created_at_ms,
    }
}

fn direct_agent_overviews(snapshot: &SnapshotState) -> Vec<AgentOverview> {
    let mut agents = snapshot
        .agents
        .values()
        .filter(|agent| snapshot.direct_agent_ids.contains(&agent.agent_id))
        .map(agent_overview_from_state)
        .collect::<Vec<_>>();
    agents.sort_by_key(|agent| agent.created_at_ms);
    agents
}

fn ensure_direct_agent(snapshot: &SnapshotState, agent_id: &AgentId) -> Result<(), String> {
    if snapshot.direct_agent_ids.contains(agent_id) {
        Ok(())
    } else {
        Err(format!(
            "authorization: agent_id {} was not created by this agent-control runtime",
            agent_id.0
        ))
    }
}

fn resolve_watched_ids(
    snapshot: &SnapshotState,
    requested_ids: Option<&[AgentId]>,
) -> Result<Vec<AgentId>, String> {
    match requested_ids {
        Some(ids) => {
            for id in ids {
                if !snapshot.agents.contains_key(id) {
                    return Err(format!("unknown agent_id {}", id.0));
                }
            }
            Ok(ids.to_vec())
        }
        None => Ok(snapshot
            .agents
            .values()
            .filter(|agent| {
                agent.is_active() && snapshot.direct_agent_ids.contains(&agent.agent_id)
            })
            .map(|agent| agent.agent_id.clone())
            .collect()),
    }
}

fn ready_agents_from_snapshot(
    snapshot: &SnapshotState,
    watched_ids: &[AgentId],
) -> Vec<AwaitAgentStatus> {
    watched_ids
        .iter()
        .filter_map(|agent_id| snapshot.agents.get(agent_id))
        .filter(|agent| !agent.is_active())
        .map(await_status_from_state)
        .collect()
}

fn still_thinking_agents_from_snapshot(
    snapshot: &SnapshotState,
    watched_ids: &[AgentId],
) -> Vec<AwaitAgentStatus> {
    watched_ids
        .iter()
        .filter_map(|agent_id| snapshot.agents.get(agent_id))
        .filter(|agent| agent.is_active())
        .map(await_status_from_state)
        .collect()
}

async fn run_runtime(
    mut connection: client::Connection,
    mut command_rx: mpsc::Receiver<Command>,
    snapshot_tx: watch::Sender<SnapshotState>,
    ready_tx: oneshot::Sender<Result<(), String>>,
) {
    let mut state = RuntimeState::new();
    let bootstrap_result = bootstrap_runtime(&mut connection, &mut state, &snapshot_tx).await;
    let _ = ready_tx.send(bootstrap_result.clone());
    if let Err(error) = bootstrap_result {
        let mut snapshot = state.snapshot.clone();
        snapshot.connection_error = Some(error);
        let _ = snapshot_tx.send(snapshot);
        return;
    }

    loop {
        tokio::select! {
            maybe_command = command_rx.recv() => {
                let Some(command) = maybe_command else {
                    return;
                };

                match command {
                    Command::Spawn { request, reply } => {
                        if state.pending_spawn.is_some() {
                            let _ = reply.send(Err("another spawn is already pending on this MCP connection".to_string()));
                            continue;
                        }
                        let payload = SpawnAgentPayload {
                            launch_context: protocol::AgentLaunchContext::Standard,
                            name: request.name.clone(),
                            custom_agent_id: None,
                            parent_agent_id: request.parent_agent_id.clone(),
                            project_id: request.project_id.clone(),
                            params: SpawnAgentParams::New {
                                workspace_roots: request.workspace_roots.clone(),
                                prompt: request.prompt,
                                images: None,
                                backend_kind: request.backend_kind,
                                launch_profile_id: request.launch_profile_id.clone(),
                                cost_hint: request.cost_hint,
                                access_mode: request.access_mode,
                                session_settings: request.session_settings.clone(),
                            },
                        };
                        if let Err(err) = connection.spawn_agent(payload).await {
                            let _ = reply.send(Err(format!("failed to send spawn_agent to Tyde host: {err:?}")));
                            continue;
                        }
                        state.pending_spawn = Some(PendingSpawn {
                            expected_name: request.name,
                            expected_backend_kind: request.backend_kind,
                            expected_workspace_roots: request.workspace_roots,
                            expected_project_id: request.project_id,
                            expected_parent_agent_id: request.parent_agent_id,
                            reply,
                        });
                    }
                    Command::SendMessage { agent_id, message, interrupt, reply } => {
                        let Some(stream) = state
                            .snapshot
                            .agents
                            .get(&agent_id)
                            .map(|agent| agent.instance_stream.clone())
                        else {
                            let _ = reply.send(Err(format!("unknown agent_id {}", agent_id.0)));
                            continue;
                        };
                        let payload = SendMessagePayload {
                            message,
                            images: None,
                            origin: None,
                            tool_response: None,
                        };
                        let result = if interrupt {
                            connection.steer_message_payload(&stream, payload).await
                        } else {
                            connection.send_message_payload(&stream, payload).await
                        };
                        match result {
                            Ok(()) => {
                                let agent = state
                                    .snapshot
                                    .agents
                                    .get_mut(&agent_id)
                                    .expect("agent must still exist after send_message");
                                agent.turn_completed = false;
                                agent.activity = AgentActivity::Thinking;
                                agent.activity_counter =
                                    agent.activity_counter.saturating_add(1);
                                publish_snapshot(&mut state.snapshot, &snapshot_tx);
                                let _ = reply.send(Ok(()));
                            }
                            Err(err) => {
                                let _ = reply.send(Err(format!("failed to send agent message: {err:?}")));
                            }
                        }
                    }
                    Command::Interrupt { agent_id, reply } => {
                        let Some(agent) = state.snapshot.agents.get(&agent_id) else {
                            let _ = reply.send(Err(format!("unknown agent_id {}", agent_id.0)));
                            continue;
                        };
                        let stream = agent.instance_stream.clone();
                        let result = connection
                            .interrupt(&stream)
                            .await
                            .map_err(|err| format!("failed to interrupt agent: {err:?}"));
                        let _ = reply.send(result);
                    }
                }
            }
            incoming = connection.next_event() => {
                match incoming {
                    Ok(Some(envelope)) => {
                        apply_envelope(&mut state.snapshot, &envelope);
                        if envelope.kind == FrameKind::NewAgent {
                            let payload: NewAgentPayload = envelope
                                .parse_payload()
                                .expect("validated NewAgent payload should parse");
                            if let Some(pending) = state.pending_spawn.take() {
                                if pending.matches(&payload) {
                                    state
                                        .snapshot
                                        .direct_agent_ids
                                        .insert(payload.agent_id.clone());
                                    let Some(agent_status) = state
                                        .snapshot
                                        .agents
                                        .get(&payload.agent_id)
                                        .map(AgentState::status)
                                    else {
                                        let _ = pending.reply.send(Err(format!(
                                            "announced agent {} missing from runtime snapshot",
                                            payload.agent_id.0
                                        )));
                                        continue;
                                    };
                                    let _ = pending.reply.send(Ok(SpawnAgentResult {
                                        agent_id: payload.agent_id.0.clone(),
                                        name: payload.name,
                                        status: agent_status,
                                    }));
                                } else {
                                    state.pending_spawn = Some(pending);
                                }
                            }
                        }
                        publish_snapshot(&mut state.snapshot, &snapshot_tx);
                    }
                    Ok(None) => {
                        let message = "Tyde host connection closed".to_string();
                        fail_runtime(&mut state, &snapshot_tx, message);
                        return;
                    }
                    Err(err) => {
                        let message = format!("Tyde host connection failed: {err:?}");
                        fail_runtime(&mut state, &snapshot_tx, message);
                        return;
                    }
                }
            }
        }
    }
}

async fn bootstrap_runtime(
    connection: &mut client::Connection,
    state: &mut RuntimeState,
    snapshot_tx: &watch::Sender<SnapshotState>,
) -> Result<(), String> {
    let first = connection
        .next_event()
        .await
        .map_err(|err| format!("failed to read initial host event: {err:?}"))?
        .ok_or_else(|| "Tyde host closed before sending initial HostBootstrap".to_string())?;

    if first.kind != FrameKind::HostBootstrap {
        return Err(format!(
            "expected initial HostBootstrap event from Tyde host, received {}",
            first.kind
        ));
    }
    apply_envelope(&mut state.snapshot, &first);
    publish_snapshot(&mut state.snapshot, snapshot_tx);

    loop {
        match timeout(BOOTSTRAP_QUIET_PERIOD, connection.next_event()).await {
            Ok(Ok(Some(envelope))) => {
                apply_envelope(&mut state.snapshot, &envelope);
                publish_snapshot(&mut state.snapshot, snapshot_tx);
            }
            Ok(Ok(None)) => {
                return Err("Tyde host connection closed during bootstrap replay".to_string());
            }
            Ok(Err(err)) => {
                return Err(format!("failed while consuming bootstrap replay: {err:?}"));
            }
            Err(_) => return Ok(()),
        }
    }
}

fn publish_snapshot(snapshot: &mut SnapshotState, snapshot_tx: &watch::Sender<SnapshotState>) {
    snapshot.version = snapshot.version.saturating_add(1);
    let _ = snapshot_tx.send(snapshot.clone());
}

fn fail_runtime(
    state: &mut RuntimeState,
    snapshot_tx: &watch::Sender<SnapshotState>,
    message: String,
) {
    if let Some(pending) = state.pending_spawn.take() {
        let _ = pending.reply.send(Err(message.clone()));
    }
    state.snapshot.connection_error = Some(message);
    publish_snapshot(&mut state.snapshot, snapshot_tx);
}

fn apply_new_agent_payload(snapshot: &mut SnapshotState, payload: NewAgentPayload) {
    let activity_counter = snapshot
        .agents
        .get(&payload.agent_id)
        .map(|agent| agent.activity_counter.saturating_add(1))
        .unwrap_or(1);
    snapshot.agents.insert(
        payload.agent_id.clone(),
        AgentState {
            agent_id: payload.agent_id,
            name: payload.name,
            backend_kind: payload.backend_kind,
            workspace_roots: payload.workspace_roots,
            project_id: payload.project_id,
            parent_agent_id: payload.parent_agent_id,
            logical_session_id: payload.session_id,
            created_at_ms: payload.created_at_ms,
            instance_stream: payload.instance_stream,
            is_thinking: false,
            turn_completed: false,
            activity: payload.activity,
            terminated: false,
            last_error: None,
            activity_counter,
            event_log: Vec::new(),
            latest_output: AgentControlLatestOutput::default(),
        },
    );
}

fn apply_agent_bootstrap_event(
    snapshot: &mut SnapshotState,
    stream: &StreamPath,
    event: AgentBootstrapEvent,
) {
    let envelope = match event {
        AgentBootstrapEvent::AgentStart(payload) => {
            Envelope::from_payload(stream.clone(), FrameKind::AgentStart, 0, &payload)
        }
        AgentBootstrapEvent::AgentError(payload) => {
            Envelope::from_payload(stream.clone(), FrameKind::AgentError, 0, &payload)
        }
        AgentBootstrapEvent::SessionSettings(payload) => {
            Envelope::from_payload(stream.clone(), FrameKind::SessionSettings, 0, &payload)
        }
        AgentBootstrapEvent::QueuedMessages(payload) => {
            Envelope::from_payload(stream.clone(), FrameKind::QueuedMessages, 0, &payload)
        }
        AgentBootstrapEvent::ContextCompaction(payload) => Envelope::from_payload(
            stream.clone(),
            FrameKind::ContextCompactionNotify,
            0,
            &payload,
        ),
        AgentBootstrapEvent::ContextCompactionCapability(payload) => Envelope::from_payload(
            stream.clone(),
            FrameKind::ContextCompactionCapability,
            0,
            &payload,
        ),
        AgentBootstrapEvent::ChatEvent(payload) => {
            Envelope::from_payload(stream.clone(), FrameKind::ChatEvent, 0, &payload)
        }
        AgentBootstrapEvent::AgentActivityStats(_) => return,
        AgentBootstrapEvent::HasPriorHistory { .. } => return,
    }
    .expect("serialize AgentBootstrap event");
    apply_envelope(snapshot, &envelope);
}

fn correlate_compaction_session(
    snapshot: &mut SnapshotState,
    agent_id: &AgentId,
    logical_session_id: &SessionId,
    frame: &str,
) {
    let agent = snapshot
        .agents
        .get_mut(agent_id)
        .unwrap_or_else(|| panic!("{frame} arrived for unknown agent {}", agent_id.0,));
    match agent.logical_session_id.as_ref() {
        Some(bound_session) => assert_eq!(
            bound_session, logical_session_id,
            "{frame} logical session must match agent {} session",
            agent_id.0,
        ),
        None => {
            agent.logical_session_id = Some(logical_session_id.clone());
        }
    }
}

fn apply_envelope(snapshot: &mut SnapshotState, envelope: &protocol::Envelope) {
    match envelope.kind {
        FrameKind::HostBootstrap => {
            let payload: HostBootstrapPayload = envelope
                .parse_payload()
                .expect("validated HostBootstrap payload should parse");
            snapshot.host_settings = Some(payload.settings);
            snapshot.launch_profile_catalog = payload.launch_profile_catalog;
            snapshot.session_schemas = payload.session_schemas;
            for agent in payload.agents {
                apply_new_agent_payload(snapshot, agent);
            }
        }
        FrameKind::HostSettings => {
            let payload: HostSettingsPayload = envelope
                .parse_payload()
                .expect("validated HostSettings payload should parse");
            snapshot.host_settings = Some(payload.settings);
        }
        FrameKind::LaunchProfileCatalogNotify => {
            let payload: LaunchProfileCatalogPayload = envelope
                .parse_payload()
                .expect("validated LaunchProfileCatalogNotify payload should parse");
            snapshot.launch_profile_catalog = payload.catalog;
        }
        FrameKind::SessionSchemas => {
            let payload: SessionSchemasPayload = envelope
                .parse_payload()
                .expect("validated SessionSchemas payload should parse");
            snapshot.session_schemas = payload.schemas;
        }
        FrameKind::BackendConfigSchemas => {
            let _: BackendConfigSchemasPayload = envelope
                .parse_payload()
                .expect("validated BackendConfigSchemas payload should parse");
        }
        FrameKind::BackendCapacity => {
            let payload: BackendCapacityPayload = envelope
                .parse_payload()
                .expect("validated BackendCapacity payload should parse");
            snapshot.backend_capacity = payload
                .snapshots
                .into_iter()
                .map(|entry| (entry.backend_kind, entry))
                .collect();
        }
        FrameKind::NewAgent => {
            let payload: NewAgentPayload = envelope
                .parse_payload()
                .expect("validated NewAgent payload should parse");
            apply_new_agent_payload(snapshot, payload);
        }
        FrameKind::AgentBootstrap => {
            let payload: AgentBootstrapPayload = envelope
                .parse_payload()
                .expect("validated AgentBootstrap payload should parse");
            let latest_output = payload.latest_output;
            for event in payload.events {
                apply_agent_bootstrap_event(snapshot, &envelope.stream, event);
            }
            let agent_id = parse_agent_id_from_stream(&envelope.stream);
            let agent = snapshot.agents.get_mut(&agent_id).unwrap_or_else(|| {
                panic!(
                    "agent bootstrap arrived for unknown agent stream {}",
                    envelope.stream.0
                )
            });
            agent.latest_output.replace_from_bootstrap(latest_output);
            agent.activity = payload.activity;
        }
        FrameKind::AgentActivityChanged => {
            let payload: AgentActivityChangedPayload = envelope
                .parse_payload()
                .expect("validated AgentActivityChanged payload should parse");
            let agent_id = parse_agent_id_from_stream(&envelope.stream);
            if let Some(agent) = snapshot.agents.get_mut(&agent_id) {
                agent.activity = payload.activity;
                agent.activity_counter = agent.activity_counter.saturating_add(1);
            }
        }
        FrameKind::AgentStart => {
            let payload: AgentStartPayload = envelope
                .parse_payload()
                .expect("validated AgentStart payload should parse");
            let stream_agent_id = parse_agent_id_from_stream(&envelope.stream);
            assert_eq!(
                stream_agent_id, payload.agent_id,
                "agent_start payload agent_id {} must match stream {}",
                payload.agent_id.0, envelope.stream.0
            );
            let Some(agent) = snapshot.agents.get_mut(&payload.agent_id) else {
                return;
            };
            if let Some(session_id) = payload.session_id.as_ref() {
                match agent.logical_session_id.as_ref() {
                    Some(bound_session) => assert_eq!(
                        bound_session, session_id,
                        "AgentStart logical session must match agent {} session",
                        payload.agent_id.0,
                    ),
                    None => agent.logical_session_id = Some(session_id.clone()),
                }
            }
            agent.activity_counter = agent.activity_counter.saturating_add(1);
        }
        FrameKind::ChatEvent => {
            let payload: ChatEvent = envelope
                .parse_payload()
                .expect("validated ChatEvent payload should parse");
            let agent_id = parse_agent_id_from_stream(&envelope.stream);
            let agent = snapshot.agents.get_mut(&agent_id).unwrap_or_else(|| {
                panic!(
                    "chat event arrived for unknown agent stream {}",
                    envelope.stream.0
                )
            });
            agent.activity_counter = agent.activity_counter.saturating_add(1);
            agent.event_log.push(envelope.clone());
            agent
                .latest_output
                .observe_envelope(envelope)
                .expect("validated chat event must project latest output");
            match payload {
                ChatEvent::TypingStatusChanged(typing) => {
                    agent.is_thinking = typing;
                }
                ChatEvent::StreamStart(_) => {
                    agent.last_error = None;
                }
                ChatEvent::StreamDelta(_) | ChatEvent::StreamReasoningDelta(_) => {}
                ChatEvent::StreamEnd(_) => {
                    agent.turn_completed = true;
                    agent.last_error = None;
                }
                ChatEvent::OperationCancelled(_) => {
                    agent.turn_completed = true;
                }
                ChatEvent::MessageAdded(message) => {
                    if matches!(
                        message.sender,
                        MessageSender::Assistant { .. } | MessageSender::Error
                    ) {
                        agent.turn_completed = true;
                    }
                }
                ChatEvent::AgentHandoff(_)
                | ChatEvent::RestartRecovery { .. }
                | ChatEvent::MessageMetadataUpdated(_)
                | ChatEvent::ToolRequest(_)
                | ChatEvent::ToolProgress(_)
                | ChatEvent::ToolExecutionCompleted(_)
                | ChatEvent::GoalCapabilities(_)
                | ChatEvent::GoalChanged(_)
                | ChatEvent::GoalCompleted(_)
                | ChatEvent::SlashCommandsChanged(_)
                | ChatEvent::TaskUpdate(_)
                | ChatEvent::RetrySequenceUpdated(_)
                | ChatEvent::RetryAttempt(_)
                | ChatEvent::Orchestration(_)
                | ChatEvent::ContextCompaction(_) => {}
            }
        }
        FrameKind::ContextCompactionNotify => {
            let payload: ContextCompactionNotifyPayload = envelope
                .parse_payload()
                .expect("validated ContextCompactionNotify payload should parse");
            let stream_agent_id = parse_agent_id_from_stream(&envelope.stream);
            assert_eq!(
                stream_agent_id, payload.agent_id,
                "context compaction payload agent_id {} must match stream {}",
                payload.agent_id.0, envelope.stream.0,
            );
            correlate_compaction_session(
                snapshot,
                &payload.agent_id,
                &payload.logical_session_id,
                "ContextCompactionNotify",
            );
        }
        FrameKind::ContextCompactionCapability => {
            let payload: ContextCompactionCapabilityPayload = envelope
                .parse_payload()
                .expect("validated ContextCompactionCapability payload should parse");
            let stream_agent_id = parse_agent_id_from_stream(&envelope.stream);
            assert_eq!(
                stream_agent_id, payload.agent_id,
                "context compaction capability agent_id {} must match stream {}",
                payload.agent_id.0, envelope.stream.0,
            );
            correlate_compaction_session(
                snapshot,
                &payload.agent_id,
                &payload.logical_session_id,
                "ContextCompactionCapability",
            );
        }
        FrameKind::TeamContextCompactionNotify => {
            let payload: TeamContextCompactionNotifyPayload = envelope
                .parse_payload()
                .expect("validated TeamContextCompactionNotify payload should parse");
            for member in payload.members {
                if !snapshot.agents.contains_key(&member.agent_id) {
                    tracing::warn!(
                        agent_id = %member.agent_id,
                        logical_session_id = %member.logical_session_id,
                        "skipping unknown member in host-scoped team compaction notification"
                    );
                    continue;
                }
                correlate_compaction_session(
                    snapshot,
                    &member.agent_id,
                    &member.logical_session_id,
                    "TeamContextCompactionNotify",
                );
            }
        }
        FrameKind::AgentMoveResult => {
            let payload: protocol::types::AgentMoveResultPayload =
                envelope.parse_payload().expect("validated move result");
            if let Ok(start) = payload.result
                && let Some(agent) = snapshot.agents.get_mut(&start.agent_id)
            {
                agent.project_id = start.project_id;
                agent.workspace_roots = start.workspace_roots;
            }
        }
        FrameKind::AgentRenamed => {
            let payload: AgentRenamedPayload = envelope
                .parse_payload()
                .expect("validated AgentRenamed payload should parse");
            let stream_agent_id = parse_agent_id_from_stream(&envelope.stream);
            assert_eq!(
                stream_agent_id, payload.agent_id,
                "agent_renamed payload agent_id {} must match stream {}",
                payload.agent_id.0, envelope.stream.0
            );
            let agent = snapshot
                .agents
                .get_mut(&payload.agent_id)
                .unwrap_or_else(|| {
                    panic!(
                        "agent renamed arrived for unknown agent stream {}",
                        envelope.stream.0
                    )
                });
            agent.activity_counter = agent.activity_counter.saturating_add(1);
            agent.name = payload.name;
        }
        FrameKind::AgentError => {
            let payload: AgentErrorPayload = envelope
                .parse_payload()
                .expect("validated AgentError payload should parse");
            let stream_agent_id = parse_agent_id_from_stream(&envelope.stream);
            assert_eq!(
                stream_agent_id, payload.agent_id,
                "agent_error payload agent_id {} must match stream {}",
                payload.agent_id.0, envelope.stream.0
            );
            let agent = snapshot
                .agents
                .get_mut(&payload.agent_id)
                .unwrap_or_else(|| {
                    panic!(
                        "agent error arrived for unknown agent stream {}",
                        envelope.stream.0
                    )
                });
            agent.activity_counter = agent.activity_counter.saturating_add(1);
            agent.event_log.push(envelope.clone());
            agent
                .latest_output
                .observe_envelope(envelope)
                .expect("validated agent error must project latest output");
            agent.last_error = Some(payload.message.clone());
            if payload.fatal || payload.message == "agent not running" {
                agent.is_thinking = false;
                agent.turn_completed = true;
                agent.terminated = true;
            }
        }
        _ => {}
    }
}

fn parse_agent_id_from_stream(stream: &StreamPath) -> AgentId {
    let mut segments = stream.0.split('/');
    let leading = segments.next();
    let topic = segments.next();
    let agent_id = segments.next();
    let instance_id = segments.next();
    let trailing = segments.next();

    assert_eq!(leading, Some(""), "stream must be absolute: {}", stream.0);
    assert_eq!(
        topic,
        Some("agent"),
        "stream must be /agent/...: {}",
        stream.0
    );
    let Some(agent_id) = agent_id else {
        panic!("missing agent_id in stream {}", stream.0);
    };
    let Some(instance_id) = instance_id else {
        panic!("missing instance_id in stream {}", stream.0);
    };
    assert!(
        trailing.is_none(),
        "unexpected extra stream segment in {}",
        stream.0
    );

    Uuid::parse_str(agent_id)
        .unwrap_or_else(|err| panic!("invalid agent_id {agent_id} in {}: {err}", stream.0));
    Uuid::parse_str(instance_id)
        .unwrap_or_else(|err| panic!("invalid instance_id {instance_id} in {}: {err}", stream.0));
    AgentId(agent_id.to_string())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackendKindInput {
    /// `acp` is accepted too: it is the spelling this tool took before the
    /// backend was renamed for the agent it runs.
    #[serde(alias = "acp")]
    Kiro,
    Claude,
    Codex,
    Antigravity,
    Hermes,
}

impl From<BackendKindInput> for BackendKind {
    fn from(value: BackendKindInput) -> Self {
        match value {
            BackendKindInput::Kiro => Self::Kiro,
            BackendKindInput::Claude => Self::Claude,
            BackendKindInput::Codex => Self::Codex,
            BackendKindInput::Antigravity => Self::Antigravity,
            BackendKindInput::Hermes => Self::Hermes,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackendAccessModeInput {
    Unrestricted,
    ReadOnly,
}

impl From<BackendAccessModeInput> for BackendAccessMode {
    fn from(value: BackendAccessModeInput) -> Self {
        match value {
            BackendAccessModeInput::Unrestricted => Self::Unrestricted,
            BackendAccessModeInput::ReadOnly => Self::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CostHintInput {
    Low,
    Med,
    High,
}

impl From<CostHintInput> for SpawnCostHint {
    fn from(value: CostHintInput) -> Self {
        match value {
            CostHintInput::Low => Self::Low,
            CostHintInput::Med => Self::Medium,
            CostHintInput::High => Self::High,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnAgentToolInput {
    workspace_roots: Vec<String>,
    prompt: String,
    launch_profile_id: Option<String>,
    backend_kind: Option<BackendKindInput>,
    session_settings: Option<SessionSettingsValues>,
    parent_agent_id: Option<String>,
    project_id: Option<String>,
    name: Option<String>,
    cost_hint: Option<CostHintInput>,
    access_mode: Option<BackendAccessModeInput>,
}

#[derive(Debug, Clone)]
struct SpawnRequestInput {
    workspace_roots: Vec<String>,
    prompt: String,
    launch_profile_id: Option<String>,
    backend_kind: Option<BackendKindInput>,
    session_settings: Option<SessionSettingsValues>,
    parent_agent_id: Option<String>,
    project_id: Option<String>,
    name: Option<String>,
    cost_hint: Option<CostHintInput>,
    access_mode: Option<BackendAccessModeInput>,
}

impl From<SpawnAgentToolInput> for SpawnRequestInput {
    fn from(value: SpawnAgentToolInput) -> Self {
        Self {
            workspace_roots: value.workspace_roots,
            prompt: value.prompt,
            launch_profile_id: value.launch_profile_id,
            backend_kind: value.backend_kind,
            session_settings: value.session_settings,
            parent_agent_id: value.parent_agent_id,
            project_id: value.project_id,
            name: value.name,
            cost_hint: value.cost_hint,
            access_mode: value.access_mode,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AwaitAgentsToolInput {
    agent_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SendAgentMessageToolInput {
    agent_id: String,
    message: String,
    #[serde(default)]
    interrupt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadAgentToolInput {
    agent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadAgentDebugToolInput {
    agent_id: String,
    after_seq: Option<u64>,
    limit: Option<u32>,
    max_bytes: Option<u32>,
}

fn parse_agent_id(input: &str) -> Result<AgentId, String> {
    Uuid::parse_str(input).map_err(|err| format!("invalid agent_id '{input}': {err}"))?;
    Ok(AgentId(input.to_string()))
}

fn parse_project_id(input: &str) -> Result<ProjectId, String> {
    Uuid::parse_str(input).map_err(|err| format!("invalid project_id '{input}': {err}"))?;
    Ok(ProjectId(input.to_string()))
}

fn parse_launch_profile_id(input: &str) -> Result<LaunchProfileId, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("launch_profile_id must not be empty".to_string());
    }
    Ok(LaunchProfileId(trimmed.to_string()))
}

fn build_spawn_request(
    snapshot: &SnapshotState,
    input: SpawnRequestInput,
) -> Result<SpawnRequest, String> {
    let SpawnRequestInput {
        workspace_roots,
        prompt,
        launch_profile_id,
        backend_kind,
        session_settings,
        parent_agent_id,
        project_id,
        name,
        cost_hint,
        access_mode,
    } = input;

    if workspace_roots.is_empty() {
        return Err("workspace_roots must contain at least one root".to_string());
    }
    if workspace_roots.iter().any(|root| root.trim().is_empty()) {
        return Err("workspace_roots must not contain empty values".to_string());
    }
    if prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_string());
    }

    let launch_profile_id = launch_profile_id
        .as_deref()
        .map(parse_launch_profile_id)
        .transpose()?;
    let launch_profile_backend = launch_profile_id
        .as_ref()
        .map(|id| resolve_launch_profile_backend(snapshot, id))
        .transpose()?;
    let backend_kind = match (backend_kind.map(BackendKind::from), launch_profile_backend) {
        (Some(explicit), Some(profile_backend)) if explicit != profile_backend => {
            return Err(format!(
                "launch_profile_id {} targets {:?}, but backend_kind is {:?}",
                launch_profile_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                profile_backend,
                explicit
            ));
        }
        (Some(explicit), _) => explicit,
        (None, Some(profile_backend)) => profile_backend,
        (None, None) => snapshot
            .host_settings
            .as_ref()
            .and_then(|settings| settings.default_backend)
            .ok_or_else(|| {
                "backend_kind is required because the host has no default_backend".to_string()
            })?,
    };

    let parent_agent_id = parent_agent_id.as_deref().map(parse_agent_id).transpose()?;
    let project_id = project_id.as_deref().map(parse_project_id).transpose()?;
    let name = name.filter(|value| !value.trim().is_empty());

    Ok(SpawnRequest {
        workspace_roots,
        prompt,
        backend_kind,
        launch_profile_id,
        session_settings,
        parent_agent_id,
        project_id,
        name,
        cost_hint: cost_hint.map(SpawnCostHint::from),
        access_mode: access_mode.map(BackendAccessMode::from).unwrap_or_default(),
    })
}

fn resolve_launch_profile_backend(
    snapshot: &SnapshotState,
    launch_profile_id: &LaunchProfileId,
) -> Result<BackendKind, String> {
    let Some(entry) = snapshot
        .launch_profile_catalog
        .entries
        .iter()
        .find(|entry| entry.id() == launch_profile_id)
    else {
        return Err(format!("unknown launch_profile_id {launch_profile_id}"));
    };
    match entry {
        LaunchProfileEntry::Ready { profile } => Ok(profile.backend_kind),
        LaunchProfileEntry::Unavailable { message, .. } => Err(format!(
            "launch_profile_id {launch_profile_id} is unavailable: {message}"
        )),
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse<T> {
    jsonrpc: &'static str,
    id: Value,
    result: T,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorResponse {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorObject,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorObject {
    code: i64,
    message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallToolParams {
    name: String,
    arguments: Option<Map<String, Value>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: &'static str,
    capabilities: InitializeCapabilities,
    server_info: ServerInfoPayload,
    instructions: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeCapabilities {
    tools: ToolsCapability,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolsCapability {
    list_changed: bool,
}

#[derive(Debug, Serialize)]
struct ServerInfoPayload {
    name: &'static str,
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct ToolsListResult {
    tools: Vec<ToolDefinition>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolDefinition {
    name: &'static str,
    description: &'static str,
    input_schema: Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallResult {
    content: Vec<TextContent>,
    is_error: bool,
}

#[derive(Debug, Serialize)]
struct TextContent {
    #[serde(rename = "type")]
    type_name: &'static str,
    text: String,
}

impl ToolCallResult {
    fn json<T: Serialize>(value: T) -> Self {
        Self {
            content: vec![TextContent {
                type_name: "text",
                text: serde_json::to_string(&value)
                    .expect("tool result serialization should not fail"),
            }],
            is_error: false,
        }
    }

    fn text_error(message: impl Into<String>) -> Self {
        Self {
            content: vec![TextContent {
                type_name: "text",
                text: message.into(),
            }],
            is_error: true,
        }
    }
}

fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "tyde_spawn_agent",
            description: "Spawn a Tyde agent and return immediately with its agent_id. Call tyde_list_launch_options first and follow its preference and factual known limits unless the user explicitly selected a backend or profile. Use tyde_await_agents to wait and tyde_read_agent to read output.",
            input_schema: spawn_agent_schema(),
        },
        ToolDefinition {
            name: "tyde_await_agents",
            description: "Block until one or more watched agents become idle or failed. Returns statuses only.",
            input_schema: await_agent_schema(),
        },
        ToolDefinition {
            name: "tyde_read_agent",
            description: "Read only the latest assistant-visible message or agent error from an existing Tyde agent.",
            input_schema: read_agent_schema(),
        },
        ToolDefinition {
            name: "tyde_read_agent_debug",
            description: "Debug-only detailed incremental output events from an existing Tyde agent.",
            input_schema: read_agent_debug_schema(),
        },
        ToolDefinition {
            name: "tyde_send_agent_message",
            description: "Send a follow-up to a Tyde agent. Queues by default; interrupt=true redirects active work using native steering or interrupt-and-send fallback. Idle agents start immediately. Await then read to collect output.",
            input_schema: send_message_schema(),
        },
        ToolDefinition {
            name: "tyde_list_agents",
            description: "List only agents directly created through this agent-control connection.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "tyde_list_launch_options",
            description: "List server-owned Launch Profiles, the live ordered delegation preference, and factual last-known backend limits when Tyde has an actual report.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
    ]
}

fn backend_kind_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["tycode", "kiro", "claude", "codex", "antigravity", "hermes"]
    })
}

fn cost_hint_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["low", "med", "high"]
    })
}

fn access_mode_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["unrestricted", "read_only"]
    })
}

fn spawn_agent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "workspace_roots": { "type": "array", "items": { "type": "string" } },
            "prompt": { "type": "string" },
            "launch_profile_id": { "type": "string" },
            "backend_kind": backend_kind_schema(),
            "session_settings": session_settings_values_schema(),
            "parent_agent_id": { "type": "string" },
            "project_id": { "type": "string" },
            "name": { "type": "string" },
            "cost_hint": cost_hint_schema(),
            "access_mode": access_mode_schema()
        },
        "required": ["workspace_roots", "prompt"],
        "additionalProperties": false
    })
}

fn session_settings_values_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": {
            "oneOf": [
                {
                    "type": "object",
                    "properties": { "string": { "type": "string" } },
                    "required": ["string"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": { "bool": { "type": "boolean" } },
                    "required": ["bool"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": { "integer": { "type": "integer" } },
                    "required": ["integer"],
                    "additionalProperties": false
                },
                { "type": "string", "enum": ["null"] }
            ]
        }
    })
}

fn await_agent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_ids": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["agent_ids"],
        "additionalProperties": false
    })
}

fn read_agent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_id": { "type": "string" }
        },
        "required": ["agent_id"],
        "additionalProperties": false
    })
}

fn read_agent_debug_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_id": { "type": "string" },
            "after_seq": { "type": "integer", "minimum": 0 },
            "limit": { "type": "integer", "minimum": 1 },
            "max_bytes": { "type": "integer", "minimum": 1 }
        },
        "required": ["agent_id"],
        "additionalProperties": false
    })
}

fn send_message_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_id": { "type": "string" },
            "message": { "type": "string" },
            "interrupt": { "type": "boolean", "default": false }
        },
        "required": ["agent_id", "message"],
        "additionalProperties": false
    })
}

async fn dispatch_tool(control: &AgentControlHandle, params: CallToolParams) -> ToolCallResult {
    match params.name.as_str() {
        "tyde_spawn_agent" => {
            let input = match parse_tool_input::<SpawnAgentToolInput>(params.arguments) {
                Ok(input) => input,
                Err(err) => return ToolCallResult::text_error(err),
            };
            let request = match build_spawn_request(&control.snapshot(), input.into()) {
                Ok(request) => request,
                Err(err) => return ToolCallResult::text_error(err),
            };
            match control.spawn_agent(request).await {
                Ok(result) => ToolCallResult::json(result),
                Err(err) => ToolCallResult::text_error(err),
            }
        }
        "tyde_await_agents" => {
            let input = match parse_tool_input::<AwaitAgentsToolInput>(params.arguments) {
                Ok(input) => input,
                Err(err) => return ToolCallResult::text_error(err),
            };
            let mut agent_ids = Vec::with_capacity(input.agent_ids.len());
            for value in input.agent_ids {
                match parse_agent_id(&value) {
                    Ok(agent_id) => agent_ids.push(agent_id),
                    Err(err) => return ToolCallResult::text_error(err),
                }
            }
            match control.await_agents(Some(agent_ids)).await {
                Ok(result) => ToolCallResult::json(result),
                Err(err) => ToolCallResult::text_error(err),
            }
        }
        "tyde_read_agent" => {
            let input = match parse_tool_input::<ReadAgentToolInput>(params.arguments) {
                Ok(input) => input,
                Err(err) => return ToolCallResult::text_error(err),
            };
            let agent_id = match parse_agent_id(&input.agent_id) {
                Ok(agent_id) => agent_id,
                Err(err) => return ToolCallResult::text_error(err),
            };
            match control.read_agent(agent_id).await {
                Ok(result) => ToolCallResult::json(result),
                Err(err) => ToolCallResult::text_error(err),
            }
        }
        "tyde_read_agent_debug" => {
            let input = match parse_tool_input::<ReadAgentDebugToolInput>(params.arguments) {
                Ok(input) => input,
                Err(err) => return ToolCallResult::text_error(err),
            };
            let agent_id = match parse_agent_id(&input.agent_id) {
                Ok(agent_id) => agent_id,
                Err(err) => return ToolCallResult::text_error(err),
            };
            match control
                .read_agent_debug(agent_id, input.after_seq, input.limit, input.max_bytes)
                .await
            {
                Ok(result) => ToolCallResult::json(result),
                Err(err) => ToolCallResult::text_error(err),
            }
        }
        "tyde_send_agent_message" => {
            let input = match parse_tool_input::<SendAgentMessageToolInput>(params.arguments) {
                Ok(input) => input,
                Err(err) => return ToolCallResult::text_error(err),
            };
            let agent_id = match parse_agent_id(&input.agent_id) {
                Ok(agent_id) => agent_id,
                Err(err) => return ToolCallResult::text_error(err),
            };
            if input.message.trim().is_empty() {
                return ToolCallResult::text_error("message must not be empty");
            }
            match control
                .send_message_with_interrupt(agent_id, input.message, input.interrupt)
                .await
            {
                Ok(()) => ToolCallResult::json(json!({ "ok": true })),
                Err(err) => ToolCallResult::text_error(err),
            }
        }
        "tyde_list_agents" => ToolCallResult::json(control.list_agents().await),
        "tyde_list_launch_options" => ToolCallResult::json(control.list_launch_options()),
        other => ToolCallResult::text_error(format!("unknown tool '{other}'")),
    }
}

fn parse_tool_input<T: for<'de> Deserialize<'de>>(
    arguments: Option<Map<String, Value>>,
) -> Result<T, String> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|err| format!("invalid tool arguments: {err}"))
}

async fn handle_request<W: AsyncWrite + Unpin>(
    control: &AgentControlHandle,
    writer: &mut W,
    request: JsonRpcRequest,
) -> Result<(), String> {
    match request.method.as_str() {
        "initialize" => {
            let Some(id) = request.id else {
                return Ok(());
            };
            write_mcp_message(
                writer,
                &JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: InitializeResult {
                        protocol_version: "2025-03-26",
                        capabilities: InitializeCapabilities {
                            tools: ToolsCapability { list_changed: false },
                        },
                        server_info: ServerInfoPayload {
                            name: "tyde-agent-control",
                            version: "0.0.0",
                        },
                        instructions: "Tools for orchestrating Tyde2 coding agents over the real Tyde host protocol. Spawn agents, await idle/failed status, and read output explicitly with tyde_read_agent.".to_string(),
                    },
                },
            )
            .await
        }
        "notifications/initialized" => Ok(()),
        "ping" => {
            let Some(id) = request.id else {
                return Ok(());
            };
            write_mcp_message(
                writer,
                &JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: json!({}),
                },
            )
            .await
        }
        "tools/list" => {
            let Some(id) = request.id else {
                return Ok(());
            };
            write_mcp_message(
                writer,
                &JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: ToolsListResult {
                        tools: tool_definitions(),
                    },
                },
            )
            .await
        }
        "tools/call" => {
            let Some(id) = request.id else {
                return Ok(());
            };
            let params: CallToolParams =
                serde_json::from_value(request.params.unwrap_or_else(|| json!({})))
                    .map_err(|err| format!("invalid tools/call params: {err}"))?;
            let result = dispatch_tool(control, params).await;
            write_mcp_message(
                writer,
                &JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result,
                },
            )
            .await
        }
        "notifications/cancelled" => Ok(()),
        other => {
            if let Some(id) = request.id {
                write_mcp_message(
                    writer,
                    &JsonRpcErrorResponse {
                        jsonrpc: "2.0",
                        id,
                        error: JsonRpcErrorObject {
                            code: -32601,
                            message: format!("method not found: {other}"),
                        },
                    },
                )
                .await?;
            }
            Ok(())
        }
    }
}

async fn read_mcp_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Value>, String> {
    let mut content_length = None;

    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|err| format!("failed to read MCP header: {err}"))?;

        if read == 0 {
            if content_length.is_none() {
                return Ok(None);
            }
            return Err("unexpected EOF while reading MCP headers".to_string());
        }

        if line == "\r\n" || line == "\n" {
            break;
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            let parsed = value
                .trim()
                .parse::<usize>()
                .map_err(|err| format!("invalid Content-Length header '{trimmed}': {err}"))?;
            content_length = Some(parsed);
        }
    }

    let Some(content_length) = content_length else {
        return Err("missing Content-Length header".to_string());
    };
    let mut body = vec![0u8; content_length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|err| format!("failed to read MCP body: {err}"))?;

    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|err| format!("failed to parse MCP JSON body: {err}"))
}

async fn write_mcp_message<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> Result<(), String> {
    let body =
        serde_json::to_vec(value).map_err(|err| format!("failed to serialize MCP JSON: {err}"))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|err| format!("failed to write MCP header: {err}"))?;
    writer
        .write_all(&body)
        .await
        .map_err(|err| format!("failed to write MCP body: {err}"))?;
    writer
        .flush()
        .await
        .map_err(|err| format!("failed to flush MCP output: {err}"))?;
    Ok(())
}

pub async fn run_stdio_server(target: AgentControlTarget) -> Result<(), String> {
    let control = AgentControlHandle::connect(target).await?;
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut writer = stdout;

    loop {
        let Some(message) = read_mcp_message(&mut reader).await? else {
            return Ok(());
        };
        let request: JsonRpcRequest = serde_json::from_value(message)
            .map_err(|err| format!("invalid JSON-RPC request: {err}"))?;
        handle_request(&control, &mut writer, request).await?;
    }
}
