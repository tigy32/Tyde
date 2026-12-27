//! The scriptable mock backend used by server protocol tests.

mod actor;
mod control;
mod emit;
mod gate;
mod script;

use std::collections::HashMap;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use protocol::{
    AgentInput, BackendAccessMode, BackendKind, ChatMessageId, CompactionMethod, CompactionMetrics,
    CompactionOperationId, CompactionStage, CompactionTrigger, SessionId,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::empty_session_settings_schema;
use super::{
    Backend, BackendAcceptedCompaction, BackendCompactionAvailability, BackendCompactionCapability,
    BackendCompactionCapabilityEvidence, BackendCompactionCoordinator,
    BackendCompactionDeferredReason, BackendCompactionDispatchState, BackendCompactionEvent,
    BackendCompactionMechanism, BackendCompactionMutationState,
    BackendCompactionNotDispatchedReason, BackendCompactionProgress, BackendCompactionRequest,
    BackendCompactionResult, BackendCompactionStart, BackendCompactionSuccess,
    BackendCompactionTerminalEvidence, BackendEvent, BackendSession, BackendSpawnConfig,
    BackendStartupError, EventStream, PostCompactionTokenCount, StartupMcpTransport,
};

use actor::{MockLoopConfig, start_mock_command_loop};
use control::MockCommand;
use emit::{MockEventSender, WeakMockEventSender};

pub use control::{MockControl, MockRequest, MockViolation};
pub use gate::MockGateHandle;
pub use script::{
    AbandonedResponse, MockCompactionFailure, MockLaunch, MockNativeChildUsage, MockResumeLaunch,
    MockResumeReplay, MockScript, MockTurn, RunningCommandShape,
};

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone)]
pub struct MockDiscovery {
    responses: Arc<Mutex<std::collections::VecDeque<Result<super::BackendDiscovery, String>>>>,
    parked: Option<gate::MockGate>,
    unwind_next: Arc<AtomicBool>,
}

#[cfg(any(test, feature = "test-support"))]
impl MockDiscovery {
    pub fn new(responses: Vec<Result<super::BackendDiscovery, String>>) -> Self {
        assert!(
            !responses.is_empty(),
            "mock discovery needs at least one response"
        );
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
            parked: None,
            unwind_next: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Discovery that parks every probe on `gate` until the test releases it,
    /// standing in for a provider whose probe has not answered.
    pub fn parked(
        gate: &MockGateHandle,
        responses: Vec<Result<super::BackendDiscovery, String>>,
    ) -> Self {
        Self {
            parked: Some(gate.gate()),
            ..Self::new(responses)
        }
    }

    pub fn unwind_next_probe(&self) {
        self.unwind_next.store(true, Ordering::SeqCst);
    }

    async fn respond(&self) -> Result<super::BackendDiscovery, String> {
        if let Some(gate) = &self.parked {
            gate.wait().await;
        }
        assert!(
            !self.unwind_next.swap(false, Ordering::SeqCst),
            "controlled mock discovery worker unwind"
        );
        self.next()
    }

    fn next(&self) -> Result<super::BackendDiscovery, String> {
        let mut responses = self
            .responses
            .lock()
            .expect("mock discovery response mutex");
        if responses.len() > 1 {
            responses.pop_front().expect("response exists")
        } else {
            responses.front().expect("response exists").clone()
        }
    }
}

const MOCK_MODEL: &str = "mock";

#[derive(Debug, Clone)]
#[cfg_attr(feature = "test-support", derive(serde::Serialize, serde::Deserialize))]
struct MockSessionRecord {
    workspace_roots: Vec<String>,
    #[cfg_attr(feature = "test-support", serde(skip))]
    launch_project: Option<protocol::ProjectId>,
    prompts: Vec<String>,
    #[cfg_attr(feature = "test-support", serde(skip))]
    resume_continuation: Option<(gate::MockGate, gate::MockGate)>,
    #[cfg_attr(feature = "test-support", serde(skip))]
    resume_replay: Option<MockResumeReplay>,
    #[cfg_attr(feature = "test-support", serde(skip))]
    resume_launches: std::collections::VecDeque<MockResumeLaunch>,
    /// Sticky across resume and fork.
    user_bubbles: bool,
    startup_mcp_servers: Vec<String>,
    instructions: Option<String>,
    steering_body: String,
    builtin_steering: String,
    skills: Vec<String>,
    excluded_tool_categories: Vec<protocol::ToolCategory>,
    access_mode: BackendAccessMode,
    compaction_capability: BackendCompactionCapability,
    created_at_ms: u64,
    updated_at_ms: u64,
}

#[cfg(any(test, feature = "test-support"))]
fn accepted_messages() -> &'static Mutex<Vec<(SessionId, protocol::SendMessagePayload)>> {
    static LOG: OnceLock<Mutex<Vec<(SessionId, protocol::SendMessagePayload)>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(Vec::new()))
}

/// Every message a mock backend in this process accepted from the server,
/// across all sessions, in the order the server handed them over.
#[cfg(any(test, feature = "test-support"))]
pub fn accepted_messages_in_order() -> Vec<(SessionId, protocol::SendMessagePayload)> {
    accepted_messages()
        .lock()
        .expect("mock accepted message log mutex poisoned")
        .clone()
}

/// What a launch-binding turn and a failed scripted resume tell the client.
pub fn launch_binding_report(project: Option<&protocol::ProjectId>, roots: &[String]) -> String {
    let project = project.map_or("none", |project| project.0.as_str());
    format!("project={project} roots={}", roots.join(","))
}

#[cfg(any(test, feature = "test-support"))]
pub fn session_startup_mcp_servers(session_id: &SessionId) -> Option<Vec<String>> {
    session_store()
        .lock()
        .ok()?
        .get(&session_id.0)
        .map(|record| record.startup_mcp_servers.clone())
}

/// The builtin steering the server resolved for a mock session's latest spawn.
#[cfg(any(test, feature = "test-support"))]
pub fn session_builtin_steering(session_id: &SessionId) -> Option<String> {
    session_store()
        .lock()
        .expect("mock backend session store mutex poisoned")
        .get(&session_id.0)
        .map(|record| record.builtin_steering.clone())
}

/// The custom-agent instructions the server resolved for a mock session's latest spawn.
#[cfg(any(test, feature = "test-support"))]
pub fn session_instructions(session_id: &SessionId) -> Option<String> {
    session_store()
        .lock()
        .expect("mock backend session store mutex poisoned")
        .get(&session_id.0)
        .and_then(|record| record.instructions.clone())
}

fn session_store() -> &'static Mutex<HashMap<String, MockSessionRecord>> {
    static STORE: OnceLock<Mutex<HashMap<String, MockSessionRecord>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

// Real providers keep native session state outside Tyde. The in-process mock
// needs an explicit, private handover when a sim replaces the server process.
#[cfg(feature = "test-support")]
pub fn save_sessions_for_restart(path: &std::path::Path) -> Result<(), String> {
    use std::io::Write;
    let bytes = {
        let store = session_store()
            .lock()
            .map_err(|_| "mock provider store poisoned")?;
        if store.is_empty()
            || store.values().any(|record| {
                record.resume_continuation.is_some() || record.resume_replay.is_some()
            })
        {
            return Err(
                "mock process handover requires actual sessions without in-process replay gates"
                    .into(),
            );
        }
        serde_json::to_vec(&*store).map_err(|_| "cannot encode actual mock provider state")?
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| "cannot create private mock provider checkpoint")?;
    file.write_all(&bytes)
        .map_err(|_| "cannot save private mock provider checkpoint")?;
    file.sync_all()
        .map_err(|_| "cannot commit private mock provider checkpoint".to_owned())
}

#[cfg(feature = "test-support")]
pub fn restore_sessions_for_restart(path: &std::path::Path) -> Result<usize, String> {
    let bytes = std::fs::read(path).map_err(|_| "cannot read actual mock provider checkpoint")?;
    let records: HashMap<String, MockSessionRecord> =
        serde_json::from_slice(&bytes).map_err(|_| "invalid private mock provider checkpoint")?;
    let count = records.len();
    let mut store = session_store()
        .lock()
        .map_err(|_| "mock provider store poisoned")?;
    if count == 0 || records.keys().any(|session| store.contains_key(session)) {
        return Err(
            "mock provider checkpoint is empty or collides with live provider state".into(),
        );
    }
    store.extend(records);
    Ok(count)
}

pub struct MockBackend {
    command_tx: mpsc::UnboundedSender<MockCommand>,
    events_tx: Option<WeakMockEventSender>,
    session_id: SessionId,
    busy_self_turn_fired: Arc<std::sync::atomic::AtomicBool>,
    active_compaction: Arc<Mutex<Option<MockCompactionFlight>>>,
    compaction_capability: BackendCompactionCapability,
    /// Handle to the actor's test-control surface, served through
    /// `Backend::mock_control` / `AgentCommand::ReadMockControl`.
    #[cfg_attr(not(feature = "test-support"), allow(dead_code))]
    control: MockControl,
    scripted_busy_self_turn: bool,
    controlled_resume_replay: Option<MockResumeReplay>,
    mid_turn_steering: bool,
    atomic_replacement: bool,
    shutdown_gate: Option<gate::MockGate>,
    interrupt_gate: Option<gate::MockGate>,
    send_gate: Option<gate::MockGate>,
    workspace_relocation_gate: Option<gate::MockGate>,
    compaction_observation_gates: Option<(gate::MockGate, gate::MockGate)>,
    compaction_failure: Mutex<Option<MockCompactionFailure>>,
}

struct MockCompactionFlight {
    operation_id: CompactionOperationId,
    terminal_tx: Option<tokio::sync::oneshot::Sender<BackendCompactionResult>>,
}

impl MockBackend {
    /// The launch script is the host's mock-launch reservation, carried in
    /// `config.mock_launch`. It is installed in the actor's configuration
    /// before the command loop starts, so it governs the launch turn with no
    /// binding race by construction.
    async fn spawn_with_launch(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), String> {
        let launch_script = match config.mock_launch.clone() {
            None => default_mock_script(),
            Some(MockLaunch::Script(script)) => *script,
            Some(MockLaunch::CloseBeforeResumeBarrier) => {
                return Err(
                    "mock close-before-resume-barrier launch behavior applies only to resume"
                        .to_owned(),
                );
            }
        };
        #[cfg(all(feature = "test-support", target_os = "linux"))]
        if let Some(process) = launch_script.native_process.clone() {
            Box::pin((*process).run()).await?;
        }
        let scripted_busy_self_turn = launch_script.busy_self_turn_once;
        let mid_turn_steering = launch_script.mid_turn_steering;
        let atomic_replacement = launch_script.atomic_replacement;
        let shutdown_gate = launch_script.shutdown_gate.clone();
        let interrupt_gate = launch_script.interrupt_gate.clone();
        let send_gate = launch_script.send_gate.clone();
        let workspace_relocation_gate = launch_script.workspace_relocation_gate.clone();
        let compaction_observation_gates = launch_script.compaction_observation_gates.clone();
        let compaction_failure = Mutex::new(launch_script.compaction_failure);
        let initial_origin = initial_input.origin;
        let initial_message = initial_input.message;
        let agent_control_await_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::agent_control_mcp::AGENT_CONTROL_AWAIT_MCP_SERVER_NAME,
        );
        let config_mcp = emit::startup_http_mcp(&config.startup_mcp_servers, "tyde-config");
        let tychat_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::tychat_mcp::TYCHAT_MCP_SERVER_NAME,
        );
        let startup_mcp_servers = summarize_startup_mcp_servers(&config);
        let session_id = SessionId(Uuid::new_v4().to_string());
        let now = now_ms();
        let resolved_spawn_config = config.resolved_spawn_config.clone();
        let mut compaction_capability = native_mock_compaction_capability();
        if let Some(coordinator) = launch_script.compaction_coordinator {
            compaction_capability.coordinator = coordinator;
        }
        if let Some(availability) = launch_script.compaction_availability.clone() {
            compaction_capability.availability = availability;
        }

        {
            let mut store = session_store()
                .lock()
                .expect("mock backend session store mutex poisoned");
            store.insert(
                session_id.0.clone(),
                MockSessionRecord {
                    workspace_roots,
                    launch_project: None,
                    prompts: Vec::new(),
                    resume_continuation: launch_script.resume_continuation.clone(),
                    resume_launches: launch_script.resume_launches.clone(),
                    resume_replay: launch_script.resume_replay.clone(),
                    user_bubbles: launch_script.user_bubbles,
                    startup_mcp_servers: startup_mcp_servers.clone(),
                    instructions: resolved_spawn_config.instructions,
                    steering_body: resolved_spawn_config.steering_body,
                    builtin_steering: resolved_spawn_config.builtin_steering,
                    skills: resolved_spawn_config
                        .skills
                        .into_iter()
                        .map(|skill| summarize_skill(&skill))
                        .collect(),
                    excluded_tool_categories: resolved_spawn_config.excluded_tool_categories,
                    access_mode: resolved_spawn_config.access_mode,
                    compaction_capability: compaction_capability.clone(),
                    created_at_ms: now,
                    updated_at_ms: now,
                },
            );
        }

        let (command_tx, command_rx) = mpsc::unbounded_channel::<MockCommand>();
        let (backend_events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let events_tx = MockEventSender::new(backend_events_tx);
        let subagent_emitter = config.subagent_emitter.clone();
        let (control, control_rx, terminal_report) = MockControl::channel(command_tx.clone());
        let session_id_for_task = session_id.clone();

        start_mock_command_loop(
            session_id_for_task,
            command_rx,
            events_tx.clone(),
            subagent_emitter,
            control_rx,
            terminal_report,
            MockLoopConfig {
                initial_message: Some(initial_message),
                initial_origin,
                user_bubbles_from_history: false,
                agent_control_await_mcp,
                tychat_mcp,
                config_mcp,
                launch_script,
            },
        );

        Ok((
            Self {
                command_tx,
                events_tx: Some(events_tx.downgrade()),
                session_id,
                busy_self_turn_fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                active_compaction: Arc::new(Mutex::new(None)),
                compaction_capability,
                control,
                scripted_busy_self_turn,
                controlled_resume_replay: None,
                mid_turn_steering,
                atomic_replacement,
                shutdown_gate: shutdown_gate.clone(),
                interrupt_gate,
                send_gate: send_gate.clone(),
                workspace_relocation_gate: workspace_relocation_gate.clone(),
                compaction_observation_gates: compaction_observation_gates.clone(),
                compaction_failure,
            },
            EventStream::new_backend(events_rx),
        ))
    }

    /// [`Backend::resume`] plus an optional launch script (see
    /// [`MockBackend::spawn_with_launch`]). A launch reservation applies to
    /// every newly created backend instance, including resume and fork.
    async fn resume_with_launch(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> Result<(Self, EventStream), String> {
        let (scripted_launch, stored_roots) = session_store()
            .lock()
            .expect("mock backend session store mutex poisoned")
            .get_mut(&session_id.0)
            .map_or((None, None), |record| {
                (
                    record.resume_launches.pop_front(),
                    Some(record.workspace_roots.clone()),
                )
            });
        // Providers store a session under its workspace, so a scripted restart
        // can only resume where the session was last relocated to.
        if scripted_launch.is_some() && stored_roots.as_ref() != Some(&workspace_roots) {
            return Err(format!(
                "mock session is stored in {stored_roots:?}, not {workspace_roots:?}"
            ));
        }
        let launch_project = tyde_process_env::launch::current_project().map(|project| project.id);
        let (launch_script, close_before_barrier) =
            match (scripted_launch, config.mock_launch.clone()) {
                (Some(MockResumeLaunch::Fail(error)), _) => {
                    return Err(format!(
                        "{error}: {}",
                        launch_binding_report(launch_project.as_ref(), &workspace_roots)
                    ));
                }
                (Some(MockResumeLaunch::Hang(hang)), _) => {
                    hang.0.signal();
                    return std::future::pending().await;
                }
                (Some(MockResumeLaunch::Script(script)), _) => (script, false),
                (None, None) => (default_mock_script(), false),
                (None, Some(MockLaunch::Script(script))) => (*script, false),
                (None, Some(MockLaunch::CloseBeforeResumeBarrier)) => (default_mock_script(), true),
            };
        let scripted_busy_self_turn = launch_script.busy_self_turn_once;
        let mid_turn_steering = launch_script.mid_turn_steering;
        let atomic_replacement = launch_script.atomic_replacement;
        let shutdown_gate = launch_script.shutdown_gate.clone();
        let interrupt_gate = launch_script.interrupt_gate.clone();
        let send_gate = launch_script.send_gate.clone();
        let workspace_relocation_gate = launch_script.workspace_relocation_gate.clone();
        let compaction_observation_gates = launch_script.compaction_observation_gates.clone();
        let compaction_failure = Mutex::new(launch_script.compaction_failure);
        let agent_control_await_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::agent_control_mcp::AGENT_CONTROL_AWAIT_MCP_SERVER_NAME,
        );
        let config_mcp = emit::startup_http_mcp(&config.startup_mcp_servers, "tyde-config");
        let tychat_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::tychat_mcp::TYCHAT_MCP_SERVER_NAME,
        );
        let startup_mcp_servers = summarize_startup_mcp_servers(&config);
        let resolved_spawn_config = config.resolved_spawn_config.clone();
        let (
            replay_prompts,
            session_user_bubbles,
            compaction_capability,
            resume_continuation,
            resume_replay,
        ) = {
            let mut store = session_store()
                .lock()
                .expect("mock backend session store mutex poisoned");
            let Some(record) = store.get_mut(&session_id.0) else {
                return Err(format!("unknown mock session {}", session_id.0));
            };
            let replay_prompts = record.prompts.clone();
            record.user_bubbles |= launch_script.user_bubbles;
            let user_bubbles = record.user_bubbles;
            record.workspace_roots = workspace_roots;
            record.launch_project = launch_project;
            record.startup_mcp_servers = startup_mcp_servers;
            record.instructions = resolved_spawn_config.instructions;
            record.steering_body = resolved_spawn_config.steering_body;
            record.builtin_steering = resolved_spawn_config.builtin_steering;
            record.skills = resolved_spawn_config
                .skills
                .into_iter()
                .map(|skill| summarize_skill(&skill))
                .collect();
            record.excluded_tool_categories = resolved_spawn_config.excluded_tool_categories;
            record.access_mode = resolved_spawn_config.access_mode;
            record.updated_at_ms = now_ms();
            (
                replay_prompts,
                user_bubbles,
                record.compaction_capability.clone(),
                record.resume_continuation.take(),
                record.resume_replay.take(),
            )
        };

        let (command_tx, command_rx) = mpsc::unbounded_channel::<MockCommand>();
        let (backend_events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        if let Some(replay) = &resume_replay {
            replay.bind(backend_events_tx.clone());
        }
        let send_gate =
            send_gate.or_else(|| resume_replay.as_ref().and_then(MockResumeReplay::send_gate));
        let events_tx = MockEventSender::new(backend_events_tx);
        let subagent_emitter = config.subagent_emitter.clone();
        let (control, control_rx, terminal_report) = MockControl::channel(command_tx.clone());
        let session_id_for_task = session_id.clone();

        if close_before_barrier {
            return Ok((
                Self {
                    command_tx,
                    events_tx: None,
                    session_id,
                    busy_self_turn_fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    active_compaction: Arc::new(Mutex::new(None)),
                    compaction_capability,
                    control,
                    scripted_busy_self_turn,
                    controlled_resume_replay: resume_replay.clone(),
                    mid_turn_steering,
                    atomic_replacement,
                    shutdown_gate: shutdown_gate.clone(),
                    interrupt_gate,
                    send_gate: send_gate.clone(),
                    workspace_relocation_gate: workspace_relocation_gate.clone(),
                    compaction_observation_gates: compaction_observation_gates.clone(),
                    compaction_failure,
                },
                EventStream::new_backend(events_rx),
            ));
        }

        let controlled_resume_replay = resume_replay.clone();
        let replay_tx = events_tx.clone();
        let replay_session_id = session_id.clone();
        crate::backend::subprocess::spawn(async move {
            if let Some((replay, _)) = &resume_continuation {
                replay.wait().await;
            }
            if resume_replay.is_none() {
                emit_resume_history(
                    &replay_tx,
                    &replay_session_id,
                    &replay_prompts,
                    session_user_bubbles,
                );
                if resume_continuation.is_some() {
                    replay_tx.send_event(emit::typing(true));
                    tracing::info!("mock resume queued live typing before replay boundary");
                }
                replay_tx.send_event(BackendEvent::ResumeReplayComplete(Ok(())));
            }
            start_mock_command_loop(
                session_id_for_task,
                command_rx,
                replay_tx.clone(),
                subagent_emitter,
                control_rx,
                terminal_report,
                MockLoopConfig {
                    initial_message: None,
                    initial_origin: None,
                    user_bubbles_from_history: session_user_bubbles,
                    agent_control_await_mcp,
                    tychat_mcp,
                    config_mcp,
                    launch_script,
                },
            );

            if let Some((_, finish)) = resume_continuation {
                // The provider turn has already started before replay settled.
                replay_tx.send_event(emit::stream_start("mock", Some(MOCK_MODEL.to_owned())));
                replay_tx.send_event(BackendEvent::Chat(
                    protocol::ChatEvent::StreamReasoningDelta(protocol::StreamTextDeltaData {
                        text: "continued reasoning".to_owned(),
                    }),
                ));
                tracing::info!("mock resume queued reasoning after replay");
                finish.wait().await;
                replay_tx.send_event(emit::stream_end(emit::mock_assistant_message(
                    Some(ChatMessageId(Uuid::new_v4().to_string())),
                    "continued response".to_owned(),
                )));
                replay_tx.send_event(emit::typing(false));
            }
        });

        Ok((
            Self {
                command_tx,
                events_tx: Some(events_tx.downgrade()),
                session_id,
                busy_self_turn_fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                active_compaction: Arc::new(Mutex::new(None)),
                compaction_capability,
                control,
                scripted_busy_self_turn,
                controlled_resume_replay,
                mid_turn_steering,
                atomic_replacement,
                shutdown_gate: shutdown_gate.clone(),
                interrupt_gate,
                send_gate: send_gate.clone(),
                workspace_relocation_gate: workspace_relocation_gate.clone(),
                compaction_observation_gates: compaction_observation_gates.clone(),
                compaction_failure,
            },
            EventStream::new_backend(events_rx),
        ))
    }

    /// [`Backend::fork`] plus an optional launch script (see
    /// [`MockBackend::spawn_with_launch`]).
    async fn fork_with_launch(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        from_session_id: SessionId,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), BackendStartupError> {
        let launch_script = match config.mock_launch.clone() {
            None => default_mock_script(),
            Some(MockLaunch::Script(script)) => *script,
            Some(MockLaunch::CloseBeforeResumeBarrier) => {
                return Err(BackendStartupError::backend_failed(
                    "mock close-before-resume-barrier launch behavior applies only to resume",
                ));
            }
        };
        let scripted_busy_self_turn = launch_script.busy_self_turn_once;
        let mid_turn_steering = launch_script.mid_turn_steering;
        let atomic_replacement = launch_script.atomic_replacement;
        let shutdown_gate = launch_script.shutdown_gate.clone();
        let interrupt_gate = launch_script.interrupt_gate.clone();
        let send_gate = launch_script.send_gate.clone();
        let workspace_relocation_gate = launch_script.workspace_relocation_gate.clone();
        let compaction_observation_gates = launch_script.compaction_observation_gates.clone();
        let compaction_failure = Mutex::new(launch_script.compaction_failure);
        let initial_origin = initial_input.origin;
        let initial_message = initial_input.message;
        let agent_control_await_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::agent_control_mcp::AGENT_CONTROL_AWAIT_MCP_SERVER_NAME,
        );
        let config_mcp = emit::startup_http_mcp(&config.startup_mcp_servers, "tyde-config");
        let tychat_mcp = emit::startup_http_mcp(
            &config.startup_mcp_servers,
            crate::tychat_mcp::TYCHAT_MCP_SERVER_NAME,
        );
        let startup_mcp_servers = summarize_startup_mcp_servers(&config);
        let session_id = SessionId(Uuid::new_v4().to_string());
        let now = now_ms();
        let resolved_spawn_config = config.resolved_spawn_config.clone();

        let (compaction_capability, source_user_bubbles) = {
            let mut store = session_store()
                .lock()
                .expect("mock backend session store mutex poisoned");
            let Some(source) = store.get(&from_session_id.0).cloned() else {
                return Err(BackendStartupError::backend_failed(format!(
                    "unknown mock session {}",
                    from_session_id.0
                )));
            };
            let compaction_capability = source.compaction_capability.clone();
            store.insert(
                session_id.0.clone(),
                MockSessionRecord {
                    workspace_roots,
                    launch_project: None,
                    prompts: source.prompts,
                    resume_continuation: launch_script.resume_continuation.clone(),
                    resume_launches: launch_script.resume_launches.clone(),
                    resume_replay: launch_script.resume_replay.clone(),
                    user_bubbles: source.user_bubbles || launch_script.user_bubbles,
                    startup_mcp_servers,
                    instructions: resolved_spawn_config.instructions,
                    steering_body: resolved_spawn_config.steering_body,
                    builtin_steering: resolved_spawn_config.builtin_steering,
                    skills: resolved_spawn_config
                        .skills
                        .into_iter()
                        .map(|skill| summarize_skill(&skill))
                        .collect(),
                    excluded_tool_categories: resolved_spawn_config.excluded_tool_categories,
                    access_mode: resolved_spawn_config.access_mode,
                    compaction_capability: compaction_capability.clone(),
                    created_at_ms: now,
                    updated_at_ms: now,
                },
            );
            (compaction_capability, source.user_bubbles)
        };

        let (command_tx, command_rx) = mpsc::unbounded_channel::<MockCommand>();
        let (backend_events_tx, events_rx) = mpsc::unbounded_channel::<BackendEvent>();
        let events_tx = MockEventSender::new(backend_events_tx);
        let subagent_emitter = config.subagent_emitter.clone();
        let (control, control_rx, terminal_report) = MockControl::channel(command_tx.clone());
        let session_id_for_task = session_id.clone();
        start_mock_command_loop(
            session_id_for_task,
            command_rx,
            events_tx.clone(),
            subagent_emitter,
            control_rx,
            terminal_report,
            MockLoopConfig {
                initial_message: Some(initial_message),
                initial_origin,
                user_bubbles_from_history: source_user_bubbles,
                agent_control_await_mcp,
                tychat_mcp,
                config_mcp,
                launch_script,
            },
        );

        Ok((
            Self {
                command_tx,
                events_tx: Some(events_tx.downgrade()),
                session_id,
                busy_self_turn_fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                active_compaction: Arc::new(Mutex::new(None)),
                compaction_capability,
                control,
                scripted_busy_self_turn,
                controlled_resume_replay: None,
                mid_turn_steering,
                atomic_replacement,
                shutdown_gate: shutdown_gate.clone(),
                interrupt_gate,
                send_gate: send_gate.clone(),
                workspace_relocation_gate: workspace_relocation_gate.clone(),
                compaction_observation_gates: compaction_observation_gates.clone(),
                compaction_failure,
            },
            EventStream::new_backend(events_rx),
        ))
    }
}

fn native_mock_compaction_capability() -> BackendCompactionCapability {
    BackendCompactionCapability {
        coordinator: BackendCompactionCoordinator::ContextOperation,
        availability: BackendCompactionAvailability::Native {
            mechanism: BackendCompactionMechanism::JsonRpcRequest,
        },
        provider_version: Some("mock-native-compaction-v1".to_owned()),
        protocol_version: Some("mock-native-compaction-v1".to_owned()),
        evidence: BackendCompactionCapabilityEvidence::AdapterContract,
    }
}

fn default_mock_script() -> MockScript {
    MockScript::new().with_unbounded_echo()
}

impl Backend for MockBackend {
    fn validate_tool_categories(categories: &[protocol::ToolCategory]) -> Result<(), String> {
        for category in categories {
            match category {
                protocol::ToolCategory::AskUser | protocol::ToolCategory::AgentDelegation => {}
            }
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn discover_in_workspace(
        context: &super::BackendProbeContext,
    ) -> Result<super::BackendDiscovery, super::BackendDiscoveryError> {
        context
            .mock_discovery
            .as_ref()
            .ok_or_else(|| "mock discovery not configured".to_owned())?
            .respond()
            .await
            .map_err(super::BackendDiscoveryError::from)
    }

    fn capabilities() -> tyde_agent_adapter::BackendCapabilities {
        [
            tyde_agent_adapter::BackendCapability::ListSessions,
            tyde_agent_adapter::BackendCapability::ResumeSession,
            tyde_agent_adapter::BackendCapability::ForkSession,
            tyde_agent_adapter::BackendCapability::Interrupt,
            tyde_agent_adapter::BackendCapability::StartupMcpServers,
            tyde_agent_adapter::BackendCapability::AgentControlTools,
            tyde_agent_adapter::BackendCapability::Subagents,
            tyde_agent_adapter::BackendCapability::CompactionReported,
            tyde_agent_adapter::BackendCapability::AgentInitiatedTurns,
            tyde_agent_adapter::BackendCapability::GenericOtherTool,
            tyde_agent_adapter::BackendCapability::SlashCommands,
            tyde_agent_adapter::BackendCapability::RestartInWorkspace,
        ]
        .into()
    }

    fn session_settings_schema() -> protocol::SessionSettingsSchema {
        empty_session_settings_schema(BackendKind::Claude)
    }

    async fn spawn_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), String> {
        Self::spawn_with_launch(workspace_roots, config, initial_input).await
    }

    async fn resume_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        session_id: SessionId,
    ) -> Result<(Self, EventStream), String> {
        Self::resume_with_launch(workspace_roots, config, session_id).await
    }

    async fn relocate_stopped_session(
        session_id: &SessionId,
        relocation: &super::BackendSessionRelocation,
    ) -> Result<(), String> {
        let mut store = session_store()
            .lock()
            .expect("mock backend session store mutex poisoned");
        let record = store
            .get_mut(&session_id.0)
            .ok_or_else(|| "cannot relocate an unknown mock session".to_owned())?;
        if record.workspace_roots != relocation.source.roots {
            return Err(format!(
                "mock session is stored in {:?}, not the relocation source {:?}",
                record.workspace_roots, relocation.source.roots
            ));
        }
        record.workspace_roots = relocation.destination.roots.clone();
        Ok(())
    }

    async fn fork_in_workspace(
        workspace_roots: Vec<String>,
        config: BackendSpawnConfig,
        from_session_id: SessionId,
        initial_input: protocol::SendMessagePayload,
    ) -> Result<(Self, EventStream), BackendStartupError> {
        Self::fork_with_launch(workspace_roots, config, from_session_id, initial_input).await
    }

    #[cfg(feature = "test-support")]
    fn mock_control(&self) -> Option<MockControl> {
        Some(self.control.clone())
    }

    async fn list_sessions_in_workspace(
        _context: &crate::backend::BackendProbeContext,
    ) -> Result<Vec<BackendSession>, String> {
        let store = session_store()
            .lock()
            .expect("mock backend session store mutex poisoned");
        let mut sessions: Vec<_> = store
            .iter()
            .map(|(id, record)| BackendSession {
                id: SessionId(id.clone()),
                backend_kind: BackendKind::Claude,
                workspace_roots: record.workspace_roots.clone(),
                title: Some(format!("Mock session {}", &id[..8.min(id.len())])),
                token_count: None,
                created_at_ms: Some(record.created_at_ms),
                updated_at_ms: Some(record.updated_at_ms),
                resumable: true,
            })
            .collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
        Ok(sessions)
    }

    fn set_workspace_roots(
        &mut self,
        roots: Vec<String>,
    ) -> impl std::future::Future<Output = Result<(), super::WorkspaceRelocationError>> + Send + 'static
    {
        let command_tx = self.command_tx.clone();
        let workspace_gate = self.workspace_relocation_gate.clone();
        async move {
            if let Some(gate) = workspace_gate
                && gate.wait().await
            {
                return Err(super::WorkspaceRelocationError::Busy);
            }
            let roots = crate::backend::validate_local_workspace_roots(roots)
                .map_err(super::WorkspaceRelocationError::Rejected)?;
            let (reply, received) = tokio::sync::oneshot::channel();
            command_tx
                .send(MockCommand::SetWorkspaceRoots { roots, reply })
                .map_err(|_| {
                    super::WorkspaceRelocationError::Rejected("Mock backend is closed".to_owned())
                })?;
            received.await.map_err(|_| {
                super::WorkspaceRelocationError::OutcomeUnknown(
                    "Mock backend closed during relocation".to_owned(),
                )
            })?
        }
    }

    fn session_id(&self) -> SessionId {
        self.session_id.clone()
    }

    fn compaction_capability(&self) -> BackendCompactionCapability {
        self.compaction_capability.clone()
    }

    async fn begin_compaction(&self, request: BackendCompactionRequest) -> BackendCompactionStart {
        if let Some(start) =
            super::compaction::not_dispatched_for_capability(&self.compaction_capability)
        {
            return start;
        }
        let Some(events_tx) = self
            .events_tx
            .as_ref()
            .and_then(WeakMockEventSender::upgrade)
        else {
            return BackendCompactionStart::NotDispatched {
                reason: BackendCompactionNotDispatchedReason::BackendClosed,
            };
        };
        if events_tx.is_active() {
            return BackendCompactionStart::Deferred {
                reason: BackendCompactionDeferredReason::ActiveTurn,
            };
        }
        if self
            .active_compaction
            .lock()
            .expect("mock active compaction mutex poisoned")
            .is_some()
        {
            return BackendCompactionStart::Deferred {
                reason: BackendCompactionDeferredReason::AnotherCompactionActive,
            };
        }
        self.control.record_compaction_attempt();
        let failure = {
            let mut failure = self
                .compaction_failure
                .lock()
                .expect("mock compaction failure mutex");
            let current = *failure;
            if matches!(current, Some(MockCompactionFailure::QuotaExceededOnce)) {
                *failure = None;
            }
            current
        };
        if let Some(failure) = failure {
            if matches!(failure, MockCompactionFailure::NotDispatched) {
                return BackendCompactionStart::NotDispatched {
                    reason: BackendCompactionNotDispatchedReason::InvalidFocus,
                };
            }
            let (terminal_tx, terminal) = tokio::sync::oneshot::channel();
            let operation_id = request.operation_id;
            let _ = terminal_tx.send(BackendCompactionResult {
                operation_id: operation_id.clone(),
                dispatch: BackendCompactionDispatchState::Rejected,
                mutation: BackendCompactionMutationState::NotObserved,
                outcome: Err(super::BackendCompactionFailure {
                    kind: super::BackendCompactionFailureKind::ProviderRejected,
                    message: match failure {
                        MockCompactionFailure::QuotaExceeded | MockCompactionFailure::QuotaExceededOnce =>
                            "Error during compaction: You've hit your session limit · resets 2:10pm (America/Los_Angeles)",
                        _ => "mock native compaction rejected",
                    }.to_owned(),
                }),
                provider_session_id: Some(self.session_id.clone()),
                metrics: CompactionMetrics::default(),
                post_context_tokens: PostCompactionTokenCount::Unknown,
                evidence: BackendCompactionTerminalEvidence::None,
            });
            return BackendCompactionStart::Accepted(BackendAcceptedCompaction {
                operation_id,
                terminal,
            });
        }
        let (terminal_tx, terminal) = tokio::sync::oneshot::channel();
        let operation_id = request.operation_id.clone();
        *self
            .active_compaction
            .lock()
            .expect("mock active compaction mutex poisoned") = Some(MockCompactionFlight {
            operation_id: operation_id.clone(),
            terminal_tx: Some(terminal_tx),
        });
        let _ = events_tx.send_compaction(BackendCompactionEvent::Progress(
            BackendCompactionProgress {
                operation_id: operation_id.clone(),
                stage: CompactionStage::Dispatching,
                elapsed_ms: Some(0),
            },
        ));

        let active_compaction = Arc::clone(&self.active_compaction);
        let session_id = self.session_id.clone();
        let observation_gates = self.compaction_observation_gates.clone();
        crate::backend::subprocess::spawn(async move {
            tokio::task::yield_now().await;
            let _ = events_tx.send_compaction(BackendCompactionEvent::Progress(
                BackendCompactionProgress {
                    operation_id: operation_id.clone(),
                    stage: CompactionStage::Finalizing,
                    elapsed_ms: Some(1),
                },
            ));
            let terminal_tx = {
                let mut active = active_compaction
                    .lock()
                    .expect("mock active compaction mutex poisoned");
                let Some(flight) = active.as_mut() else {
                    return;
                };
                if flight.operation_id != operation_id {
                    return;
                }
                flight.terminal_tx.take()
            };
            let evidence = if observation_gates.is_some() {
                BackendCompactionTerminalEvidence::Claude {
                    session_id: Some(session_id.0.clone()),
                    boundary_uuid: Some(operation_id.0.clone()),
                    compact_result: None,
                    terminal_result_seen: true,
                }
            } else {
                BackendCompactionTerminalEvidence::None
            };
            let observation_id = evidence.observation_id();
            let result = BackendCompactionResult {
                operation_id: operation_id.clone(),
                dispatch: BackendCompactionDispatchState::Accepted,
                mutation: BackendCompactionMutationState::Completed,
                outcome: Ok(BackendCompactionSuccess {
                    mechanism: CompactionMethod::NativeRpc,
                }),
                provider_session_id: Some(session_id.clone()),
                metrics: CompactionMetrics {
                    before_tokens: Some(12_000),
                    after_tokens: Some(3_000),
                    ..CompactionMetrics::default()
                },
                post_context_tokens: PostCompactionTokenCount::Trusted(3_000),
                evidence,
            };
            if let Some(terminal_tx) = terminal_tx {
                let _ = terminal_tx.send(result);
            }
            {
                let mut active = active_compaction
                    .lock()
                    .expect("mock active compaction mutex poisoned");
                if active
                    .as_ref()
                    .is_some_and(|flight| flight.operation_id == operation_id)
                {
                    *active = None;
                }
            }
            if let Some((release, sent)) = observation_gates {
                release.wait().await;
                let _ = events_tx.send_compaction(BackendCompactionEvent::Observed(Box::new(
                    super::compaction::BackendObservedCompaction {
                        observation_id: observation_id.expect("scripted compaction correlation"),
                        trigger: CompactionTrigger::BackendObservedManual,
                        method: CompactionMethod::NativeRpc,
                        provider_session_id: Some(session_id),
                        metrics: CompactionMetrics {
                            before_tokens: Some(12_000),
                            after_tokens: Some(3_000),
                            ..CompactionMetrics::default()
                        },
                        source:
                            super::compaction::BackendCompactionObservationSource::ClaudeBoundary {
                                boundary_uuid: operation_id.0,
                            },
                        user_focus: None,
                    },
                )));
                sent.wait().await;
            }
        });

        BackendCompactionStart::Accepted(BackendAcceptedCompaction {
            operation_id: request.operation_id,
            terminal,
        })
    }

    async fn send(&self, input: AgentInput) -> bool {
        if self
            .active_compaction
            .lock()
            .expect("mock active compaction mutex poisoned")
            .is_some()
        {
            return false;
        }
        #[cfg(any(test, feature = "test-support"))]
        let accepted_message = match &input {
            AgentInput::SendMessage(payload) => Some(payload.clone()),
            _ => None,
        };
        let accepted = self.command_tx.send(MockCommand::Input(input)).is_ok();
        #[cfg(any(test, feature = "test-support"))]
        if accepted && let Some(payload) = accepted_message {
            accepted_messages()
                .lock()
                .expect("mock accepted message log mutex poisoned")
                .push((self.session_id.clone(), payload));
        }
        accepted
    }

    async fn send_with_outcome(&self, input: AgentInput) -> crate::backend::SendOutcome {
        use crate::backend::SendOutcome;
        if self
            .active_compaction
            .lock()
            .expect("mock active compaction mutex poisoned")
            .is_some()
        {
            return SendOutcome::Busy(input);
        }
        if matches!(input, AgentInput::SendMessage(_))
            && self
                .controlled_resume_replay
                .as_ref()
                .is_some_and(MockResumeReplay::is_turn_active)
        {
            tracing::info!("mock resume rejected follow-up while provider turn is active");
            return SendOutcome::Busy(input);
        }
        if matches!(input, AgentInput::SendMessage(_))
            && self.scripted_busy_self_turn
            && !self
                .busy_self_turn_fired
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = self.command_tx.send(MockCommand::EmitBusySelfTurn);
            return SendOutcome::Busy(input);
        }
        if matches!(input, AgentInput::SendMessage(_))
            && let Some(gate) = self.send_gate.as_ref()
            && gate.wait().await
        {
            let _ = self.command_tx.send(MockCommand::EmitBusySelfTurn);
            return SendOutcome::Busy(input);
        }
        if self.send(input).await {
            SendOutcome::Accepted
        } else {
            SendOutcome::Closed
        }
    }

    async fn steer(&self, payload: protocol::SendMessagePayload) -> crate::backend::SteerOutcome {
        if !self.mid_turn_steering || payload.tool_response.is_some() {
            return crate::backend::SteerOutcome::Unsupported(payload);
        }
        self.control.steer(payload).await
    }

    async fn interrupt(&self) -> bool {
        if let Some(gate) = &self.interrupt_gate {
            gate.wait().await;
        }
        let accepted = self.command_tx.send(MockCommand::Interrupt).is_ok();
        if accepted {
            self.control.record_interrupt_request();
        }
        accepted
    }

    fn opens_replacement_turns(&self) -> bool {
        self.atomic_replacement
    }

    async fn interrupt_and_send(
        &self,
        payload: protocol::SendMessagePayload,
    ) -> crate::backend::InterruptAndSendOutcome {
        use crate::backend::InterruptAndSendOutcome;
        if !self.interrupt().await {
            return InterruptAndSendOutcome::Refused(payload);
        }
        if !self.atomic_replacement {
            return InterruptAndSendOutcome::Interrupted(payload);
        }
        if !self.send(AgentInput::SendMessage(payload)).await {
            return InterruptAndSendOutcome::Closed;
        }
        // Work the provider had waiting runs behind the replacement.
        if self.scripted_busy_self_turn
            && !self
                .busy_self_turn_fired
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = self.command_tx.send(MockCommand::EmitBusySelfTurn);
        }
        InterruptAndSendOutcome::Started
    }

    async fn shutdown(mut self) {
        if let Some(gate) = self.shutdown_gate.take() {
            gate.wait().await;
        }
    }
}

fn summarize_startup_mcp_servers(config: &BackendSpawnConfig) -> Vec<String> {
    config
        .startup_mcp_servers
        .iter()
        .map(|server| match &server.transport {
            StartupMcpTransport::Http { .. } => format!("{}(http)", server.name),
            StartupMcpTransport::Stdio { .. } => format!("{}(stdio)", server.name),
        })
        .collect()
}

fn record_prompt(session_id: &SessionId, prompt: &str) -> usize {
    let mut store = session_store()
        .lock()
        .expect("mock backend session store mutex poisoned");
    let Some(record) = store.get_mut(&session_id.0) else {
        return 0;
    };
    record.prompts.push(prompt.to_string());
    record.updated_at_ms = now_ms();
    record.prompts.len().saturating_sub(1)
}

fn emit_resume_history(
    events_tx: &MockEventSender,
    session_id: &SessionId,
    prompts: &[String],
    user_bubbles: bool,
) {
    for (prompt_index, prompt) in prompts.iter().enumerate() {
        if prompt.trim() == "/compact" {
            let _ = events_tx.send_event(emit::user_bubble(prompt, None));
            let _ = events_tx.send_event(emit::compaction_observation(
                session_id,
                prompt_index,
                CompactionTrigger::UserTyped,
                CompactionMethod::NativeTextCommand,
            ));
            continue;
        }
        if user_bubbles {
            let _ = events_tx.send_event(emit::user_bubble(prompt, None));
        }
        let content = format!(
            "{}mock backend response to: {prompt}",
            startup_mcp_response_prefix(session_id)
        );
        let _ = events_tx.send_event(emit::message_added(emit::mock_assistant_message(
            Some(ChatMessageId(Uuid::new_v4().to_string())),
            content,
        )));
    }
}

fn mock_prompt_history(session_id: &SessionId) -> Vec<String> {
    let store = session_store()
        .lock()
        .expect("mock backend session store mutex poisoned");
    store
        .get(&session_id.0)
        .map(|record| record.prompts.clone())
        .unwrap_or_default()
}

/// What the backend was handed at launch, echoed back at the front of every
/// ordinary response so tests can assert on delivery.
fn startup_mcp_response_prefix(session_id: &SessionId) -> String {
    let store = session_store()
        .lock()
        .expect("mock backend session store mutex poisoned");
    let Some(record) = store.get(&session_id.0) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if !record.startup_mcp_servers.is_empty() {
        parts.push(format!(
            "[startup_mcp_servers: {}]",
            record.startup_mcp_servers.join(", ")
        ));
    }
    if let Some(instructions) = record.instructions.as_ref() {
        parts.push(format!("[instructions: {}]", summarize_text(instructions)));
    }
    if !record.steering_body.trim().is_empty() {
        parts.push(format!(
            "[steering: {}]",
            summarize_text(&record.steering_body)
        ));
    }
    if !record.builtin_steering.trim().is_empty() {
        parts.push(format!(
            "[builtin_steering: {}]",
            summarize_text(&record.builtin_steering)
        ));
    }
    if !record.skills.is_empty() {
        parts.push(format!("[skills: {}]", record.skills.join(", ")));
    }
    if !record.excluded_tool_categories.is_empty() {
        parts.push(format!(
            "[excluded_tool_categories: {:?}]",
            record.excluded_tool_categories
        ));
    }
    if record.access_mode != BackendAccessMode::Unrestricted {
        parts.push(format!("[access_mode: {:?}]", record.access_mode));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("{} ", parts.join(" "))
}

fn summarize_text(text: &str) -> String {
    text.trim().replace('\n', "\\n")
}

fn summarize_skill(skill: &crate::backend::customization::ResolvedSkill) -> String {
    skill.name.clone()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is before UNIX_EPOCH")
        .as_millis() as u64
}

pub(crate) fn disabled_discovery(
    kind: BackendKind,
    context: &super::BackendProbeContext,
) -> Result<super::BackendDiscovery, String> {
    match kind {
        BackendKind::Claude => Ok(super::BackendDiscovery {
            schema: protocol::SessionSettingsSchema {
                model_resolutions: Default::default(),
                backend_kind: kind,
                fields: [
                    ("model", "Model", vec!["haiku", "sonnet", "opus", "fable"]),
                    (
                        "effort",
                        "Effort",
                        vec!["low", "medium", "high", "xhigh", "max"],
                    ),
                    ("speed", "Speed", vec!["standard", "fast"]),
                ]
                .into_iter()
                .map(|(key, label, values)| protocol::SessionSettingField {
                    key: key.to_owned(),
                    label: label.to_owned(),
                    description: None,
                    use_slider: key == "effort",
                    select_options_by_setting: None,
                    field_type: protocol::SessionSettingFieldType::Select {
                        options: values
                            .into_iter()
                            .map(|value| protocol::SelectOption {
                                value: value.to_owned(),
                                label: value.to_owned(),
                            })
                            .collect(),
                        default: None,
                        nullable: true,
                    },
                })
                .collect(),
            },
            launch_profiles: Vec::new(),
        }),
        BackendKind::Antigravity => Ok(super::BackendDiscovery {
            schema: protocol::SessionSettingsSchema {
                model_resolutions: Default::default(),
                backend_kind: kind,
                fields: vec![protocol::SessionSettingField {
                    key: "model".to_owned(),
                    label: "Model".to_owned(),
                    description: None,
                    use_slider: false,
                    select_options_by_setting: None,
                    field_type: protocol::SessionSettingFieldType::Select {
                        options: ["Gemini 3.7 Flash (Low)", "Claude Sonnet 4.6 (Thinking)"]
                            .into_iter()
                            .map(|model| protocol::SelectOption {
                                value: model.to_owned(),
                                label: model.to_owned(),
                            })
                            .collect(),
                        default: None,
                        nullable: true,
                    },
                }],
            },
            launch_profiles: Vec::new(),
        }),
        BackendKind::Hermes => Ok(super::BackendDiscovery {
            schema: mock_filtered_model_schema(kind, context),
            launch_profiles: Vec::new(),
        }),
        _ => Err(format!(
            "{kind:?} model discovery is unavailable because backend probing is disabled"
        )),
    }
}

fn mock_filtered_model_schema(
    kind: BackendKind,
    context: &super::BackendProbeContext,
) -> protocol::SessionSettingsSchema {
    let mut schema = super::session_settings_schema_for_backend(kind);
    let disabled = context
        .disabled_providers
        .get(protocol::hermes_config::HERMES_DEFAULT_PROFILE)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let options = [
        ("mock-anthropic", "mock-claude"),
        ("mock-openai", "mock-gpt"),
    ]
    .into_iter()
    .filter(|(provider, _)| !disabled.iter().any(|disabled| disabled == provider))
    .map(|(provider, model)| protocol::SelectOption {
        value: serde_json::json!({"model": model, "provider": provider}).to_string(),
        label: format!("{provider} — {model}"),
    })
    .collect();
    schema.fields.insert(
        0,
        protocol::SessionSettingField {
            key: "model".to_owned(),
            label: "Model".to_owned(),
            description: None,
            use_slider: false,
            select_options_by_setting: None,
            field_type: protocol::SessionSettingFieldType::Select {
                options,
                default: None,
                nullable: true,
            },
        },
    );
    schema
}
