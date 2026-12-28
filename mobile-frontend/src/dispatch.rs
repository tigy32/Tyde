use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use leptos::prelude::{GetUntracked, Set, Update, WithUntracked, Write};

use protocol::MobileAccessErrorCode;
use protocol::types::{AgentCompactNotifyPayload, AgentCompactStatus};
use protocol::{
    AgentActivity, AgentActivityChangedPayload, AgentActivityStatsPayload,
    AgentActivitySummaryPayload, AgentBootstrapEvent, AgentBootstrapPayload, AgentClosedPayload,
    AgentErrorPayload, AgentId, AgentOrigin, AgentRenamedPayload, AgentStartPayload,
    AgentTurnStateNotifyPayload, BackendCapacityPayload, BackendConfigSchemasPayload,
    BackendSetupPayload, BrowseBootstrapListing, BrowseBootstrapPayload, ChatEvent,
    ClientErrorCode, CodeIntelOverviewPayload, CommandErrorPayload,
    ContextCompactionCapabilityPayload, ContextCompactionNotifyPayload, CustomAgentNotifyPayload,
    Envelope, FrameKind, HeartbeatPayload, HostBrowseEntriesPayload, HostBrowseErrorPayload,
    HostBrowseOpenedPayload, LaunchProfileCatalogPayload, ListSessionsPayload,
    McpServerNotifyPayload, NewAgentPayload, ProjectBootstrapPayload, ProjectEventPayload,
    ProjectFileContentsPayload, ProjectGitDiffPayload, ProjectGitStatusPayload, ProjectId,
    ProjectNotifyPayload, QueuedMessagesPayload, RejectCode, RejectPayload, ReviewBootstrapPayload,
    ReviewEventPayload, ReviewId, SeqMismatch, SessionHistoryPayload, SessionListPayload,
    SessionSchemasPayload, SessionSettingsPayload, SkillNotifyPayload, SteeringNotifyPayload,
    StreamPath, TaskTokenUsagePayload, TeamCompactNotifyPayload, TeamCompactStatus,
    TeamContextCompactionNotifyPayload, TeamDraftNotifyPayload, TeamMemberBindingNotifyPayload,
    TeamMemberNotifyPayload, TeamMemberShuffleSuggestionNotifyPayload, TeamNotifyPayload,
    TeamPresetCatalogNotifyPayload,
};

use crate::bridge;
use crate::state::MobileShellError;
#[cfg(all(test, target_arch = "wasm32"))]
use crate::state::PendingSessionHistoryRequest;
use crate::state::{
    ActiveAgentRef, AgentInfo, AgentRef, AppState, ChatMessageEntry, ConnectionStatus,
    HeartbeatOutcome, HostBrowseSession, LocalHostId, PositionedCompactionMarker, ProjectDiffRef,
    ProjectFileRef, ProjectFileState, ProjectInfo, ReviewRef, SessionHistoryState, SessionInfo,
    SessionListLoadState, StreamingState, ToolRequestEntry, TransientEvent,
    reduce_project_diff_response,
};
use settings_model::{HostBootstrapPayload, HostSettingsPayload};

struct FrontendSeqValidator {
    expected: HashMap<(LocalHostId, StreamPath), u64>,
}

impl FrontendSeqValidator {
    fn new() -> Self {
        Self {
            expected: HashMap::new(),
        }
    }

    fn validate(
        &mut self,
        host: &LocalHostId,
        stream: &StreamPath,
        seq: u64,
        kind: FrameKind,
    ) -> Result<(), SeqMismatch> {
        let key = (host.clone(), stream.clone());
        let expected = self.expected.get(&key).copied().unwrap_or(0);
        if seq != expected {
            return Err(SeqMismatch {
                stream: stream.clone(),
                kind,
                expected,
                got: seq,
            });
        }
        self.expected.insert(key, expected + 1);
        Ok(())
    }

    fn reset_host(&mut self, host: &LocalHostId) {
        self.expected.retain(|(h, _), _| h != host);
    }
}

thread_local! {
    static INBOUND_SEQ: RefCell<FrontendSeqValidator> = RefCell::new(FrontendSeqValidator::new());
}

pub fn reset_inbound_seq_for_host(host: &LocalHostId) {
    INBOUND_SEQ.with(|validator| validator.borrow_mut().reset_host(host));
}

/// Test helper: prime the inbound validators for `host` so subsequent
/// dispatch calls behave as if the server had already delivered a
/// `Welcome` (seq 0) + `HostBootstrap` (seq 1) pair on the
/// `/host/<host>` stream.
///
/// After priming, the `FrontendSeqValidator` is rewound so tests can
/// dispatch their first envelope at seq `0` without a seq-mismatch error.
#[cfg(all(test, target_arch = "wasm32"))]
pub fn prime_host_for_tests(state: &AppState, host: &LocalHostId) {
    prime_host_with_bootstrap_for_tests(state, host, |_| {});
}

/// Test helper: like [`prime_host_for_tests`], but lets the test shape the
/// delivered `HostBootstrap` payload before it is dispatched.
#[cfg(all(test, target_arch = "wasm32"))]
pub fn prime_host_with_bootstrap_for_tests(
    state: &AppState,
    host: &LocalHostId,
    customize: impl FnOnce(&mut HostBootstrapPayload),
) {
    use protocol::{
        BackendSetupPayload as BootstrapBackendSetup, HostBootstrapPayload as BootstrapHostPayload,
        MobileAccessStatePayload as BootstrapMobileAccess,
        MobileConnectionStatus as BootstrapConnectionStatus,
        MobilePairingState as BootstrapPairingState, PROTOCOL_VERSION, TYDE_VERSION,
        TeamPresetCatalog as BootstrapTeamPresetCatalog, WelcomePayload as BootstrapWelcome,
    };
    use settings_model::HostSettings as BootstrapHostSettings;

    reset_inbound_seq_for_host(host);

    let host_stream = StreamPath(format!("/host/{}", host.0));
    let welcome = BootstrapWelcome {
        mobile_client_bootstrap: None,
        protocol_version: PROTOCOL_VERSION,
        tyde_version: TYDE_VERSION,
        release_version: None,
    };
    let mut bootstrap = BootstrapHostPayload {
        profiles: Default::default(),
        agent_lanes: Default::default(),
        workbench_support: Default::default(),
        self_improvement: Default::default(),
        tychat: Default::default(),
        dots: Default::default(),
        agents_with_background_work: Vec::new(),
        settings: BootstrapHostSettings {
            workbenches: Default::default(),
            resume_previous_agents: settings_model::default_resume_previous_agents(),
            pause_swarms_on_restart: false,
            review: Default::default(),
            self_improvement: Default::default(),
            enabled_backends: Vec::new(),
            default_backend: None,
            default_launch_profile_id: None,
            enable_mobile_connections: false,

            mobile_direct_hosting_enabled: false,
            mobile_direct_bind_addr: None,
            mobile_direct_public_origin: None,
            mobile_direct_bundle_dir: None,
            tyde_debug_mcp_enabled: false,
            tyde_agent_control_mcp_enabled: true,
            tyde_agent_control_max_depth: settings_model::default_agent_control_max_depth(),
            delegation_launch_profile_order:
                settings_model::default_delegation_launch_profile_order(),
            complexity_tiers_enabled: false,
            backend_tier_configs: std::collections::HashMap::new(),
            background_agent_features: Default::default(),
            supervisor: Default::default(),
            usage_limits: Default::default(),
            code_intel: Default::default(),
            backend_config: std::collections::HashMap::new(),
            launch_profiles: Default::default(),
            hermes_disabled_providers: Default::default(),
            voice: Default::default(),
            tychat: Default::default(),
            chatgpt_dots_enabled: false,
        },
        settings_etag: String::new(),
        settings_schema: serde_json::Value::Null,
        configured_secrets: Vec::new(),
        mobile_access: BootstrapMobileAccess {
            connection_status: BootstrapConnectionStatus::Disabled,
            pairing: BootstrapPairingState::Idle,
            paired_devices: Vec::new(),
            direct_hosting: protocol::MobileDirectHostingStatus::Disabled,
        },
        backend_setup: BootstrapBackendSetup {
            backends: Vec::new(),
        },
        session_schemas: Vec::new(),
        backend_config_schemas: Vec::new(),
        backend_config_snapshots: Vec::new(),
        launch_profile_catalog: Default::default(),
        sessions: Vec::new(),
        session_list: Default::default(),
        projects: Vec::new(),
        mcp_servers: Vec::new(),
        skills: Vec::new(),
        steering: Vec::new(),
        custom_agents: Vec::new(),
        team_preset_catalog: BootstrapTeamPresetCatalog {
            role_presets: Vec::new(),
            personality_traits: Vec::new(),
            personality_presets: Vec::new(),
            team_templates: Vec::new(),
        },
        team_drafts: Vec::new(),
        teams: Vec::new(),
        team_members: Vec::new(),
        team_member_bindings: Vec::new(),
        project_catalog_warning: None,
        teams_store_load_error: None,
        swarms: Vec::new(),
        swarm_drafts: Vec::new(),
        agent_restoration_failures: Vec::new(),
        agents: Vec::new(),
        task_token_usages: Vec::new(),
        workflow_summaries: Vec::new(),
        workflow_diagnostics: Vec::new(),
        workflow_runs: Vec::new(),
        workflow_locations: Vec::new(),
        agents_view_preferences: None,
    };
    customize(&mut bootstrap);

    let welcome_env = Envelope::from_payload(host_stream.clone(), FrameKind::Welcome, 0, &welcome)
        .expect("synthetic Welcome");
    dispatch_envelope(state, host, welcome_env);
    let bootstrap_env =
        Envelope::from_payload(host_stream, FrameKind::HostBootstrap, 1, &bootstrap)
            .expect("synthetic HostBootstrap");
    dispatch_envelope(state, host, bootstrap_env);

    // Let the test's next envelope start a fresh sequence.
    INBOUND_SEQ.with(|validator| validator.borrow_mut().reset_host(host));
}

pub fn dispatch_envelope(state: &AppState, host: &LocalHostId, envelope: Envelope) {
    if let Err(error) = INBOUND_SEQ.with(|validator| {
        validator
            .borrow_mut()
            .validate(host, &envelope.stream, envelope.seq, envelope.kind)
    }) {
        let message = format!(
            "mobile frontend sequence-number violation host={} stream={} kind={}: expected {}, got {}; closing dispatch for envelope",
            host, error.stream, error.kind, error.expected, error.got
        );
        log::error!("{message}");
        if envelope.kind == FrameKind::SessionList {
            clear_session_list_loading(state, host);
        }
        report_protocol_error(
            state,
            host,
            bridge::ConnectionInvalidation::SequenceViolation { message },
        );
        return;
    }
    match envelope.kind {
        FrameKind::Welcome => {
            let payload = match envelope.parse_payload::<protocol::WelcomePayload>() {
                Ok(payload) if payload.protocol_version == protocol::PROTOCOL_VERSION => payload,
                _ => {
                    report_protocol_error(
                        state,
                        host,
                        bridge::ConnectionInvalidation::ProtocolViolation {
                            message: "Invalid Welcome handshake payload".into(),
                        },
                    );
                    return;
                }
            };
            if crate::native::is_native() && !crate::bundle::native_release_matches(&payload) {
                let message = if payload.mobile_client_bootstrap.is_none() {
                    "Update Tyde host to support native client bootstrap."
                } else {
                    "The host changed its client target. Return Home to load its exact client."
                }
                .to_owned();
                report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation {
                        message: message.clone(),
                    },
                );
                clear_protocol_runtime(state, host);
                state.connection_statuses.update(|map| {
                    map.insert(
                        host.clone(),
                        ConnectionStatus::UpdateRequired {
                            host_protocol: payload.protocol_version,
                            app_protocol: protocol::PROTOCOL_VERSION,
                            release_version: payload.release_version.clone(),
                        },
                    );
                });
                state.host_releases.update(|map| {
                    map.insert(
                        host.clone(),
                        crate::bundle::HostRelease::NativeIncompatible(payload),
                    );
                });
                state.mobile_shell_error.set(Some(MobileShellError {
                    code: MobileAccessErrorCode::VersionMismatch,
                    message,
                }));
                return;
            }
            if state.host_stream_untracked(host).as_ref() == Some(&envelope.stream) {
                log::info!(
                    "mobile_bundle_sync received live Welcome release_present={}",
                    payload.release_version.is_some()
                );
                state.host_releases.update(|m| {
                    m.insert(
                        host.clone(),
                        crate::bundle::HostRelease::Welcome {
                            stream: envelope.stream.clone(),
                            payload,
                        },
                    );
                });
            }
            state.command_errors_by_host.update(|map| {
                map.remove(host);
            });
            state.heartbeat_pending_since_by_host.update(|map| {
                map.remove(host);
            });
            state.heartbeat_round_trip_ms_by_host.update(|map| {
                map.remove(host);
            });
            state.connection_statuses.update(|map| {
                map.insert(host.clone(), ConnectionStatus::Bootstrapping);
            });
            state.settings_writes.update(|writes| {
                if let Some(write) = writes.get_mut(host)
                    && write.outcome.is_none()
                {
                    write.outcome = Some(Err(
                        "Connection replaced before the host confirmed this save.".into(),
                    ));
                }
            });
            // Sessions/projects/teams etc. arrive via HostBootstrap (seq 1
            // on the host stream).  We do not pre-clear anything here because
            // apply_host_bootstrap replaces each collection atomically, so
            // data stays visible until the moment it is refreshed rather than
            // flashing blank between Welcome and HostBootstrap.
            log::info!("connected to host {}", host);
        }
        FrameKind::HostBootstrap => match envelope.parse_payload::<HostBootstrapPayload>() {
            Ok(payload) => apply_host_bootstrap(state, host, &envelope.stream, payload),
            Err(error) => {
                let message = format!(
                    "failed to parse HostBootstrap host={} stream={} seq={}: {}",
                    host, envelope.stream, envelope.seq, error
                );
                log::error!("{message}");
                report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation { message },
                );
            }
        },
        FrameKind::HeartbeatAck => match envelope.parse_payload::<HeartbeatPayload>() {
            Ok(payload) => {
                let pending_since = state
                    .heartbeat_pending_since_by_host
                    .with_untracked(|pending| pending.get(host).copied());
                if pending_since == Some(payload.client_sent_at_ms) {
                    state.settle_heartbeat(
                        host,
                        payload.client_sent_at_ms,
                        HeartbeatOutcome::Acknowledged,
                    );
                    let round_trip_ms = unix_time_ms().saturating_sub(payload.client_sent_at_ms);
                    state.heartbeat_round_trip_ms_by_host.update(|round_trips| {
                        round_trips.insert(host.clone(), round_trip_ms);
                    });
                } else {
                    log::warn!(
                        "ignoring stale heartbeat acknowledgment from host {host}: sent_at_ms={}",
                        payload.client_sent_at_ms
                    );
                }
            }
            Err(error) => log::error!(
                "failed to parse HeartbeatAck host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::AgentBootstrap => match envelope.parse_payload::<AgentBootstrapPayload>() {
            Ok(payload) => apply_agent_bootstrap(state, host, &envelope.stream, payload),
            Err(error) => log::error!(
                "failed to parse AgentBootstrap host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::ProjectBootstrap => {
            if let Some(project_id) = resolve_project_id(&envelope.stream) {
                match envelope.parse_payload::<ProjectBootstrapPayload>() {
                    Ok(payload) => apply_project_bootstrap(state, host, project_id, payload),
                    Err(error) => log::error!(
                        "failed to parse ProjectBootstrap host={} stream={} seq={}: {}",
                        host,
                        envelope.stream,
                        envelope.seq,
                        error
                    ),
                }
            }
        }
        FrameKind::ReviewBootstrap => {
            if let Some(review_id) = resolve_review_id(&envelope.stream) {
                match envelope.parse_payload::<ReviewBootstrapPayload>() {
                    Ok(payload) => apply_review_bootstrap(state, host, review_id, payload),
                    Err(error) => log::error!(
                        "failed to parse ReviewBootstrap host={} stream={} seq={}: {}",
                        host,
                        envelope.stream,
                        envelope.seq,
                        error
                    ),
                }
            }
        }
        FrameKind::BrowseBootstrap => match envelope.parse_payload::<BrowseBootstrapPayload>() {
            Ok(payload) => apply_browse_bootstrap(state, host, &envelope.stream, payload),
            Err(error) => log::error!(
                "failed to parse BrowseBootstrap host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::TerminalBootstrap => {
            // mobile does not yet model terminals — log and ignore.
            log::info!(
                "ignoring TerminalBootstrap on mobile host={} stream={}",
                host,
                envelope.stream
            );
        }
        FrameKind::Reject => {
            if let Ok(payload) = envelope.parse_payload::<RejectPayload>() {
                apply_reject(state, host, &envelope.stream, payload);
                clear_session_history_loading_for_host(state, host);
            }
        }
        FrameKind::CommandError => {
            if let Ok(payload) = envelope.parse_payload::<CommandErrorPayload>() {
                let message = if payload.request_kind == FrameKind::ProfileCommand {
                    payload.message.clone()
                } else {
                    format!(
                        "{} failed on {}: {}",
                        payload.operation, payload.stream, payload.message
                    )
                };
                log::error!("command error on {host}: {message}");
                if payload.request_kind == FrameKind::EditQueuedMessage
                    && let Some(request_id) = payload.request_id
                {
                    state.command_errors_by_request.update(|errors| {
                        errors.insert(request_id, payload.message);
                    });
                    return;
                }
                if matches!(
                    payload.request_kind,
                    FrameKind::SettingsWrite | FrameKind::SettingsRecordWrite
                ) {
                    state.settings_writes.update(|writes| {
                        if let Some(write) = writes.get_mut(host)
                            && write.request_kind == payload.request_kind
                            && write.outcome.is_none()
                        {
                            write.outcome = Some(Err(payload.message.clone()));
                        }
                    });
                }
                if matches!(payload.request_kind, FrameKind::SpawnAgent)
                    && payload.stream == envelope.stream
                {
                    crate::quick_launch::spawn_failed(host, &envelope.stream, &payload.message);
                }
                if matches!(payload.request_kind, FrameKind::SpawnAgent)
                    && state
                        .native_chat_destination
                        .get_untracked()
                        .as_ref()
                        .is_some_and(|target| {
                            target.local_host_id == *host
                                && target.stream == envelope.stream
                                && payload.stream == envelope.stream
                        })
                {
                    state.native_chat_destination.set(None);
                }
                if matches!(payload.request_kind, FrameKind::LoadAgent) {
                    // A failed LoadAgent leaves the chat spinning forever
                    // because the bootstrap snapshot never arrives. Surface a
                    // chat-local error row (which retires the spinner) instead
                    // of a host-level banner, so the failure is visible exactly
                    // where the user opened the chat. The load latch is kept so
                    // the auto-load effect does not retry on its next run.
                    surface_load_agent_error(state, host, &payload);
                } else {
                    state.command_errors_by_host.update(|map| {
                        map.insert(host.clone(), message);
                    });
                    if matches!(payload.request_kind, FrameKind::ListSessions) {
                        clear_session_list_loading(state, host);
                    }
                    clear_session_history_loading_on_error(state, host, &payload);
                }
            }
        }
        FrameKind::HostSettings => {
            if let Ok(payload) = envelope.parse_payload::<HostSettingsPayload>() {
                state.host_settings_by_host.update(|map| {
                    map.insert(host.clone(), payload.settings);
                });
            }
        }
        FrameKind::SettingsRecordWriteResult => {
            match envelope.parse_payload::<protocol::SettingsRecordWriteResultPayload>() {
                Ok(result) => {
                    state.settings_writes.update(|writes| {
                        if let Some(write) = writes.get_mut(host)
                            && write.id == result.write_id
                        {
                            write.outcome = Some(result.outcome.map_err(|error| error.message));
                        }
                    });
                }
                Err(error) => report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation {
                        message: format!("Invalid settings record write result: {error}"),
                    },
                ),
            }
        }
        FrameKind::SettingsWriteResult => {
            match envelope.parse_payload::<protocol::SettingsWriteResultPayload>() {
                Ok(result) => {
                    state.settings_writes.update(|writes| {
                        if let Some(write) = writes.get_mut(host)
                            && write.id == result.write_id
                        {
                            write.outcome =
                                Some(if result.applied && result.field_errors.is_empty() {
                                    Ok(())
                                } else if result.field_errors.is_empty() {
                                    Err("The host rejected the settings change.".into())
                                } else {
                                    Err(result
                                        .field_errors
                                        .into_iter()
                                        .map(|error| error.message)
                                        .collect::<Vec<_>>()
                                        .join(" "))
                                });
                        }
                    });
                }
                Err(error) => report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation {
                        message: format!("Invalid settings write result: {error}"),
                    },
                ),
            }
        }
        FrameKind::VoiceCapabilities => {
            if let Ok(payload) = envelope.parse_payload::<protocol::VoiceCapabilitiesPayload>() {
                state.voice_capabilities_by_host.update(|caps| {
                    caps.insert(host.clone(), payload);
                });
            }
        }
        FrameKind::VoiceAccepted
        | FrameKind::VoiceTranscript
        | FrameKind::VoiceState
        | FrameKind::VoiceOutput
        | FrameKind::VoiceStop
        | FrameKind::VoiceError => crate::voice::handle_control(state, host, &envelope),
        FrameKind::AgentBackgroundWorkNotify => {
            match envelope.parse_payload::<protocol::AgentBackgroundWorkNotifyPayload>() {
                Ok(payload) => {
                    let agent_ref = AgentRef {
                        local_host_id: host.clone(),
                        agent_id: payload.agent_id,
                    };
                    log::info!(
                        "dispatch agent_background_work_notify host={} agent_id={} has_background_work={}",
                        host,
                        agent_ref.agent_id,
                        payload.has_background_work
                    );
                    state.agents_with_background_work.update(|agents| {
                        if payload.has_background_work {
                            agents.insert(agent_ref);
                        } else {
                            agents.remove(&agent_ref);
                        }
                    });
                }
                Err(error) => log::error!("failed to parse AgentBackgroundWorkNotify: {error}"),
            }
        }
        FrameKind::AgentTurnStateNotify => {
            match envelope.parse_payload::<AgentTurnStateNotifyPayload>() {
                Ok(payload) => {
                    let agent_ref = AgentRef {
                        local_host_id: host.clone(),
                        agent_id: payload.agent_id,
                    };
                    log::info!(
                        "dispatch agent_turn_state_notify host={} agent_id={} activity={:?}",
                        host,
                        agent_ref.agent_id,
                        payload.activity
                    );
                    if !agent_is_fatal(state, &agent_ref) {
                        set_agent_activity(state, agent_ref, payload.activity);
                    }
                }
                Err(error) => log::error!(
                    "failed to parse AgentTurnStateNotify host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        FrameKind::AgentActivitySummary => {
            match envelope.parse_payload::<AgentActivitySummaryPayload>() {
                Ok(_payload) => {}
                Err(error) => log::error!(
                    "failed to parse AgentActivitySummary host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        FrameKind::TaskTokenUsage => {
            if let Err(error) = envelope.parse_payload::<TaskTokenUsagePayload>() {
                log::error!(
                    "failed to parse TaskTokenUsage host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                );
            }
        }
        FrameKind::BackendSetup => {
            if let Ok(payload) = envelope.parse_payload::<BackendSetupPayload>() {
                state.backend_setup_by_host.update(|map| {
                    map.insert(host.clone(), payload.backends);
                });
            }
        }
        FrameKind::BackendCapacity => match envelope.parse_payload::<BackendCapacityPayload>() {
            Ok(payload) => {
                // Full replacement for this host — the server owns the canonical
                // per-(host, backend) snapshot and re-emits it on every change,
                // so mobile holds no history and merges nothing.
                state.backend_capacity_by_host.update(|by_host| {
                    let host_capacity = by_host.entry(host.clone()).or_default();
                    host_capacity.clear();
                    for snapshot in payload.snapshots {
                        host_capacity.insert(snapshot.backend_kind, snapshot);
                    }
                });
            }
            Err(error) => log::error!(
                "failed to parse BackendCapacity host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::BackendConfigSchemas => {
            if let Err(error) = envelope.parse_payload::<BackendConfigSchemasPayload>() {
                log::error!(
                    "failed to parse BackendConfigSchemas host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                );
            }
        }
        FrameKind::SessionSchemas => {
            if let Ok(payload) = envelope.parse_payload::<SessionSchemasPayload>() {
                let mut schemas = HashMap::new();
                for schema in payload.schemas {
                    schemas.insert(schema.backend_kind(), schema);
                }
                state.session_schemas_by_host.update(|map| {
                    map.insert(host.clone(), schemas);
                });
            }
        }
        FrameKind::SessionSettings => {
            let agent_ref = resolve_agent_ref(state, host, &envelope.stream);
            if let (Some(agent_ref), Ok(payload)) = (
                agent_ref,
                envelope.parse_payload::<SessionSettingsPayload>(),
            ) {
                state.agent_session_settings.update(|map| {
                    map.insert(agent_ref.clone(), payload.values);
                });
                state.agent_session_schemas.update(|map| {
                    map.insert(agent_ref, payload.schema);
                });
            }
        }
        FrameKind::QueuedMessages => {
            let agent_ref = resolve_agent_ref(state, host, &envelope.stream);
            if let (Some(agent_ref), Ok(payload)) =
                (agent_ref, envelope.parse_payload::<QueuedMessagesPayload>())
            {
                state.agent_message_queue.update(|map| {
                    map.insert(agent_ref, payload.messages);
                });
            }
        }
        FrameKind::NewAgent => match envelope.parse_payload::<NewAgentPayload>() {
            Ok(payload) => {
                let agent_id = payload.agent_id.clone();
                let instance_stream = payload.instance_stream.clone();
                let origin = payload.origin;
                let started = payload.session_id.is_some();
                let activity = payload.activity;
                let review_recipient = payload.review_recipient;
                log::info!(
                    "mobile_apply_new_agent host={} agent_id={} instance_stream={} origin={:?} activity={:?}",
                    host,
                    agent_id,
                    instance_stream,
                    origin,
                    activity
                );
                let info = AgentInfo {
                    owner: payload.owner,
                    local_host_id: host.clone(),
                    agent_id: payload.agent_id,
                    name: payload.name.clone(),
                    origin,
                    backend_kind: payload.backend_kind,
                    workspace_roots: payload.workspace_roots,
                    project_id: payload.project_id,
                    parent_agent_id: payload.parent_agent_id,
                    session_id: payload.session_id,
                    custom_agent_id: payload.custom_agent_id,
                    created_at_ms: payload.created_at_ms,
                    instance_stream: payload.instance_stream,
                    started,
                    fatal_error: None,
                    review_recipient,
                };
                state.agents.update(|agents| {
                    agents.retain(|a| !(a.local_host_id == *host && a.agent_id == agent_id));
                    agents.push(info);
                });
                set_agent_activity(
                    state,
                    AgentRef {
                        local_host_id: host.clone(),
                        agent_id: agent_id.clone(),
                    },
                    activity,
                );

                if crate::native::is_native() {
                    crate::native::open_created_chat(state);
                } else if matches!(origin, AgentOrigin::User)
                    && !has_compaction_in_progress_for_host(state, host)
                {
                    state.active_agent.set(Some(ActiveAgentRef {
                        local_host_id: host.clone(),
                        agent_id,
                    }));
                    state.show_chat();
                }
            }
            Err(error) => log::error!(
                "failed to parse NewAgent host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::AgentStart => match envelope.parse_payload::<AgentStartPayload>() {
            Ok(payload) => {
                if envelope.stream.spawn_parent().is_some() {
                    crate::quick_launch::spawn_published(host, &envelope.stream, &payload.agent_id);
                    crate::native::creation_published(
                        state,
                        host,
                        &envelope.stream,
                        payload.agent_id,
                    );
                } else {
                    apply_agent_start(state, host, &envelope.stream, payload);
                }
            }
            Err(error) => log::error!(
                "failed to parse AgentStart host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::ProfilesState => match envelope.parse_payload::<protocol::ProfilesState>() {
            Ok(payload) => state.apply_profiles(host, payload),
            Err(error) => {
                log::error!("failed to parse ProfilesState host={host}: {error}");
                state.set_command_error(host, format!("Could not read people: {error}"));
            }
        },
        FrameKind::AgentLanes => match envelope.parse_payload::<protocol::AgentLanes>() {
            Ok(payload) => state.agent_lanes_by_host.update(|hosts| {
                hosts.insert(host.clone(), payload);
            }),
            Err(error) => {
                log::error!("failed to parse AgentLanes host={host}: {error}");
                state.set_command_error(host, format!("Could not read lanes: {error}"));
            }
        },
        FrameKind::AgentTydePermissionRequestChanged => {
            match envelope.parse_payload::<protocol::AgentTydePermissionRequestChangedPayload>() {
                Ok(payload) => {
                    let agent_ref = AgentRef {
                        local_host_id: host.clone(),
                        agent_id: payload.agent_id,
                    };
                    set_pending_permission_request(state, &agent_ref, payload.request);
                }
                Err(error) => report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation {
                        message: format!("Invalid permission request: {error}"),
                    },
                ),
            }
        }
        FrameKind::AgentOwnerChanged => {
            match envelope.parse_payload::<protocol::AgentOwnerChangedPayload>() {
                Ok(payload) => state.apply_agent_owner(host, &payload.agent_id, payload.owner),
                Err(error) => {
                    log::error!("failed to parse AgentOwnerChanged host={host}: {error}");
                    state.set_command_error(
                        host,
                        format!("Could not read a chat's person: {error}"),
                    );
                }
            }
        }
        FrameKind::AgentParentChanged => {
            match envelope.parse_payload::<protocol::AgentParentChangedPayload>() {
                Ok(payload) => {
                    state.apply_agent_parent(host, &payload.agent_id, payload.parent_agent_id)
                }
                Err(error) => {
                    log::error!("failed to parse AgentParentChanged host={host}: {error}");
                    state.set_command_error(
                        host,
                        format!("Could not read a chat's parent: {error}"),
                    );
                }
            }
        }
        FrameKind::AgentMoveResult => {
            if let Ok(payload) = envelope.parse_payload::<protocol::types::AgentMoveResultPayload>()
                && let Ok(start) = payload.result
            {
                state.agents.update(|agents| {
                    if let Some(agent) = agents.iter_mut().find(|agent| {
                        agent.local_host_id == *host && agent.agent_id == start.agent_id
                    }) {
                        agent.project_id = start.project_id;
                        agent.workspace_roots = start.workspace_roots;
                    }
                });
            }
        }
        FrameKind::AgentRenamed => {
            if let Ok(payload) = envelope.parse_payload::<AgentRenamedPayload>() {
                let agent_ref = AgentRef {
                    local_host_id: host.clone(),
                    agent_id: payload.agent_id.clone(),
                };
                state.agents.update(|agents| {
                    if let Some(agent) = agents
                        .iter_mut()
                        .find(|a| a.local_host_id == *host && a.agent_id == payload.agent_id)
                    {
                        agent.name = payload.name.clone();
                    }
                });
                state.streaming_text.update(|map| {
                    if let Some(streaming) = map.get_mut(&agent_ref) {
                        streaming.agent_name = payload.name;
                    }
                });
            }
        }
        FrameKind::AgentClosed => {
            if let Ok(payload) = envelope.parse_payload::<AgentClosedPayload>() {
                let agent_id = payload.agent_id;
                let agent_ref = AgentRef {
                    local_host_id: host.clone(),
                    agent_id: agent_id.clone(),
                };
                state.agents.update(|agents| {
                    agents.retain(|a| !(a.local_host_id == *host && a.agent_id == agent_id));
                });
                drop_agent_state(state, &agent_ref);

                let was_active = state.active_agent.with_untracked(|a| {
                    a.as_ref()
                        .is_some_and(|a| a.local_host_id == *host && a.agent_id == agent_id)
                });
                if was_active {
                    state.active_agent.set(None);
                    state.viewing_chat.set(false);
                }
            }
        }
        FrameKind::HumanInputStatus => {
            match envelope.parse_payload::<protocol::HumanInputStatusPayload>() {
                Ok(payload) => {
                    let agent = AgentRef {
                        local_host_id: host.clone(),
                        agent_id: payload.agent_id.clone(),
                    };
                    state.apply_human_input_status(&agent, payload);
                }
                Err(error) => report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation {
                        message: format!("Invalid human input admission event: {error}"),
                    },
                ),
            }
        }
        FrameKind::AgentError => {
            if let Ok(payload) = envelope.parse_payload::<AgentErrorPayload>() {
                let agent_ref = AgentRef {
                    local_host_id: host.clone(),
                    agent_id: payload.agent_id.clone(),
                };
                apply_agent_error(state, &agent_ref, &payload);
            }
        }
        FrameKind::ChatEvent => dispatch_chat_event(state, host, &envelope.stream, &envelope),
        FrameKind::ContextCompactionNotify => {
            match envelope.parse_payload::<ContextCompactionNotifyPayload>() {
                Ok(payload) => {
                    apply_context_compaction_notify(state, host, &envelope.stream, payload)
                }
                Err(error) => log::error!(
                    "failed to parse ContextCompactionNotify host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        FrameKind::ContextCompactionCapability => {
            match envelope.parse_payload::<ContextCompactionCapabilityPayload>() {
                Ok(payload) => {
                    apply_context_compaction_capability(state, host, &envelope.stream, payload)
                }
                Err(error) => log::error!(
                    "failed to parse ContextCompactionCapability host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        FrameKind::SessionHistory => match envelope.parse_payload::<SessionHistoryPayload>() {
            Ok(payload) => apply_session_history(state, host, &envelope.stream, payload),
            Err(error) => log::error!(
                "failed to parse SessionHistory host={} stream={} seq={}: {}",
                host,
                envelope.stream,
                envelope.seq,
                error
            ),
        },
        FrameKind::SessionList => match envelope.parse_payload::<SessionListPayload>() {
            Ok(payload) => {
                apply_session_list_page(state, host, payload);
            }
            Err(error) => {
                let message = format!(
                    "failed to parse SessionList payload host={} stream={} seq={}: {}",
                    host, envelope.stream, envelope.seq, error
                );
                log::error!("{message}");
                state.command_errors_by_host.update(|map| {
                    map.insert(host.clone(), message.clone());
                });
                clear_session_list_loading(state, host);
                report_protocol_error(
                    state,
                    host,
                    bridge::ConnectionInvalidation::ProtocolViolation { message },
                );
            }
        },
        FrameKind::BoardState => match envelope.parse_payload::<protocol::BoardStatePayload>() {
            Ok(board) => {
                let key = (host.clone(), board.project_id.clone());
                state.board_errors.update(|errors| {
                    if errors
                        .get(&key)
                        .is_some_and(|error| error.code == protocol::BoardErrorCode::Storage)
                    {
                        errors.remove(&key);
                    }
                });
                state.boards.update(|boards| {
                    boards.insert(key, board);
                });
            }
            Err(error) => report_protocol_error(
                state,
                host,
                bridge::ConnectionInvalidation::ProtocolViolation {
                    message: format!("Invalid board state: {error}"),
                },
            ),
        },
        FrameKind::BoardError => match envelope.parse_payload::<protocol::BoardErrorPayload>() {
            Ok(error) => {
                let key = (host.clone(), error.project_id.clone());
                if error.code == protocol::BoardErrorCode::Storage {
                    state.boards.update(|boards| {
                        boards.remove(&key);
                    });
                }
                state.board_errors.update(|errors| {
                    if errors
                        .get(&key)
                        .is_some_and(|existing| existing.code == protocol::BoardErrorCode::Storage)
                        && error.code != protocol::BoardErrorCode::Storage
                    {
                        log::warn!(
                            "Board command rejected while storage is unavailable: code={:?}",
                            error.code
                        );
                    } else {
                        errors.insert(key, error);
                    }
                });
            }
            Err(error) => report_protocol_error(
                state,
                host,
                bridge::ConnectionInvalidation::ProtocolViolation {
                    message: format!("Invalid board error: {error}"),
                },
            ),
        },
        FrameKind::ProjectNotify => {
            if let Ok(payload) = envelope.parse_payload::<ProjectNotifyPayload>() {
                match payload {
                    ProjectNotifyPayload::Upsert { project } => {
                        state.projects.update(|projects| {
                            if let Some(existing) = projects
                                .iter_mut()
                                .find(|e| e.local_host_id == *host && e.project.id == project.id)
                            {
                                existing.project = project;
                            } else {
                                projects.push(ProjectInfo {
                                    local_host_id: host.clone(),
                                    project,
                                });
                            }
                            state.sort_projects(projects);
                        });
                    }
                    ProjectNotifyPayload::Delete { project } => {
                        let pid = project.id.clone();
                        state.boards.update(|boards| {
                            boards.remove(&(host.clone(), pid.clone()));
                        });
                        state.board_errors.update(|errors| {
                            errors.remove(&(host.clone(), pid.clone()));
                        });
                        state.board_project.update(|target| {
                            if target.as_ref().is_some_and(|target| {
                                &target.local_host_id == host && target.project_id == pid
                            }) {
                                *target = None;
                            }
                        });
                        state.projects.update(|projects| {
                            projects.retain(|e| !(e.local_host_id == *host && e.project.id == pid));
                        });
                        state.git_status.update(|m| {
                            m.remove(&(host.clone(), project.id));
                        });
                        state.project_file_contents.update(|m| {
                            m.retain(|key, _| {
                                !(key.local_host_id == *host && key.project_id == pid)
                            });
                        });
                        state.project_diffs.update(|m| {
                            m.retain(|key, _| {
                                !(key.local_host_id == *host && key.project_id == pid)
                            });
                        });
                        state.review_summaries.update(|m| {
                            m.remove(&(host.clone(), pid));
                        });
                    }
                }
            }
        }
        // Mobile has no file browser; the host does not send these to mobile
        // connections, but a frame in flight across a reconnect must not be a
        // protocol violation.
        FrameKind::ProjectFileList => {}
        FrameKind::ProjectGitStatus => {
            if let Some(project_id) = resolve_project_id(&envelope.stream)
                && let Ok(payload) = envelope.parse_payload::<ProjectGitStatusPayload>()
            {
                state.git_status.update(|git_status| {
                    git_status.insert((host.clone(), project_id), payload.roots);
                });
            }
        }
        FrameKind::ProjectFileContents => {
            if let Some(project_id) = resolve_project_id(&envelope.stream)
                && let Ok(payload) = envelope.parse_payload::<ProjectFileContentsPayload>()
            {
                let key = ProjectFileRef {
                    local_host_id: host.clone(),
                    project_id,
                    path: payload.path.clone(),
                };
                state.project_file_contents.update(|files| {
                    files.insert(key, ProjectFileState::from(payload));
                });
            }
        }
        FrameKind::ProjectGitDiff => {
            if let Some(project_id) = resolve_project_id(&envelope.stream)
                && let Ok(payload) = envelope.parse_payload::<ProjectGitDiffPayload>()
            {
                let key = ProjectDiffRef {
                    local_host_id: host.clone(),
                    project_id,
                    root: payload.root.clone(),
                    scope: payload.scope,
                    path: payload.path.clone(),
                };
                let current = state
                    .project_diffs
                    .with_untracked(|diffs| diffs.get(&key).cloned());
                if let Some(next) = reduce_project_diff_response(current.as_ref(), payload) {
                    state.project_diffs.update(|diffs| {
                        diffs.insert(key, next);
                    });
                }
            }
        }
        FrameKind::ProjectEvent => {
            if let Some(project_id) = resolve_project_id(&envelope.stream)
                && let Ok(payload) = envelope.parse_payload::<ProjectEventPayload>()
            {
                match payload {
                    ProjectEventPayload::ReviewListChanged { reviews } => {
                        state.review_summaries.update(|map| {
                            map.insert((host.clone(), project_id), reviews);
                        });
                    }
                    // Per-file version advances drive the desktop editor's
                    // in-place reload of open files; the mobile client doesn't
                    // track open-file versions for code-intel, so there is
                    // nothing to refresh here.
                    ProjectEventPayload::FilesChanged { .. } => {}
                }
            }
        }
        FrameKind::ReviewEvent => {
            if let Some(review_id) = resolve_review_id(&envelope.stream)
                && let Ok(payload) = envelope.parse_payload::<ReviewEventPayload>()
            {
                apply_review_event(state, host, review_id, payload);
            }
        }
        FrameKind::HostBrowseOpened => {
            if let Ok(payload) = envelope.parse_payload::<HostBrowseOpenedPayload>() {
                let key = (host.clone(), envelope.stream.clone());
                state.host_browses.update(|browses| {
                    let session = browses.entry(key).or_insert_with(|| HostBrowseSession {
                        local_host_id: host.clone(),
                        stream: envelope.stream.clone(),
                        opened: None,
                        entries_by_path: HashMap::new(),
                        latest_error: None,
                    });
                    session.opened = Some(payload);
                    session.latest_error = None;
                });
            }
        }
        FrameKind::HostBrowseEntries => {
            if let Ok(payload) = envelope.parse_payload::<HostBrowseEntriesPayload>() {
                let key = (host.clone(), envelope.stream.clone());
                state.host_browses.update(|browses| {
                    let session = browses.entry(key).or_insert_with(|| HostBrowseSession {
                        local_host_id: host.clone(),
                        stream: envelope.stream.clone(),
                        opened: None,
                        entries_by_path: HashMap::new(),
                        latest_error: None,
                    });
                    session
                        .entries_by_path
                        .insert(payload.path.clone(), payload);
                    session.latest_error = None;
                });
            }
        }
        FrameKind::HostBrowseError => {
            if let Ok(payload) = envelope.parse_payload::<HostBrowseErrorPayload>() {
                let key = (host.clone(), envelope.stream.clone());
                state.host_browses.update(|browses| {
                    let session = browses.entry(key).or_insert_with(|| HostBrowseSession {
                        local_host_id: host.clone(),
                        stream: envelope.stream.clone(),
                        opened: None,
                        entries_by_path: HashMap::new(),
                        latest_error: None,
                    });
                    session.latest_error = Some(payload);
                });
            }
        }
        FrameKind::CustomAgentNotify => {
            if let Ok(payload) = envelope.parse_payload::<CustomAgentNotifyPayload>() {
                state.custom_agents_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        CustomAgentNotifyPayload::Upsert { custom_agent } => {
                            inner.insert(custom_agent.id.clone(), custom_agent);
                        }
                        CustomAgentNotifyPayload::Delete { id } => {
                            inner.remove(&id);
                        }
                    }
                });
            }
        }
        FrameKind::McpServerNotify => {
            if let Ok(payload) = envelope.parse_payload::<McpServerNotifyPayload>() {
                state.mcp_servers_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        McpServerNotifyPayload::Upsert { mcp_server } => {
                            inner.insert(mcp_server.id.clone(), mcp_server);
                        }
                        McpServerNotifyPayload::Delete { id } => {
                            inner.remove(&id);
                        }
                    }
                });
            }
        }
        FrameKind::WorkflowNotify => {
            let _ = envelope.parse_payload::<protocol::WorkflowNotifyPayload>();
        }
        FrameKind::WorkflowRunNotify => {
            let _ = envelope.parse_payload::<protocol::WorkflowRunNotifyPayload>();
        }
        FrameKind::SteeringNotify => {
            if let Ok(payload) = envelope.parse_payload::<SteeringNotifyPayload>() {
                state.steering_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        SteeringNotifyPayload::Upsert { steering } => {
                            inner.insert(steering.id.clone(), steering);
                        }
                        SteeringNotifyPayload::Delete { id } => {
                            inner.remove(&id);
                        }
                    }
                });
            }
        }
        FrameKind::SkillNotify => {
            if let Ok(payload) = envelope.parse_payload::<SkillNotifyPayload>() {
                state.skills_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        SkillNotifyPayload::Upsert { skill } => {
                            inner.insert(skill.id.clone(), skill);
                        }
                        SkillNotifyPayload::Delete { id } => {
                            inner.remove(&id);
                        }
                    }
                });
            }
        }
        FrameKind::SwarmNotify => match envelope.parse_payload::<protocol::SwarmNotifyPayload>() {
            Ok(payload) => {
                let swarm = &payload.swarm;
                if swarm.threads.iter().any(|thread| thread.deleted) {
                    let key = (host.clone(), swarm.id.clone());
                    let hidden = |post: &protocol::SwarmPost| swarm.thread_deleted(&post.thread_id);
                    if state.swarm_posts.with_untracked(|m| {
                        m.get(&key).is_some_and(|posts| posts.values().any(hidden))
                    }) {
                        state.swarm_posts.update(|m| {
                            if let Some(posts) = m.get_mut(&key) {
                                posts.retain(|_, post| !hidden(post));
                            }
                        });
                    }
                    if state.swarm_board_pages.with_untracked(|m| {
                        m.get(&key).is_some_and(|pages| {
                            pages.iter().any(|page| page.posts.iter().any(hidden))
                        })
                    }) {
                        state.swarm_board_pages.update(|m| {
                            if let Some(pages) = m.get_mut(&key) {
                                for page in pages {
                                    page.posts.retain(|post| !hidden(post));
                                }
                            }
                        });
                    }
                    let stale = |(h, s, thread): &(
                        LocalHostId,
                        protocol::SwarmId,
                        protocol::SwarmThreadId,
                    )| {
                        h == host && s == &swarm.id && swarm.thread_deleted(thread)
                    };
                    if state
                        .swarm_thread_pages
                        .with_untracked(|m| m.keys().any(stale))
                    {
                        state
                            .swarm_thread_pages
                            .update(|m| m.retain(|key, _| !stale(key)));
                    }
                }
                state.swarms_by_host.update(|m| {
                    m.entry(host.clone())
                        .or_default()
                        .insert(payload.swarm.id.clone(), payload.swarm);
                });
            }
            Err(_) => invalid_swarm_payload(state, host),
        },
        FrameKind::SwarmDraftNotify => {
            match envelope.parse_payload::<protocol::SwarmDraftNotifyPayload>() {
                Ok(payload) => state.swarm_drafts_by_host.update(|m| {
                    let drafts = m.entry(host.clone()).or_default();
                    match payload {
                        protocol::SwarmDraftNotifyPayload::Upsert { draft } => {
                            drafts.insert(draft.id.clone(), *draft);
                        }
                        protocol::SwarmDraftNotifyPayload::Delete { draft_id } => {
                            drafts.remove(&draft_id);
                        }
                    }
                }),
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::SwarmPostNotify => {
            match envelope.parse_payload::<protocol::SwarmPostNotifyPayload>() {
                Ok(payload) => apply_swarm_post(state, host, payload.post),
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::SwarmImageNotify => {
            match envelope.parse_payload::<protocol::SwarmImageNotifyPayload>() {
                Ok(payload) => state.swarm_images.update(|images| {
                    images.insert(
                        (host.clone(), payload.swarm_id, payload.image_id),
                        payload.outcome,
                    );
                }),
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::SwarmBoardNotify => {
            match envelope.parse_payload::<protocol::SwarmBoardNotifyPayload>() {
                Ok(payload) => {
                    let page = payload.page;
                    for post in &page.posts {
                        apply_swarm_post(state, host, post.clone());
                    }
                    state.swarm_board_pages.update(|m| {
                        let pages = m.entry((host.clone(), page.swarm_id.clone())).or_default();
                        let retain_progress = pages.iter().any(|existing| {
                            existing.board == page.board
                                && existing.next_cursor.target == page.next_cursor.target
                                && (existing.next_cursor.position > page.next_cursor.position
                                    || (!existing.has_more && page.has_more))
                        });
                        if !retain_progress {
                            pages.retain(|existing| {
                                existing.board != page.board
                                    || existing.next_cursor.target != page.next_cursor.target
                            });
                            pages.push(page);
                        }
                    });
                }
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::SwarmThreadNotify => {
            match envelope.parse_payload::<protocol::SwarmThreadNotifyPayload>() {
                Ok(payload) => {
                    let page = payload.page;
                    apply_swarm_post(state, host, page.root.clone());
                    for post in &page.posts {
                        apply_swarm_post(state, host, post.clone());
                    }
                    state.swarm_thread_pages.update(|m| {
                        m.insert(
                            (host.clone(), page.swarm_id.clone(), page.thread_id.clone()),
                            page,
                        );
                    });
                }
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::SwarmErrorNotify => {
            match envelope.parse_payload::<protocol::SwarmErrorNotifyPayload>() {
                Ok(payload) => {
                    if payload.code != protocol::SwarmErrorCode::CommittedDurabilityUncertain {
                        state.swarm_composer_drafts.update(|drafts| {
                            for draft in drafts.iter_mut().filter(|draft| {
                                draft.host == *host
                                    && payload.swarm_id.as_ref() == Some(&draft.swarm_id)
                                    && payload.publication_id.is_some()
                                    && payload.publication_id == draft.publication_id
                            }) {
                                draft.pending = false;
                                draft.error = Some(payload.message.clone());
                            }
                        });
                    }
                    state.swarm_errors_by_host.update(|m| {
                        m.entry(host.clone()).or_default().push(payload);
                    });
                }
                Err(_) => invalid_swarm_payload(state, host),
            }
        }
        FrameKind::TeamNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamNotifyPayload>() {
                state.teams_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        TeamNotifyPayload::Upsert { team } => {
                            inner.insert(team.id.clone(), team);
                        }
                        TeamNotifyPayload::Delete { team } => {
                            inner.remove(&team.id);
                        }
                    }
                });
            }
        }
        FrameKind::TeamMemberNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamMemberNotifyPayload>() {
                state.team_members_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        TeamMemberNotifyPayload::Upsert { member } => {
                            inner.insert(member.id.clone(), member);
                        }
                        TeamMemberNotifyPayload::Delete { member } => {
                            inner.remove(&member.id);
                        }
                    }
                });
            }
        }
        FrameKind::TeamMemberBindingNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamMemberBindingNotifyPayload>() {
                state.team_bindings_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        TeamMemberBindingNotifyPayload::Upsert { binding } => {
                            inner.insert(binding.member_id.clone(), binding);
                        }
                        TeamMemberBindingNotifyPayload::Delete { binding } => {
                            inner.remove(&binding.member_id);
                        }
                    }
                });
            }
        }
        FrameKind::TeamCompactNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamCompactNotifyPayload>() {
                apply_team_compact_notify(state, host, payload);
            }
        }
        FrameKind::TeamContextCompactionNotify => {
            match envelope.parse_payload::<TeamContextCompactionNotifyPayload>() {
                Ok(payload) => apply_team_context_compaction_notify(state, host, payload),
                Err(error) => {
                    log::error!(
                        "failed to parse TeamContextCompactionNotify host={} stream={} seq={}: {}",
                        host,
                        envelope.stream,
                        envelope.seq,
                        error
                    );
                }
            }
        }
        FrameKind::TeamPresetCatalogNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamPresetCatalogNotifyPayload>() {
                state.team_preset_catalog_by_host.update(|map| {
                    map.insert(host.clone(), payload.catalog);
                });
            }
        }
        FrameKind::TeamDraftNotify => {
            if let Ok(payload) = envelope.parse_payload::<TeamDraftNotifyPayload>() {
                state.team_drafts_by_host.update(|outer| {
                    let inner = outer.entry(host.clone()).or_default();
                    match payload {
                        TeamDraftNotifyPayload::Upsert { draft } => {
                            inner.insert(draft.id.clone(), draft);
                        }
                        TeamDraftNotifyPayload::Delete { draft_id } => {
                            inner.remove(&draft_id);
                        }
                    }
                });
            }
        }
        FrameKind::TeamMemberShuffleSuggestionNotify => {
            if let Ok(payload) =
                envelope.parse_payload::<TeamMemberShuffleSuggestionNotifyPayload>()
            {
                state.team_shuffle_suggestions_by_host.update(|outer| {
                    outer
                        .entry(host.clone())
                        .or_default()
                        .insert(payload.team_id, payload.suggestion);
                });
            }
        }
        FrameKind::AgentCompactNotify => {
            if let Ok(payload) = envelope.parse_payload::<AgentCompactNotifyPayload>() {
                apply_agent_compact_notify(state, host, payload);
            }
        }
        FrameKind::AgentActivityChanged => {
            match envelope.parse_payload::<AgentActivityChangedPayload>() {
                Ok(payload) => match resolve_agent_ref(state, host, &envelope.stream) {
                    Some(agent_ref) if !agent_is_fatal(state, &agent_ref) => {
                        set_agent_activity(state, agent_ref, payload.activity);
                    }
                    Some(_) => {}
                    None => log::warn!(
                        "AgentActivityChanged for unknown stream host={} stream={}",
                        host,
                        envelope.stream
                    ),
                },
                Err(error) => log::error!(
                    "failed to parse AgentActivityChanged host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        FrameKind::AgentActivityStats => {
            match envelope.parse_payload::<AgentActivityStatsPayload>() {
                Ok(payload) => {
                    apply_agent_activity_stats(state, host, &envelope.stream, payload);
                }
                Err(error) => log::error!(
                    "failed to parse AgentActivityStats host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                ),
            }
        }
        // Desktop-only surfaces (the Files-explorer code-intel footer and
        // launch-profile menus). Mobile has no UI for these, so parse to
        // validate the wire shape and intentionally drop them — quietly,
        // without the "unhandled frame kind" warning below.
        FrameKind::CodeIntelOverview => {
            if let Err(error) = envelope.parse_payload::<CodeIntelOverviewPayload>() {
                log::error!(
                    "failed to parse CodeIntelOverview host={} stream={} seq={}: {}",
                    host,
                    envelope.stream,
                    envelope.seq,
                    error
                );
            }
        }
        FrameKind::LaunchProfileCatalogNotify => {
            match envelope.parse_payload::<LaunchProfileCatalogPayload>() {
                Ok(payload) => state.launch_profile_catalog_by_host.update(|catalogs| {
                    catalogs.insert(host.clone(), payload.catalog);
                }),
                Err(error) => {
                    log::error!(
                        "failed to parse LaunchProfileCatalogNotify host={} stream={} seq={}: {}",
                        host,
                        envelope.stream,
                        envelope.seq,
                        error
                    );
                }
            }
        }
        FrameKind::AgentRestorationStatus => {
            match envelope.parse_payload::<protocol::AgentRestorationStatusPayload>() {
                Ok(payload) => set_agent_restoration_failures(state, host, payload.failures),
                Err(error) => {
                    let message = format!(
                        "failed to parse AgentRestorationStatus host={} stream={} seq={}: {}",
                        host, envelope.stream, envelope.seq, error
                    );
                    log::error!("{message}");
                    report_protocol_error(
                        state,
                        host,
                        bridge::ConnectionInvalidation::ProtocolViolation { message },
                    );
                }
            }
        }
        _ => {
            log::warn!("unhandled frame kind: {}", envelope.kind);
        }
    }
}

fn unix_time_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    return js_sys::Date::now().max(0.0) as u64;

    #[cfg(not(target_arch = "wasm32"))]
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Surface a sequence/protocol violation **and terminate the connection**.
///
/// Dropping the offending frame and returning is what wedged the stream: the
/// frontend's expected sequence number is not advanced, so every later frame on
/// that stream mismatches too, and the stream is dead forever while the UI keeps
/// waiting. The server's own validator terminates the connection on a violation;
/// this makes the client agree. A terminated connection reconnects on the
/// existing backoff and rebootstraps from authoritative state, which is
/// recoverable — a silently wedged stream is not.
fn apply_swarm_post(state: &AppState, host: &LocalHostId, post: protocol::SwarmPost) {
    if post.author == protocol::SwarmAuthor::Human {
        accept_swarm_publication(state, host, &post.swarm_id, &post.publication_id);
    }
    state.swarm_posts.update(|m| {
        m.entry((host.clone(), post.swarm_id.clone()))
            .or_default()
            .insert(post.id.clone(), post);
    });
}

/// The host recorded this human publication as a post, so its draft is done
/// and earlier failures for it are stale.
fn accept_swarm_publication(
    state: &AppState,
    host: &LocalHostId,
    swarm_id: &protocol::SwarmId,
    publication_id: &protocol::SwarmPublicationId,
) {
    state.swarm_composer_drafts.update(|drafts| {
        for draft in drafts.iter_mut().filter(|draft| {
            draft.host == *host
                && draft.swarm_id == *swarm_id
                && draft.publication_id.as_ref() == Some(publication_id)
        }) {
            draft.text.clear();
            draft.mentions.clear();
            draft.pending = false;
            draft.publication_id = None;
            draft.publication = None;
            draft.error = None;
        }
    });
    state.swarm_errors_by_host.update(|m| {
        if let Some(errors) = m.get_mut(host) {
            errors.retain(|e| {
                e.code == protocol::SwarmErrorCode::CommittedDurabilityUncertain
                    || e.swarm_id.as_ref() != Some(swarm_id)
                    || e.publication_id.as_ref() != Some(publication_id)
            });
        }
    });
}

fn invalid_swarm_payload(state: &AppState, host: &LocalHostId) {
    report_protocol_error(
        state,
        host,
        bridge::ConnectionInvalidation::ProtocolViolation {
            message: "Invalid swarm event payload".into(),
        },
    );
}

fn report_protocol_error(
    state: &AppState,
    host: &LocalHostId,
    invalidation: bridge::ConnectionInvalidation,
) {
    state.host_releases.update(|m| {
        m.remove(host);
    });
    let message = invalidation.to_string();
    state.connection_statuses.update(|map| {
        map.insert(host.clone(), ConnectionStatus::Error(message.clone()));
    });
    // Report the violation back to the host so the server logs it, before the
    // connection goes away. The frame that triggered this already parsed
    // cleanly, so there is no raw offending line to forward — the structured
    // message carries the detail. Sent on the host stream via the shared
    // outbound seq counter, so it cannot itself re-enter inbound validation and
    // loop. Best-effort: the invalidation below may tear the connection down
    // before it is written, and the server validates independently anyway.
    emit_client_protocol_error(state, host, message.clone());
    if let Err(error) = bridge::invalidate_host_connection(host, invalidation) {
        // Already gone — the outcome we wanted. Nothing to escalate.
        log::warn!("connection already unavailable while invalidating host={host}: {error}");
    }
    state.mobile_shell_error.set(Some(MobileShellError {
        code: MobileAccessErrorCode::TransportFailed,
        message,
    }));
}

fn clear_session_list_loading(state: &AppState, host: &LocalHostId) {
    state.session_lists_by_host.update(|map| {
        if let Some(list) = map.get_mut(host) {
            list.loading_more = false;
        }
    });
}

/// Emits a `ClientError { code: ProtocolValidation }` frame to the host on its
/// stream so seq/protocol-validation failures are visible server-side. Reuses
/// `send_frame` (and thus the existing per-(host, stream) outgoing seq
/// counter); no parallel send path. If no host stream is allocated yet, or the
/// send fails, the error is logged locally and not retried.
fn emit_client_protocol_error(state: &AppState, host: &LocalHostId, message: String) {
    let Some(stream) = state.host_stream_untracked(host) else {
        log::error!("cannot report client protocol error to {host}: no host stream allocated yet");
        return;
    };
    let host = host.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let payload = protocol::ClientErrorPayload {
            code: ClientErrorCode::ProtocolValidation,
            message,
            raw_context: None,
        };
        if let Err(error) =
            crate::send::send_frame(&host, stream, FrameKind::ClientError, &payload).await
        {
            log::error!("failed to report client protocol error to {host}: {error}");
        }
    });
}

fn has_compaction_in_progress_for_host(state: &AppState, host: &LocalHostId) -> bool {
    state.agent_compactions.with_untracked(|map| {
        map.iter().any(|(agent_ref, payload)| {
            agent_ref.local_host_id == *host && payload.status == AgentCompactStatus::Started
        })
    })
}

/// Idempotent terminal settlement for an agent that died with
/// `AgentError { fatal: true }`.
///
/// A fatal error *is* the terminal event (dev-docs/03-agents.md "Termination"):
/// the stream is dead, so the `TypingStatusChanged(false)` and
/// `OperationCancelled` that normally close a turn can never arrive. Without
/// this, the streaming bubble, the "Responding" header, and the Stop control
/// all stay live forever on an agent that cannot answer them.
///
/// Scoped to exactly one `AgentRef`, so a same-named agent on another host is
/// untouched. Retained server-owned state (`agent_message_queue`,
/// `task_lists`, session history) is deliberately *not* dropped — the client
/// does not own it. Its non-viable action surfaces are gated in the
/// components instead.
fn settle_fatal_agent_ui(state: &AppState, agent_ref: &AgentRef) {
    state.streaming_text.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_turn_active.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_awaiting_user.update(|m| {
        m.remove(agent_ref);
    });
    state.pending_user_questions.update(|m| {
        m.remove(agent_ref);
    });
    state.pending_permission_requests.update(|m| {
        m.remove(agent_ref);
    });
    // Cancelled/Retry cards claim live activity ("Retrying in 800ms…") that a
    // dead agent can never follow through on. Terminated supersedes them.
    state.transient_events.update(|m| {
        m.remove(agent_ref);
    });
}

/// True when the exact `(host, agent_id)` registry row is marked fatal.
fn agent_is_fatal(state: &AppState, agent_ref: &AgentRef) -> bool {
    state.agents.with_untracked(|agents| {
        agents.iter().any(|a| {
            a.local_host_id == agent_ref.local_host_id
                && a.agent_id == agent_ref.agent_id
                && a.fatal_error.is_some()
        })
    })
}

/// The single reducer for `AgentErrorPayload`, shared by the live frame and
/// bootstrap replay so the two cannot drift.
///
/// Fatal-only: a non-fatal error appends its Error row and changes nothing
/// else. That boundary is load-bearing — the recoverable strict-identity
/// fallback reports `fatal: false` and must stay Idle and reusable.
///
/// `agent_ref` is passed in rather than derived from `payload.agent_id`: the
/// bootstrap replay is already scoped to one agent and must stay on it, so a
/// payload naming some other agent cannot retarget the snapshot.
fn apply_agent_error(state: &AppState, agent_ref: &AgentRef, payload: &AgentErrorPayload) {
    if payload.fatal {
        state.goal_capabilities.update(|caps| {
            caps.remove(agent_ref);
        });
        state.agents.update(|agents| {
            if let Some(agent) = agents.iter_mut().find(|a| {
                a.local_host_id == agent_ref.local_host_id && a.agent_id == agent_ref.agent_id
            }) {
                agent.fatal_error = Some(payload.message.clone());
            }
        });
        settle_fatal_agent_ui(state, agent_ref);
    }
    let entry = ChatMessageEntry::new(protocol::ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        // `unix_time_ms`, not `js_sys::Date::now`: this reducer is now
        // reached by native tests, and a wasm-bindgen import aborts the
        // process off-wasm with "cannot call wasm-bindgen imported
        // functions on non-wasm targets". The helper is the file's existing
        // cfg-aware clock and returns the same wall-clock milliseconds on
        // wasm, so production timestamps are unchanged.
        timestamp: unix_time_ms(),
        sender: protocol::MessageSender::Error,
        content: payload.message.clone(),
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    });
    state.chat_messages.update(|map| {
        map.entry(agent_ref.clone()).or_default().push(entry);
    });
}

fn drop_agent_state(state: &AppState, agent_ref: &AgentRef) {
    state.tool_progress.update(|map| {
        map.remove(agent_ref);
    });
    state.completed_tool_calls.update(|map| {
        map.remove(agent_ref);
    });
    state.pending_user_questions.update(|map| {
        map.remove(agent_ref);
    });
    state.pending_permission_requests.update(|map| {
        map.remove(agent_ref);
    });
    state.completed_tool_results.update(|map| {
        map.retain(|(owner, _), _| owner != agent_ref);
    });
    state.clear_agent_question_drafts(agent_ref);
    state.agent_load_requests.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_loaded.update(|m| {
        m.remove(agent_ref);
    });
    state.chat_messages.update(|m| {
        m.remove(agent_ref);
    });
    state.chat_message_index.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_handoffs.update(|m| {
        m.remove(agent_ref);
    });
    state.restart_notices.update(|m| {
        m.remove(agent_ref);
    });
    state.compaction_markers.update(|m| {
        m.remove(agent_ref);
    });
    state.compaction_marker_ids.update(|m| {
        m.remove(agent_ref);
    });
    state.forget_session_history(agent_ref);
    state.agents_with_background_work.update(|agents| {
        agents.remove(agent_ref);
    });
    state.streaming_text.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_turn_active.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_awaiting_user.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_activity_stats.update(|m| {
        m.remove(agent_ref);
    });
    state.transient_events.update(|m| {
        m.remove(agent_ref);
    });
    state.task_lists.update(|m| {
        m.remove(agent_ref);
    });
    state.native_goals.update(|m| {
        m.remove(agent_ref);
    });
    state.goal_capabilities.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_message_queue.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_session_settings.update(|m| {
        m.remove(agent_ref);
    });
    state.agent_session_schemas.update(|m| {
        m.remove(agent_ref);
    });
    state.context_compaction_operations.update(|m| {
        m.remove(agent_ref);
    });
    state.context_compaction_capabilities.update(|m| {
        m.remove(agent_ref);
    });
    state.forget_terminal_context_compaction_operations(agent_ref);
    state.agent_compactions.update(|m| {
        let keep_completed = m.get(agent_ref).is_some_and(|payload| {
            payload.status == AgentCompactStatus::Completed && payload.new_agent_id.is_some()
        });
        if !keep_completed {
            m.remove(agent_ref);
        }
    });
}

fn apply_agent_compact_notify(
    state: &AppState,
    host: &LocalHostId,
    payload: AgentCompactNotifyPayload,
) {
    let old_ref = AgentRef {
        local_host_id: host.clone(),
        agent_id: payload.old_agent_id.clone(),
    };
    match payload.status {
        AgentCompactStatus::Started | AgentCompactStatus::Failed => {
            state.agent_compactions.update(|map| {
                map.insert(old_ref, payload);
            });
        }
        AgentCompactStatus::Completed => {
            state.agent_compactions.update(|map| {
                map.insert(old_ref, payload);
            });
        }
    }
}

fn apply_team_compact_notify(
    state: &AppState,
    host: &LocalHostId,
    payload: TeamCompactNotifyPayload,
) {
    for result in payload.results.iter().cloned() {
        apply_agent_compact_notify(state, host, result);
    }
    let team_id = payload.team_id.clone();
    match payload.status {
        TeamCompactStatus::Started | TeamCompactStatus::Completed | TeamCompactStatus::Failed => {
            state.team_compactions_by_host.update(|outer| {
                outer
                    .entry(host.clone())
                    .or_default()
                    .insert(team_id, payload);
            });
        }
    }
}

fn apply_review_event(
    state: &AppState,
    host: &LocalHostId,
    review_id: ReviewId,
    event: ReviewEventPayload,
) {
    let key = ReviewRef {
        local_host_id: host.clone(),
        review_id: review_id.clone(),
    };
    match event {
        ReviewEventPayload::Plan { .. } | ReviewEventPayload::InlineGuidance { .. } => {}
        ReviewEventPayload::Snapshot { review } => {
            state.review_errors.update(|errors| {
                errors.remove(&key);
            });
            state.reviews.update(|reviews| {
                reviews.insert(key, review);
            });
        }
        ReviewEventPayload::CommentUpsert { comment } => {
            state.reviews.update(|reviews| {
                if let Some(review) = reviews.get_mut(&key) {
                    if let Some(existing) = review
                        .comments
                        .iter_mut()
                        .find(|existing| existing.id == comment.id)
                    {
                        *existing = comment;
                    } else {
                        review.comments.push(comment);
                    }
                    review.updated_at_ms = js_sys::Date::now() as u64;
                }
            });
        }
        ReviewEventPayload::CommentDelete { comment_id } => {
            state.reviews.update(|reviews| {
                if let Some(review) = reviews.get_mut(&key) {
                    review.comments.retain(|comment| comment.id != comment_id);
                    review.updated_at_ms = js_sys::Date::now() as u64;
                }
            });
        }
        ReviewEventPayload::SuggestionUpsert { suggestion } => {
            state.reviews.update(|reviews| {
                if let Some(review) = reviews.get_mut(&key) {
                    if let Some(existing) = review
                        .suggestions
                        .iter_mut()
                        .find(|existing| existing.id == suggestion.id)
                    {
                        *existing = suggestion;
                    } else {
                        review.suggestions.push(suggestion);
                    }
                    review.updated_at_ms = js_sys::Date::now() as u64;
                }
            });
        }
        ReviewEventPayload::AiReviewerChanged { state: reviewer } => {
            state.reviews.update(|reviews| {
                if let Some(review) = reviews.get_mut(&key) {
                    review.ai_reviewer = reviewer;
                    review.updated_at_ms = js_sys::Date::now() as u64;
                }
            });
        }
        ReviewEventPayload::StatusChanged { status } => {
            state.reviews.update(|reviews| {
                if let Some(review) = reviews.get_mut(&key) {
                    review.status = status;
                    review.updated_at_ms = js_sys::Date::now() as u64;
                }
            });
        }
        ReviewEventPayload::Cleared { review } => {
            // Server cleared the review (after Submit, explicit ClearComments,
            // or a clean working tree). Replace the local projection with the
            // included review and drop any in-flight error gate for this id.
            state.review_errors.update(|errors| {
                errors.remove(&key);
            });
            state.reviews.update(|reviews| {
                reviews.insert(key, review);
            });
        }
        ReviewEventPayload::Error { error } => {
            state.review_errors.update(|errors| {
                errors.insert(key, error);
            });
        }
    }
}

fn resolve_project_id(stream: &StreamPath) -> Option<ProjectId> {
    let suffix = stream.0.strip_prefix("/project/")?;
    if suffix.is_empty() {
        return None;
    }
    Some(ProjectId(suffix.to_string()))
}

/// Store the server's activity stats for the agent the payload names. The
/// frame travels on that agent's own stream, so a payload naming a different
/// agent is a server bug: log it and keep the previous figure rather than
/// attribute one agent's context to another.
fn apply_agent_activity_stats(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: AgentActivityStatsPayload,
) {
    let agent_ref = AgentRef {
        local_host_id: host.clone(),
        agent_id: payload.agent_id,
    };
    if let Some(stream_agent) = resolve_agent_ref(state, host, stream)
        && stream_agent != agent_ref
    {
        log::error!(
            "agent_activity_stats agent mismatch host={} stream={} expected={} got={}",
            host,
            stream,
            stream_agent.agent_id,
            agent_ref.agent_id
        );
        return;
    }
    state.agent_activity_stats.update(|stats| {
        stats.insert(agent_ref, payload.stats);
    });
}

fn resolve_review_id(stream: &StreamPath) -> Option<ReviewId> {
    let suffix = stream.0.strip_prefix("/review/")?;
    if suffix.is_empty() {
        return None;
    }
    Some(ReviewId(suffix.to_string()))
}

fn resolve_agent_ref(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
) -> Option<AgentRef> {
    state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|agent| agent.local_host_id == *host && agent.instance_stream == *stream)
            .map(|agent| agent.agent_ref())
    })
}

fn resolve_agent_id(state: &AppState, host: &LocalHostId, stream: &StreamPath) -> Option<AgentId> {
    resolve_agent_ref(state, host, stream).map(|r| r.agent_id)
}

fn clear_session_history_loading_on_error(
    state: &AppState,
    host: &LocalHostId,
    payload: &CommandErrorPayload,
) {
    if !matches!(payload.request_kind, FrameKind::FetchSessionHistory) {
        return;
    }
    let Some(agent_ref) = resolve_agent_ref(state, host, &payload.stream) else {
        log::warn!(
            "fetch_session_history error on unknown stream host={} stream={}",
            host,
            payload.stream
        );
        return;
    };
    state.session_history.update(|map| {
        if let Some(history) = map.get_mut(&agent_ref) {
            history.pending_request = None;
        }
    });
}

/// Handle a `CommandError` whose `request_kind` is `LoadAgent`. The mobile chat
/// shows a spinner while the load is latched and no snapshot has arrived; a
/// failed load would otherwise spin forever, because `agent_loaded` is only ever
/// written by a *successful* `AgentBootstrap`.
///
/// This records a typed load error, which is the spinner's terminal state, and
/// pushes a visible error row into the transcript so the failure is legible in
/// the conversation itself.
///
/// Deliberately keep the `agent_load_requests` latch set (and leave
/// `agent_loaded` unset, since no snapshot arrived). `ChatView`'s auto-load
/// effect re-sends `LoadAgent` whenever the active agent is *absent* from
/// `agent_load_requests`. That effect re-runs on `active_agent`/`agents`
/// changes, so clearing the latch here would let the next run re-send:
/// `LoadAgent` -> conflict -> another error row, with the latch cleared each
/// time. The retained latch is the thing that stops the retry whenever the
/// effect runs. Recovery is a deliberate reconnect, which clears both the latch
/// and the error and re-loads on a fresh instance stream.
fn surface_load_agent_error(state: &AppState, host: &LocalHostId, payload: &CommandErrorPayload) {
    let message = format!("Failed to load conversation: {}", payload.message);
    let Some(agent_ref) = resolve_agent_ref(state, host, &payload.stream) else {
        log::warn!(
            "load_agent error on unknown stream host={} stream={}",
            host,
            payload.stream
        );
        // The stream maps to no agent we know, so the error cannot be attributed
        // to one — and guessing which chat it belongs to is exactly the
        // inference this client does not do. Surface it at the host level so it
        // is still visible. The spinner is not stranded by this: `ChatView` will
        // not spin for an agent that is absent from `state.agents`, which is the
        // only way this branch is reachable for an agent the user has open.
        state.command_errors_by_host.update(|map| {
            map.insert(host.clone(), message);
        });
        return;
    };
    state.agent_load_errors.update(|map| {
        map.insert(agent_ref.clone(), message.clone());
    });
    let entry = ChatMessageEntry::new(protocol::ChatMessage {
        inline_images: Vec::new(),
        origin: None,
        message_id: None,
        timestamp: js_sys::Date::now() as u64,
        sender: protocol::MessageSender::Error,
        content: message,
        reasoning: None,
        tool_calls: Vec::new(),
        model_info: None,
        token_usage: None,
        context_breakdown: None,
        images: None,
    });
    state.push_chat_message_entry(&agent_ref, entry);
}

fn clear_session_history_loading_for_host(state: &AppState, host: &LocalHostId) {
    state.session_history.update(|map| {
        for (agent_ref, history) in map.iter_mut() {
            if agent_ref.local_host_id == *host {
                history.pending_request = None;
            }
        }
    });
}

fn apply_context_compaction_notify(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: ContextCompactionNotifyPayload,
) {
    let Some(agent_ref) = resolve_agent_ref(state, host, stream) else {
        log::warn!(
            "ContextCompactionNotify referenced unknown agent host={} stream={} agent_id={}",
            host,
            stream,
            payload.agent_id
        );
        return;
    };
    if agent_ref.agent_id != payload.agent_id {
        log::error!(
            "ContextCompactionNotify agent mismatch host={} stream={} expected={} got={}",
            host,
            stream,
            agent_ref.agent_id,
            payload.agent_id
        );
        return;
    }
    if !context_compaction_session_matches(
        state,
        &agent_ref,
        &payload.logical_session_id,
        "ContextCompactionNotify",
    ) {
        return;
    }
    reduce_context_compaction_notify(state, agent_ref, payload);
}

fn apply_context_compaction_capability(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: ContextCompactionCapabilityPayload,
) {
    let Some(agent_ref) = resolve_agent_ref(state, host, stream) else {
        log::warn!(
            "ContextCompactionCapability referenced unknown agent host={} stream={} agent_id={}",
            host,
            stream,
            payload.agent_id
        );
        return;
    };
    if agent_ref.agent_id != payload.agent_id {
        log::error!(
            "ContextCompactionCapability agent mismatch host={} stream={} expected={} got={}",
            host,
            stream,
            agent_ref.agent_id,
            payload.agent_id
        );
        return;
    }
    if !context_compaction_session_matches(
        state,
        &agent_ref,
        &payload.logical_session_id,
        "ContextCompactionCapability",
    ) {
        return;
    }
    state
        .context_compaction_capabilities
        .update(|capabilities| {
            capabilities.insert(agent_ref, payload);
        });
}

fn context_compaction_session_matches(
    state: &AppState,
    agent_ref: &AgentRef,
    logical_session_id: &protocol::SessionId,
    frame: &str,
) -> bool {
    let mut matches = true;
    state.agents.update(|agents| {
        let Some(agent) = agents.iter_mut().find(|agent| {
            agent.local_host_id == agent_ref.local_host_id && agent.agent_id == agent_ref.agent_id
        }) else {
            matches = false;
            return;
        };
        match agent.session_id.as_ref() {
            Some(bound_session) if bound_session != logical_session_id => {
                log::warn!(
                    "{} for agent {} names a different session than the mobile agent; dropping",
                    frame,
                    agent_ref.agent_id,
                );
                matches = false;
            }
            Some(_) => {}
            None => {
                agent.session_id = Some(logical_session_id.clone());
            }
        }
    });
    matches
}

fn apply_agent_start(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: AgentStartPayload,
) {
    log::info!(
        "mobile_apply_agent_start host={} agent_id={} stream={}",
        host,
        payload.agent_id,
        stream
    );
    state.agents.update(|agents| {
        let Some(agent) = agents
            .iter_mut()
            .find(|agent| agent.local_host_id == *host && agent.agent_id == payload.agent_id)
        else {
            log::warn!(
                "ignoring AgentStart for unknown agent host={} agent_id={} stream={}",
                host,
                payload.agent_id,
                stream
            );
            return;
        };
        if let (Some(bound_session), Some(announced_session)) =
            (agent.session_id.as_ref(), payload.session_id.as_ref())
            && bound_session != announced_session
        {
            log::error!(
                "ignoring AgentStart with conflicting logical session host={} agent_id={} stream={}",
                host,
                payload.agent_id,
                stream,
            );
            return;
        }
        agent.started = true;
        if let Some(session_id) = payload.session_id {
            agent.session_id = Some(session_id);
        }
    });
}

fn reduce_context_compaction_notify(
    state: &AppState,
    agent_ref: AgentRef,
    payload: ContextCompactionNotifyPayload,
) {
    if payload.status.is_terminal() {
        state.remember_terminal_context_compaction_operation(
            &agent_ref,
            payload.logical_session_id.clone(),
            payload.operation_id.clone(),
        );
    } else if state.context_compaction_operation_is_terminal(
        &agent_ref,
        &payload.logical_session_id,
        &payload.operation_id,
    ) {
        log::debug!(
            "ignoring delayed context compaction progress host={} agent_id={}",
            agent_ref.local_host_id,
            agent_ref.agent_id,
        );
        return;
    }

    state.context_compaction_operations.update(|operations| {
        if payload.status.is_terminal() {
            let is_current_operation = operations.get(&agent_ref).is_some_and(|current| {
                current.logical_session_id == payload.logical_session_id
                    && current.operation_id == payload.operation_id
            });
            if is_current_operation {
                operations.remove(&agent_ref);
            }
        } else {
            operations.insert(agent_ref, payload);
        }
    });
}

fn apply_team_context_compaction_notify(
    state: &AppState,
    host: &LocalHostId,
    payload: TeamContextCompactionNotifyPayload,
) {
    for member in payload.members {
        let Some((agent_ref, backend_kind)) = state.agents.with_untracked(|agents| {
            agents
                .iter()
                .find(|agent| agent.local_host_id == *host && agent.agent_id == member.agent_id)
                .map(|agent| (agent.agent_ref(), agent.backend_kind))
        }) else {
            log::warn!(
                "TeamContextCompactionNotify referenced unknown member host={} agent_id={}",
                host,
                member.agent_id,
            );
            continue;
        };
        if !context_compaction_session_matches(
            state,
            &agent_ref,
            &member.logical_session_id,
            "TeamContextCompactionNotify",
        ) {
            continue;
        }
        reduce_context_compaction_notify(
            state,
            agent_ref,
            ContextCompactionNotifyPayload {
                operation_id: member.operation_id,
                agent_id: member.agent_id,
                logical_session_id: member.logical_session_id,
                backend_kind,
                trigger: protocol::CompactionTrigger::TeamRequested,
                method: member.method,
                status: member.status,
                provider_version: None,
                metrics: Default::default(),
                message: member.message,
            },
        );
    }
}

fn dispatch_chat_event(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    envelope: &Envelope,
) {
    let Some(agent_id) = resolve_agent_id(state, host, stream) else {
        let known_streams = state.agents.with_untracked(|agents| {
            agents
                .iter()
                .filter(|agent| agent.local_host_id == *host)
                .map(|agent| agent.instance_stream.0.clone())
                .collect::<Vec<_>>()
        });
        log::error!(
            "chat_event on unknown stream host={} stream={} known_streams={:?}",
            host,
            stream,
            known_streams
        );
        return;
    };
    let agent_ref = AgentRef {
        local_host_id: host.clone(),
        agent_id,
    };

    let event = match envelope.parse_payload::<ChatEvent>() {
        Ok(event) => event,
        Err(error) => {
            log::error!(
                "failed to parse chat_event payload host={} stream={} seq={}: {}",
                host,
                stream,
                envelope.seq,
                error
            );
            return;
        }
    };
    log::info!(
        "mobile_apply_chat_event host={} agent_id={} stream={} event={}",
        host,
        agent_ref.agent_id,
        stream,
        chat_event_label(&event)
    );

    apply_chat_event(state, &agent_ref, event);
}

/// Apply an already-parsed `ChatEvent` for a known `agent_ref`.
///
/// Split out from `dispatch_chat_event` so an `AgentBootstrap` (or any
/// future code path that already holds a parsed event) can replay inner
/// events through the same reducer without re-encoding them through an
/// `Envelope`.
pub fn apply_chat_event(state: &AppState, agent_ref: &AgentRef, event: ChatEvent) {
    let agent_ref = agent_ref.clone();
    match event {
        ChatEvent::TypingStatusChanged(typing) => {
            if typing {
                state.transient_events.update(|events| {
                    events.remove(&agent_ref);
                });
            }
            state.agent_turn_active.update(|map| {
                if typing {
                    map.insert(agent_ref.clone(), true);
                } else {
                    map.remove(&agent_ref);
                }
            });
        }
        ChatEvent::MessageAdded(message) => {
            state.push_chat_message_entry(&agent_ref, ChatMessageEntry::new(message));
        }
        ChatEvent::MessageMetadataUpdated(data) => {
            log::trace!(
                "dispatch chat_event host={} agent_id={} type=message_metadata_updated message_id={}",
                agent_ref.local_host_id,
                agent_ref.agent_id,
                data.message_id
            );
            state.apply_chat_message_metadata(&agent_ref, data);
        }
        ChatEvent::StreamStart(data) => {
            state.transient_events.update(|events| {
                events.remove(&agent_ref);
            });
            state.streaming_text.update(|map| {
                map.insert(
                    agent_ref.clone(),
                    StreamingState {
                        row_id: crate::state::ChatRowId::next(),
                        agent_name: data.agent,
                        model: data.model,
                        text: leptos::prelude::ArcRwSignal::new(String::new()),
                        reasoning: leptos::prelude::ArcRwSignal::new(String::new()),
                        tool_requests: leptos::prelude::ArcRwSignal::new(Vec::new()),
                    },
                );
            });
        }
        ChatEvent::StreamDelta(data) => {
            if let Some(streaming) = state
                .streaming_text
                .with_untracked(|map| map.get(&agent_ref).cloned())
            {
                streaming.text.update(|text| text.push_str(&data.text));
            }
        }
        ChatEvent::StreamReasoningDelta(data) => {
            if let Some(streaming) = state
                .streaming_text
                .with_untracked(|map| map.get(&agent_ref).cloned())
            {
                streaming
                    .reasoning
                    .update(|reasoning| reasoning.push_str(&data.text));
            }
        }
        ChatEvent::StreamEnd(data) => {
            let streaming = state
                .streaming_text
                .with_untracked(|map| map.get(&agent_ref).cloned());
            let mut entry = ChatMessageEntry::new(data.message);
            if let Some(streaming) = streaming {
                entry.row_id = streaming.row_id;
                entry.tool_requests = streaming.tool_requests;
            }
            state.streaming_text.update(|map| {
                map.remove(&agent_ref);
            });
            state.push_chat_message_entry(&agent_ref, entry);
        }
        ChatEvent::ToolRequest(request) => {
            let tool_call_id = request.tool_call_id.clone();
            let tool_name = state
                .chat_messages
                .with_untracked(|messages| {
                    messages
                        .get(&agent_ref)
                        .and_then(|messages| messages.last())
                        .and_then(|entry| mobile_message_tool_name(&entry.message, &tool_call_id))
                })
                .unwrap_or_else(|| mobile_fallback_tool_name(&request));
            if matches!(
                request.tool_type,
                protocol::ToolRequestType::AskUserQuestion { .. }
            ) {
                state.pending_user_questions.update(|map| {
                    let entries = map.entry(agent_ref.clone()).or_default();
                    if let Some(existing) = entries
                        .iter_mut()
                        .find(|entry| entry.tool_call_id == tool_call_id)
                    {
                        *existing = request.clone();
                    } else {
                        entries.push(request.clone());
                    }
                });
            }
            let tool_entry = ToolRequestEntry {
                tool_name,
                request,
                result: None,
            };
            let streaming = state
                .streaming_text
                .with_untracked(|map| map.get(&agent_ref).cloned());
            if let Some(streaming) = streaming {
                streaming
                    .tool_requests
                    .update(|tools| tools.push(tool_entry));
                return;
            }
            let last_tools = state.chat_messages.with_untracked(|messages| {
                messages
                    .get(&agent_ref)
                    .and_then(|messages| messages.last())
                    .map(|last| last.tool_requests.clone())
            });
            if let Some(last_tools) = last_tools {
                last_tools.update(|tools| tools.push(tool_entry));
            }
        }
        ChatEvent::ToolProgress(progress) => {
            let completed = state.completed_tool_calls.with_untracked(|map| {
                map.get(&agent_ref)
                    .is_some_and(|calls| calls.contains(&progress.tool_call_id))
            });
            if !completed {
                state.tool_progress.update(|map| {
                    map.entry(agent_ref)
                        .or_default()
                        .insert(progress.tool_call_id.clone(), progress);
                });
            }
        }
        ChatEvent::ToolExecutionCompleted(data) => {
            let call_id = data.tool_call_id.clone();
            state.pending_user_questions.update(|map| {
                if let Some(entries) = map.get_mut(&agent_ref) {
                    entries.retain(|entry| entry.tool_call_id != call_id);
                    if entries.is_empty() {
                        map.remove(&agent_ref);
                    }
                }
            });
            state.completed_tool_results.update(|map| {
                map.insert((agent_ref.clone(), call_id.clone()), data.clone());
            });
            state.completed_tool_calls.update(|map| {
                map.entry(agent_ref.clone())
                    .or_default()
                    .insert(call_id.clone());
            });
            state.tool_progress.update(|map| {
                if let Some(progress) = map.get_mut(&agent_ref) {
                    progress.remove(&call_id);
                }
            });
            let streaming = state
                .streaming_text
                .with_untracked(|map| map.get(&agent_ref).cloned());
            if let Some(streaming) = streaming {
                let mut matched = false;
                streaming.tool_requests.update(|tools| {
                    if let Some(tool) = tools
                        .iter_mut()
                        .find(|tool| tool.request.tool_call_id == call_id)
                    {
                        tool.result = Some(data.clone());
                        matched = true;
                    }
                });
                if matched {
                    return;
                }
            }
            let owning_tools = state.chat_messages.with_untracked(|messages| {
                messages.get(&agent_ref)?.iter().rev().find_map(|message| {
                    message
                        .tool_requests
                        .with_untracked(|tools| {
                            tools
                                .iter()
                                .any(|tool| tool.request.tool_call_id == call_id)
                        })
                        .then(|| message.tool_requests.clone())
                })
            });
            if let Some(owning_tools) = owning_tools {
                owning_tools.update(|tools| {
                    if let Some(tool) = tools
                        .iter_mut()
                        .find(|tool| tool.request.tool_call_id == call_id)
                    {
                        tool.result = Some(data);
                    }
                });
            }
        }
        ChatEvent::GoalCapabilities(capabilities) => {
            state.goal_capabilities.update(|goals| {
                goals.insert(agent_ref, capabilities);
            });
        }
        ChatEvent::SlashCommandsChanged(catalog) => {
            state.slash_commands.update(|catalogs| {
                catalogs.insert(agent_ref, catalog);
            });
        }
        ChatEvent::GoalChanged(goal) => {
            state.native_goals.update(|goals| {
                if let Some(goal) = goal {
                    goals.insert(agent_ref, goal);
                } else {
                    goals.remove(&agent_ref);
                }
            });
        }
        ChatEvent::GoalCompleted(goal) => {
            state.transient_events.update(|events| {
                events
                    .entry(agent_ref)
                    .or_default()
                    .push(TransientEvent::GoalCompleted(goal));
            });
        }
        ChatEvent::TaskUpdate(task_list) => {
            state.task_lists.update(|task_lists| {
                task_lists.insert(agent_ref.clone(), task_list);
            });
        }
        ChatEvent::RestartRecovery { phase } => {
            let message_index = state
                .chat_messages
                .with_untracked(|map| map.get(&agent_ref).map_or(0, Vec::len));
            state.restart_notices.update(|map| {
                map.entry(agent_ref.clone()).or_default().push(
                    crate::state::PositionedRestartNotice {
                        message_index,
                        phase,
                    },
                );
            });
        }
        ChatEvent::OperationCancelled(data) => {
            state.streaming_text.update(|map| {
                map.remove(&agent_ref);
            });
            state.transient_events.update(|events| {
                events
                    .entry(agent_ref)
                    .or_default()
                    .push(TransientEvent::OperationCancelled {
                        message: data.message,
                    });
            });
        }
        ChatEvent::RetrySequenceUpdated(_) => {}
        ChatEvent::RetryAttempt(data) => {
            state.transient_events.update(|events| {
                events
                    .entry(agent_ref)
                    .or_default()
                    .push(TransientEvent::RetryAttempt {
                        attempt: data.attempt,
                        max_retries: data.max_retries,
                        error: data.error,
                        backoff_ms: data.backoff_ms,
                    });
            });
        }
        ChatEvent::Orchestration(data) => {
            log::trace!(
                "mobile dispatch chat_event host={} agent_id={} type=orchestration orchestration_agent_id={} orchestration_agent_type={} payload={}",
                agent_ref.local_host_id,
                agent_ref.agent_id,
                data.agent_id,
                data.agent_type,
                data.payload.kind()
            );
        }
        ChatEvent::AgentHandoff(handoff) => {
            let message_index = state
                .chat_messages
                .with_untracked(|m| m.get(&agent_ref).map_or(0, Vec::len));
            state.agent_handoffs.update(|m| {
                m.entry(agent_ref)
                    .or_default()
                    .push(crate::state::PositionedAgentHandoff {
                        message_index,
                        handoff,
                    })
            });
        }
        ChatEvent::ContextCompaction(event) => {
            state.push_context_compaction_marker(&agent_ref, event);
        }
    }
}

fn apply_session_history(
    state: &AppState,
    host: &LocalHostId,
    _stream: &StreamPath,
    payload: SessionHistoryPayload,
) {
    let agent_ref = AgentRef {
        local_host_id: host.clone(),
        agent_id: payload.agent_id.clone(),
    };
    let expected = state.session_history.with_untracked(|map| {
        map.get(&agent_ref)
            .and_then(|history| history.pending_request.clone())
    });
    let Some(expected) = expected else {
        log::warn!(
            "dropping unsolicited SessionHistory host={} agent_id={} request_id={}",
            host,
            payload.agent_id,
            payload.request_id.0
        );
        return;
    };
    if expected.request_id != payload.request_id
        || expected.before_seq != payload.request_before_seq
    {
        log::warn!(
            "dropping stale SessionHistory host={} agent_id={} expected_request_id={} got_request_id={} expected_before_seq={:?} got_before_seq={:?}",
            host,
            payload.agent_id,
            expected.request_id.0,
            payload.request_id.0,
            expected.before_seq,
            payload.request_before_seq
        );
        return;
    }

    let mut replay = MobileHistoryReplay::default();
    for event in payload.events {
        if let ChatEvent::ToolExecutionCompleted(completion) = &event {
            state.completed_tool_results.update(|map| {
                map.insert(
                    (agent_ref.clone(), completion.tool_call_id.clone()),
                    completion.clone(),
                );
            });
        }
        replay.apply(event, host, &agent_ref);
    }

    let prepended_message_count = replay.rows.len();
    if !replay.rows.is_empty() {
        for row in &replay.rows {
            for tool in row.tool_requests.write().iter_mut() {
                if tool.result.is_none() {
                    tool.result = state.completed_tool_results.with_untracked(|map| {
                        map.get(&(agent_ref.clone(), tool.request.tool_call_id.clone()))
                            .cloned()
                    });
                }
            }
        }
        state.chat_messages.update(|map| {
            let current = map.remove(&agent_ref).unwrap_or_default();
            let mut combined = replay.rows;
            combined.extend(current);
            map.insert(agent_ref.clone(), combined);
        });
        rebuild_chat_message_index(state, &agent_ref);
    }

    state.agent_handoffs.update(|map| {
        let mut current = map.remove(&agent_ref).unwrap_or_default();
        for handoff in &mut current {
            handoff.message_index = handoff
                .message_index
                .saturating_add(prepended_message_count);
        }
        replay.agent_handoffs.extend(current);
        map.insert(agent_ref.clone(), replay.agent_handoffs);
    });
    state.restart_notices.update(|map| {
        let mut current = map.remove(&agent_ref).unwrap_or_default();
        for notice in &mut current {
            notice.message_index = notice.message_index.saturating_add(prepended_message_count);
        }
        replay.restart_notices.extend(current);
        map.insert(agent_ref.clone(), replay.restart_notices);
    });

    let mut unseen_markers = Vec::new();
    state.compaction_marker_ids.update(|indexes| {
        let ids = indexes.entry(agent_ref.clone()).or_default();
        for marker in replay.markers {
            if ids.insert(marker.event.marker_id.clone()) {
                unseen_markers.push(marker);
            }
        }
    });
    state.compaction_markers.update(|markers| {
        let mut current = markers.remove(&agent_ref).unwrap_or_default();
        for marker in &mut current {
            marker.message_index = marker.message_index.saturating_add(prepended_message_count);
        }
        unseen_markers.extend(current);
        if !unseen_markers.is_empty() {
            markers.insert(agent_ref.clone(), unseen_markers);
        }
    });

    state.session_history.update(|map| {
        let mut remove = false;
        if let Some(history) = map.get_mut(&agent_ref) {
            history.oldest_seq = payload.oldest_seq;
            history.has_more_before = payload.has_more_before;
            history.pending_request = None;
            history.message_count = 0;
            if !history.has_more_before {
                remove = true;
            }
        } else if payload.has_more_before {
            map.insert(
                agent_ref.clone(),
                SessionHistoryState {
                    message_count: 0,
                    oldest_seq: payload.oldest_seq,
                    has_more_before: payload.has_more_before,
                    pending_request: None,
                },
            );
        }
        if remove {
            map.remove(&agent_ref);
        }
    });
}

fn mobile_message_tool_name(message: &protocol::ChatMessage, tool_call_id: &str) -> Option<String> {
    message
        .tool_calls
        .iter()
        .find(|tool| tool.tool_call_id == tool_call_id)
        .map(|tool| tool.name.clone())
}

fn mobile_fallback_tool_name(request: &protocol::ToolRequest) -> String {
    // Parity with the desktop card: the provider's own name when the request
    // carried one, and only a pre-`tool_name` session log falls through to
    // naming the card after its shape.
    if !request.tool_name.is_empty() {
        return request.tool_name.clone();
    }
    use protocol::ToolRequestType;

    match &request.tool_type {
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
        ToolRequestType::Other { .. } => "tool",
    }
    .to_owned()
}

#[derive(Default)]
struct MobileHistoryReplay {
    rows: Vec<ChatMessageEntry>,
    markers: Vec<PositionedCompactionMarker>,
    restart_notices: Vec<crate::state::PositionedRestartNotice>,
    agent_handoffs: Vec<crate::state::PositionedAgentHandoff>,
    marker_ids: HashSet<protocol::CompactionObservationId>,
    message_index: HashMap<protocol::ChatMessageId, usize>,
    tool_index: HashMap<String, usize>,
}

impl MobileHistoryReplay {
    fn apply(&mut self, event: ChatEvent, host: &LocalHostId, agent_ref: &AgentRef) {
        match event {
            ChatEvent::MessageAdded(message) => {
                self.push_entry(ChatMessageEntry::new(message));
            }
            ChatEvent::MessageMetadataUpdated(data) => {
                let Some(index) = self.message_index.get(&data.message_id).copied() else {
                    return;
                };
                let Some(row) = self.rows.get_mut(index) else {
                    return;
                };
                if data.model_info.is_some() {
                    row.message.model_info = data.model_info;
                }
                if data.token_usage.is_some() {
                    row.message.token_usage = data.token_usage;
                }
                if data.context_breakdown.is_some() {
                    row.message.context_breakdown = data.context_breakdown;
                }
            }
            ChatEvent::StreamEnd(data) => {
                self.push_entry(ChatMessageEntry::new(data.message));
            }
            ChatEvent::ToolRequest(request) => {
                let tool_call_id = request.tool_call_id.clone();
                let tool_name = self
                    .rows
                    .last()
                    .and_then(|row| mobile_message_tool_name(&row.message, &tool_call_id))
                    .unwrap_or_else(|| mobile_fallback_tool_name(&request));
                let tool_entry = ToolRequestEntry {
                    tool_name: tool_name.clone(),
                    request,
                    result: None,
                };
                let last_index = self.rows.len().saturating_sub(1);
                if let Some(last) = self.rows.last() {
                    last.tool_requests.write().push(tool_entry);
                    self.tool_index.insert(tool_call_id, last_index);
                } else {
                    log::error!(
                        "mobile history tool request dropped: tool '{}' (call_id={}) for host {} agent {} without a message row",
                        tool_name,
                        tool_call_id,
                        host,
                        agent_ref.agent_id
                    );
                }
            }
            ChatEvent::ToolExecutionCompleted(data) => {
                let Some(index) = self.tool_index.get(&data.tool_call_id).copied() else {
                    return;
                };
                let Some(row) = self.rows.get(index) else {
                    return;
                };
                if let Some(tool) = row
                    .tool_requests
                    .write()
                    .iter_mut()
                    .find(|tool| tool.request.tool_call_id == data.tool_call_id)
                {
                    tool.result = Some(data);
                }
            }
            ChatEvent::TypingStatusChanged(_)
            | ChatEvent::StreamStart(_)
            | ChatEvent::StreamDelta(_)
            | ChatEvent::StreamReasoningDelta(_)
            | ChatEvent::ToolProgress(_)
            | ChatEvent::GoalCapabilities(_)
            | ChatEvent::GoalChanged(_)
            | ChatEvent::GoalCompleted(_)
            | ChatEvent::SlashCommandsChanged(_)
            | ChatEvent::TaskUpdate(_)
            | ChatEvent::OperationCancelled(_)
            | ChatEvent::RetrySequenceUpdated(_)
            | ChatEvent::RetryAttempt(_)
            | ChatEvent::Orchestration(_) => {}
            ChatEvent::AgentHandoff(handoff) => {
                self.agent_handoffs
                    .push(crate::state::PositionedAgentHandoff {
                        message_index: self.rows.len(),
                        handoff,
                    });
            }
            ChatEvent::RestartRecovery { phase } => {
                self.restart_notices
                    .push(crate::state::PositionedRestartNotice {
                        message_index: self.rows.len(),
                        phase,
                    });
            }
            ChatEvent::ContextCompaction(event) => {
                if self.marker_ids.insert(event.marker_id.clone()) {
                    self.markers.push(PositionedCompactionMarker {
                        message_index: self.rows.len(),
                        event,
                    });
                }
            }
        }
    }

    fn push_entry(&mut self, entry: ChatMessageEntry) {
        let index = self.rows.len();
        if let Some(message_id) = entry.message.message_id.clone() {
            self.message_index.entry(message_id).or_insert(index);
        }
        self.rows.push(entry);
    }
}

fn rebuild_chat_message_index(state: &AppState, agent_ref: &AgentRef) {
    let next = state.chat_messages.with_untracked(|messages| {
        messages.get(agent_ref).map(|rows| {
            rows.iter()
                .enumerate()
                .filter_map(|(index, entry)| {
                    entry
                        .message
                        .message_id
                        .clone()
                        .map(|message_id| (message_id, index))
                })
                .collect::<HashMap<protocol::ChatMessageId, usize>>()
        })
    });
    state.chat_message_index.update(|indexes| {
        if let Some(next) = next {
            indexes.insert(agent_ref.clone(), next);
        } else {
            indexes.remove(agent_ref);
        }
    });
}

fn clear_protocol_runtime(state: &AppState, host: &LocalHostId) {
    state.host_streams.update(|map| {
        map.remove(host);
    });
    state.active_connection_instance_ids.update(|map| {
        map.remove(host);
    });
    crate::send::reset_seq_for_host(host);
    reset_inbound_seq_for_host(host);
}

// Rejection stays sticky and tears down protocol runtime. Only the selected
// host coordinator may prepare a release switch; a background host cannot reload.
fn apply_reject(state: &AppState, host: &LocalHostId, stream: &StreamPath, payload: RejectPayload) {
    log::error!(
        "connection rejected on {host}: {} (code={:?}, host protocol {}, app protocol {})",
        payload.message,
        payload.code,
        payload.server_protocol_version,
        protocol::PROTOCOL_VERSION
    );
    match payload.code {
        RejectCode::IncompatibleProtocol => {
            state.connection_statuses.update(|map| {
                map.insert(
                    host.clone(),
                    ConnectionStatus::UpdateRequired {
                        host_protocol: payload.server_protocol_version,
                        app_protocol: protocol::PROTOCOL_VERSION,
                        release_version: payload.release_version.clone(),
                    },
                );
            });
            log::info!(
                "mobile_bundle_sync received incompatible release_present={}",
                payload.release_version.is_some()
            );
            if state.host_stream_untracked(host).as_ref() == Some(stream) {
                state.host_releases.update(|m| {
                    m.insert(
                        host.clone(),
                        crate::bundle::HostRelease::Rejected(payload.clone()),
                    );
                });
            }
            // The Connected transport event that preceded this reject already
            // allocated a host stream, seq state, and a connection-instance id
            // (Connected arrives before Hello is answered). Tear that runtime
            // down so the sticky UpdateRequired leaves no dangling connection a
            // later transport event could reuse, and so a self-heal reload or a
            // post-update reconnect starts from a clean protocol session.
            clear_protocol_runtime(state, host);
        }
        RejectCode::InvalidHandshake => {
            state.connection_statuses.update(|map| {
                map.insert(host.clone(), ConnectionStatus::Error(payload.message));
            });
        }
    }
}

// ── Bootstrap apply helpers ──────────────────────────────────────────────
//
// HostBootstrap (seq 1 on the host stream after Welcome at seq 0) carries
// a full snapshot of host-scoped state. The apply helpers below replace
// each host-keyed slice in `AppState` with the snapshot. Side effects that
// depend on user intent (e.g. auto-opening a chat tab) stay in the
// per-event arms.

fn apply_session_list_page(state: &AppState, host: &LocalHostId, payload: SessionListPayload) {
    let page = payload.page;
    let page_session_count = payload.sessions.len();
    log::info!(
        "mobile_apply_session_list host={} cursor={} count={} total={}",
        host,
        page.cursor.offset,
        page_session_count,
        page.total_count
    );
    state.sessions.update(|sessions| {
        if page.cursor.offset == 0 {
            sessions.retain(|s| s.local_host_id != *host);
        }
        for summary in payload.sessions {
            if let Some(existing) = sessions
                .iter_mut()
                .find(|s| s.local_host_id == *host && s.summary.id == summary.id)
            {
                existing.summary = summary;
            } else {
                sessions.push(SessionInfo {
                    local_host_id: host.clone(),
                    summary,
                });
            }
        }
    });
    let loaded_count = state
        .sessions
        .with_untracked(|sessions| sessions.iter().filter(|s| s.local_host_id == *host).count());
    state.session_lists_by_host.update(|map| {
        map.insert(
            host.clone(),
            SessionListLoadState::from_page(page, loaded_count),
        );
    });
}

/// Request the next page of sessions for `host`, in response to an explicit
/// user action ("Load older sessions"). The mobile client renders only the
/// first server-provided page and never auto-drains the rest; this is the one
/// path that fetches more. It reuses the server-owned cursor, limit, and
/// authoritative scope from the currently-loaded page so the follow-up query
/// stays coherent with what the UI is showing.
pub fn load_next_session_page(state: &AppState, host: &LocalHostId) {
    let Some(list) = state
        .session_lists_by_host
        .with_untracked(|map| map.get(host).cloned())
    else {
        return;
    };
    if list.loading_more {
        return;
    }
    let page = list.page;
    let Some(next_cursor) = page.next_cursor() else {
        return;
    };
    let Some(stream) = state.host_stream_untracked(host) else {
        let message = format!(
            "cannot request session page {} for {host}: no host stream",
            next_cursor.offset
        );
        log::error!("{message}");
        state.command_errors_by_host.update(|map| {
            map.insert(host.clone(), message);
        });
        return;
    };
    state.session_lists_by_host.update(|map| {
        if let Some(list) = map.get_mut(host) {
            list.loading_more = true;
        }
    });
    let host = host.clone();
    let state_for_error = state.clone();
    wasm_bindgen_futures::spawn_local(async move {
        let payload = ListSessionsPayload {
            scope: Some(page.scope),
            cursor: Some(next_cursor),
            // Echoed exactly as the server stated it. A page advertising a
            // continuation always carries a limit, so this is `Some` here in
            // practice; passing it through rather than re-wrapping keeps the
            // request faithful to the descriptor.
            limit: page.limit,
        };
        if let Err(error) =
            crate::send::send_frame(&host, stream, FrameKind::ListSessions, &payload).await
        {
            let message = format!(
                "failed to request session page {} for {host}: {error}",
                next_cursor.offset
            );
            log::error!("{message}");
            state_for_error.command_errors_by_host.update(|map| {
                map.insert(host.clone(), message);
            });
            state_for_error.session_lists_by_host.update(|map| {
                if let Some(list) = map.get_mut(&host) {
                    list.loading_more = false;
                }
            });
        }
    });
}

fn set_agent_restoration_failures(
    state: &AppState,
    host: &LocalHostId,
    failures: Vec<protocol::AgentRestorationFailure>,
) {
    state.agent_restoration_failures_by_host.update(|map| {
        if failures.is_empty() {
            map.remove(host);
        } else {
            map.insert(host.clone(), failures);
        }
    });
}

fn apply_host_bootstrap(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: HostBootstrapPayload,
) {
    if let Some(current) = state.host_stream_untracked(host) {
        if &current != stream {
            let message = format!(
                "HostBootstrap host={} stream={} does not match active host stream {}",
                host, stream, current
            );
            log::error!("{message}");
            report_protocol_error(
                state,
                host,
                bridge::ConnectionInvalidation::ProtocolViolation { message },
            );
            return;
        }
    } else {
        state.host_streams.update(|map| {
            map.insert(host.clone(), stream.clone());
        });
    }

    state
        .boards
        .update(|boards| boards.retain(|(owner, _), _| owner != host));
    state
        .board_errors
        .update(|errors| errors.retain(|(owner, _), _| owner != host));
    let session_page = payload.session_list;
    let bootstrap_session_count = payload.sessions.len();
    log::info!(
        "dispatch host_bootstrap host={} sessions={} total_sessions={} projects={} agents={} teams={}",
        host,
        bootstrap_session_count,
        session_page.total_count,
        payload.projects.len(),
        payload.agents.len(),
        payload.teams.len(),
    );

    if let Some(message) = payload.project_catalog_warning {
        state.set_command_error(host, message);
    }

    state.bootstrapped_host_streams.update(|map| {
        map.insert(host.clone(), stream.clone());
    });
    state.connection_statuses.update(|map| {
        map.insert(host.clone(), ConnectionStatus::Connected);
    });
    state.host_settings_by_host.update(|map| {
        map.insert(host.clone(), payload.settings);
    });
    state.apply_profiles(host, payload.profiles);
    state.agent_lanes_by_host.update(|hosts| {
        hosts.insert(host.clone(), payload.agent_lanes);
    });
    // mobile-frontend has no mobile_access state of its own (it IS the
    // mobile client) — the field is intentionally unused.
    let _ = payload.mobile_access;

    // Re-deliver the browser's current push subscription on every connect. Push
    // services rotate subscriptions and iOS does not reliably fire
    // `pushsubscriptionchange`, so this is what keeps the host's copy live; it
    // is a no-op when the device has no subscription.
    {
        let state = state.clone();
        let host = host.clone();
        wasm_bindgen_futures::spawn_local(async move {
            crate::actions::deliver_push_subscription(&state, host).await;
        });
    }
    state.swarms_by_host.update(|map| {
        map.insert(
            host.clone(),
            payload
                .swarms
                .into_iter()
                .map(|swarm| (swarm.id.clone(), swarm))
                .collect(),
        );
    });
    state.swarm_drafts_by_host.update(|map| {
        map.insert(
            host.clone(),
            payload
                .swarm_drafts
                .into_iter()
                .map(|draft| (draft.id.clone(), draft))
                .collect(),
        );
    });
    state
        .swarm_posts
        .update(|m| m.retain(|(h, _), _| h != host));
    state
        .swarm_images
        .update(|m| m.retain(|(h, _, _), _| h != host));
    state
        .swarm_board_pages
        .update(|m| m.retain(|(h, _), _| h != host));
    state
        .swarm_thread_pages
        .update(|m| m.retain(|(h, _, _), _| h != host));
    state.backend_setup_by_host.update(|map| {
        map.insert(host.clone(), payload.backend_setup.backends);
    });
    set_agent_restoration_failures(state, host, payload.agent_restoration_failures);
    state.session_schemas_by_host.update(|map| {
        let mut schemas = HashMap::new();
        for schema in payload.session_schemas {
            schemas.insert(schema.backend_kind(), schema);
        }
        map.insert(host.clone(), schemas);
    });
    state.launch_profile_catalog_by_host.update(|map| {
        map.insert(host.clone(), payload.launch_profile_catalog);
    });
    state.sessions.update(|sessions| {
        sessions.retain(|s| s.local_host_id != *host);
        sessions.extend(payload.sessions.into_iter().map(|summary| SessionInfo {
            local_host_id: host.clone(),
            summary,
        }));
    });
    state.session_lists_by_host.update(|map| {
        map.insert(
            host.clone(),
            SessionListLoadState::from_page(session_page, bootstrap_session_count),
        );
    });
    state.projects.update(|projects| {
        projects.retain(|p| p.local_host_id != *host);
        projects.extend(payload.projects.into_iter().map(|project| ProjectInfo {
            local_host_id: host.clone(),
            project,
        }));
        state.sort_projects(projects);
    });
    state.tool_progress.update(|map| {
        map.retain(|agent, _| agent.local_host_id != *host);
    });
    state.completed_tool_calls.update(|map| {
        map.retain(|agent, _| agent.local_host_id != *host);
    });
    state.pending_user_questions.update(|map| {
        map.retain(|agent, _| agent.local_host_id != *host);
    });
    state.pending_permission_requests.update(|map| {
        map.retain(|agent, _| agent.local_host_id != *host);
    });
    state.completed_tool_results.update(|map| {
        map.retain(|(agent, _), _| agent.local_host_id != *host);
    });
    state.agent_load_requests.update(|loads| {
        loads.retain(|agent_ref| agent_ref.local_host_id != *host);
    });
    // A fresh host snapshot re-arms lazy loading, so drop the "bootstrap
    // arrived" marker too; reopening a chat after reconnect shows a spinner
    // until its transcript is re-fetched.
    state.agent_loaded.update(|loaded| {
        loaded.retain(|agent_ref| agent_ref.local_host_id != *host);
    });
    state.agent_load_errors.update(|errors| {
        errors.retain(|agent_ref, _| agent_ref.local_host_id != *host);
    });
    state.mcp_servers_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for mcp_server in payload.mcp_servers {
            inner.insert(mcp_server.id.clone(), mcp_server);
        }
    });
    state.skills_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for skill in payload.skills {
            inner.insert(skill.id.clone(), skill);
        }
    });
    state.steering_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for steering in payload.steering {
            inner.insert(steering.id.clone(), steering);
        }
    });
    state.custom_agents_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for custom_agent in payload.custom_agents {
            inner.insert(custom_agent.id.clone(), custom_agent);
        }
    });
    state.team_preset_catalog_by_host.update(|map| {
        map.insert(host.clone(), payload.team_preset_catalog);
    });
    state.team_drafts_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for draft in payload.team_drafts {
            inner.insert(draft.id.clone(), draft);
        }
    });
    state.teams_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for team in payload.teams {
            inner.insert(team.id.clone(), team);
        }
    });
    state.team_members_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for member in payload.team_members {
            inner.insert(member.id.clone(), member);
        }
    });
    state.team_bindings_by_host.update(|outer| {
        let inner = outer.entry(host.clone()).or_default();
        inner.clear();
        for binding in payload.team_member_bindings {
            inner.insert(binding.member_id.clone(), binding);
        }
    });

    let snapshot_ids: HashSet<AgentId> =
        payload.agents.iter().map(|p| p.agent_id.clone()).collect();
    // Prune prior-history state for agents on this host the snapshot no longer
    // knows about, so a dropped agent doesn't leave an orphaned indicator.
    let dropped_refs: Vec<AgentRef> = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .filter(|a| a.local_host_id == *host && !snapshot_ids.contains(&a.agent_id))
            .map(|a| a.agent_ref())
            .collect()
    });
    for dropped in &dropped_refs {
        state.forget_session_history(dropped);
    }
    state.agents_with_background_work.update(|agents| {
        agents.retain(|agent| agent.local_host_id != *host);
        agents.extend(
            payload
                .agents_with_background_work
                .into_iter()
                .map(|agent_id| AgentRef {
                    local_host_id: host.clone(),
                    agent_id,
                }),
        );
    });
    let mut turn_states = Vec::with_capacity(payload.agents.len());
    state.agents.update(|agents| {
        agents.retain(|a| a.local_host_id != *host || snapshot_ids.contains(&a.agent_id));
        for payload in payload.agents {
            let activity = payload.activity;
            let mut info = agent_info_from_payload(host, payload);
            if let Some(existing) = agents
                .iter_mut()
                .find(|a| a.local_host_id == *host && a.agent_id == info.agent_id)
            {
                // `NewAgentPayload` may omit `session_id` before backend
                // startup completes. Preserve a more complete live event
                // stream view so a bootstrap re-application doesn't reset
                // an already-started agent to `started: false`.
                info.started = info.started || existing.started;
                info.fatal_error = existing.fatal_error.clone();
                if info.session_id.is_none() {
                    info.session_id = existing.session_id.clone();
                }
                let activity = if info.fatal_error.is_some() {
                    AgentActivity::Idle
                } else {
                    activity
                };
                turn_states.push((info.agent_ref(), activity));
                *existing = info;
            } else {
                turn_states.push((info.agent_ref(), activity));
                agents.push(info);
            }
        }
    });
    // The snapshot is the only liveness a lazy client has for agents it never
    // opens; a fatal row keeps its settled state regardless.
    for (agent_ref, activity) in turn_states {
        set_agent_activity(state, agent_ref, activity);
    }
}

fn set_pending_permission_request(
    state: &AppState,
    agent_ref: &AgentRef,
    request: Option<protocol::AgentTydePermissionRequest>,
) {
    state.pending_permission_requests.update(|map| {
        match request {
            Some(request) => map.insert(agent_ref.clone(), request),
            None => map.remove(agent_ref),
        };
    });
}

fn set_agent_activity(state: &AppState, agent_ref: AgentRef, activity: AgentActivity) {
    state.agent_awaiting_user.update(|set| {
        if activity == AgentActivity::AwaitingUser {
            set.insert(agent_ref.clone());
        } else {
            set.remove(&agent_ref);
        }
    });
    state.agent_turn_active.update(|map| {
        if activity == AgentActivity::Thinking {
            map.insert(agent_ref, true);
        } else {
            map.remove(&agent_ref);
        }
    });
}

fn agent_info_from_payload(host: &LocalHostId, payload: NewAgentPayload) -> AgentInfo {
    let started = payload.session_id.is_some();
    AgentInfo {
        owner: payload.owner,
        local_host_id: host.clone(),
        agent_id: payload.agent_id,
        name: payload.name,
        origin: payload.origin,
        backend_kind: payload.backend_kind,
        workspace_roots: payload.workspace_roots,
        project_id: payload.project_id,
        parent_agent_id: payload.parent_agent_id,
        session_id: payload.session_id,
        custom_agent_id: payload.custom_agent_id,
        created_at_ms: payload.created_at_ms,
        instance_stream: payload.instance_stream,
        started,
        fatal_error: None,
        review_recipient: payload.review_recipient,
    }
}

fn apply_agent_bootstrap(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: AgentBootstrapPayload,
) {
    let Some(agent_ref) = resolve_agent_ref(state, host, stream) else {
        log::warn!("agent_bootstrap on unknown stream host={host} stream={stream}");
        return;
    };
    log::info!(
        "dispatch agent_bootstrap host={} stream={} agent_id={} events={}",
        host,
        stream,
        agent_ref.agent_id,
        payload.events.len()
    );
    let mut correlated_session_id = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|agent| agent.local_host_id == *host && agent.agent_id == agent_ref.agent_id)
            .and_then(|agent| agent.session_id.clone())
    });
    let mut compaction_session_conflict = false;
    for event in &payload.events {
        let candidate = match event {
            AgentBootstrapEvent::AgentStart(payload) => payload.session_id.as_ref(),
            AgentBootstrapEvent::ContextCompaction(payload) => Some(&payload.logical_session_id),
            AgentBootstrapEvent::ContextCompactionCapability(payload) => {
                Some(&payload.logical_session_id)
            }
            AgentBootstrapEvent::AgentError(_)
            | AgentBootstrapEvent::SessionSettings(_)
            | AgentBootstrapEvent::QueuedMessages(_)
            | AgentBootstrapEvent::AgentActivityStats(_)
            | AgentBootstrapEvent::ChatEvent(_)
            | AgentBootstrapEvent::HasPriorHistory { .. } => None,
        };
        let Some(candidate) = candidate else {
            continue;
        };
        if let Some(current) = correlated_session_id.as_ref()
            && current != candidate
        {
            log::error!(
                "agent bootstrap carried conflicting compaction sessions host={} stream={}",
                host,
                stream,
            );
            compaction_session_conflict = true;
            break;
        }
        correlated_session_id = Some(candidate.clone());
    }
    state.agent_load_requests.update(|m| {
        m.insert(agent_ref.clone());
    });
    state.agent_loaded.update(|m| {
        m.insert(agent_ref.clone());
    });
    // An authoritative snapshot retires any earlier load failure for this agent.
    state.agent_load_errors.update(|m| {
        m.remove(&agent_ref);
    });
    state.tool_progress.update(|map| {
        map.remove(&agent_ref);
    });
    state.completed_tool_calls.update(|map| {
        map.remove(&agent_ref);
    });
    state.pending_user_questions.update(|map| {
        map.remove(&agent_ref);
    });
    state.completed_tool_results.update(|map| {
        map.retain(|(owner, _), _| owner != &agent_ref);
    });
    // Replace prior per-agent chat/stream/queue/task state so the bootstrap
    // snapshot is authoritative.
    state.chat_messages.update(|m| {
        m.remove(&agent_ref);
    });
    state.chat_message_index.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_handoffs.update(|m| {
        m.remove(&agent_ref);
    });
    state.restart_notices.update(|m| {
        m.remove(&agent_ref);
    });
    state.compaction_markers.update(|m| {
        m.remove(&agent_ref);
    });
    state.compaction_marker_ids.update(|m| {
        m.remove(&agent_ref);
    });
    state.forget_session_history(&agent_ref);
    state.streaming_text.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_turn_active.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_awaiting_user.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_activity_stats.update(|m| {
        m.remove(&agent_ref);
    });
    state.transient_events.update(|m| {
        m.remove(&agent_ref);
    });
    state.task_lists.update(|m| {
        m.remove(&agent_ref);
    });
    state.native_goals.update(|m| {
        m.remove(&agent_ref);
    });
    state.goal_capabilities.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_message_queue.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_session_settings.update(|m| {
        m.remove(&agent_ref);
    });
    state.agent_session_schemas.update(|m| {
        m.remove(&agent_ref);
    });
    state.context_compaction_operations.update(|m| {
        m.remove(&agent_ref);
    });
    state.context_compaction_capabilities.update(|m| {
        m.remove(&agent_ref);
    });
    state.forget_terminal_context_compaction_operations(&agent_ref);

    for event in payload.events {
        match event {
            AgentBootstrapEvent::AgentStart(inner) => {
                apply_agent_start(state, host, stream, inner);
            }
            AgentBootstrapEvent::AgentError(inner) => {
                apply_agent_error(state, &agent_ref, &inner);
            }
            AgentBootstrapEvent::SessionSettings(inner) => {
                state.agent_session_settings.update(|map| {
                    map.insert(agent_ref.clone(), inner.values);
                });
                state.agent_session_schemas.update(|map| {
                    map.insert(agent_ref.clone(), inner.schema);
                });
            }
            AgentBootstrapEvent::QueuedMessages(inner) => {
                state.agent_message_queue.update(|map| {
                    map.insert(agent_ref.clone(), inner.messages);
                });
            }
            AgentBootstrapEvent::HasPriorHistory {
                message_count,
                before_seq,
            } => {
                if message_count > 0 {
                    state.session_history.update(|map| {
                        map.insert(
                            agent_ref.clone(),
                            SessionHistoryState {
                                message_count,
                                oldest_seq: Some(before_seq),
                                has_more_before: true,
                                pending_request: None,
                            },
                        );
                    });
                }
            }
            AgentBootstrapEvent::ChatEvent(event) => {
                apply_chat_event(state, &agent_ref, event);
            }
            AgentBootstrapEvent::ContextCompaction(payload) => {
                if compaction_session_conflict {
                    continue;
                }
                if payload.agent_id != agent_ref.agent_id {
                    log::error!(
                        "bootstrap ContextCompaction agent mismatch host={} stream={} expected={} got={}",
                        host,
                        stream,
                        agent_ref.agent_id,
                        payload.agent_id,
                    );
                    continue;
                }
                if context_compaction_session_matches(
                    state,
                    &agent_ref,
                    &payload.logical_session_id,
                    "bootstrap ContextCompaction",
                ) {
                    reduce_context_compaction_notify(state, agent_ref.clone(), payload);
                }
            }
            AgentBootstrapEvent::ContextCompactionCapability(payload) => {
                if compaction_session_conflict {
                    continue;
                }
                if payload.agent_id != agent_ref.agent_id {
                    log::error!(
                        "bootstrap ContextCompactionCapability agent mismatch host={} stream={} expected={} got={}",
                        host,
                        stream,
                        agent_ref.agent_id,
                        payload.agent_id,
                    );
                    continue;
                }
                if context_compaction_session_matches(
                    state,
                    &agent_ref,
                    &payload.logical_session_id,
                    "bootstrap ContextCompactionCapability",
                ) {
                    state
                        .context_compaction_capabilities
                        .update(|capabilities| {
                            capabilities.insert(agent_ref.clone(), payload);
                        });
                }
            }
            AgentBootstrapEvent::AgentActivityStats(inner) => {
                apply_agent_activity_stats(state, host, stream, inner);
            }
        }
    }
    // Fatal is terminal authority, and it wins over the snapshot's own
    // `activity`. Two reasons this settles *after* the whole replay rather
    // than trusting a loop-local flag:
    //
    // 1. replayed events that follow the fatal record (a trailing StreamStart,
    //    a Typing(true)) would otherwise recreate exactly the state the fatal
    //    error is supposed to have closed;
    // 2. the agent can already be fatal from an earlier frame, so this
    //    bootstrap need not carry the original fatal event at all.
    //
    // `settle_fatal_agent_ui` is idempotent, so running it again here is free.
    if agent_is_fatal(state, &agent_ref) {
        settle_fatal_agent_ui(state, &agent_ref);
        return;
    }
    state.pending_user_questions.update(|map| {
        if payload.pending_user_questions.is_empty() {
            map.remove(&agent_ref);
        } else {
            map.insert(agent_ref.clone(), payload.pending_user_questions);
        }
    });
    set_pending_permission_request(state, &agent_ref, payload.pending_permission_request);
    set_agent_activity(state, agent_ref.clone(), payload.activity);
    if payload.activity != AgentActivity::Thinking {
        state.streaming_text.update(|map| {
            map.remove(&agent_ref);
        });
    }
}

fn apply_project_bootstrap(
    state: &AppState,
    host: &LocalHostId,
    project_id: ProjectId,
    payload: ProjectBootstrapPayload,
) {
    log::info!(
        "dispatch project_bootstrap host={} project_id={} reviews={}",
        host,
        project_id,
        payload.review_summaries.len()
    );
    state.projects.update(|projects| {
        if let Some(existing) = projects
            .iter_mut()
            .find(|e| e.local_host_id == *host && e.project.id == payload.project.id)
        {
            existing.project = payload.project;
        } else {
            projects.push(ProjectInfo {
                local_host_id: host.clone(),
                project: payload.project,
            });
            state.sort_projects(projects);
        }
    });
    // `payload.file_list` is intentionally unread: mobile has no file browser,
    // and the host sends an empty listing to mobile connections.
    let _ = payload.file_list;
    state.git_status.update(|git_status| {
        git_status.insert((host.clone(), project_id.clone()), payload.git_status.roots);
    });
    state.review_summaries.update(|map| {
        map.insert((host.clone(), project_id), payload.review_summaries);
    });
}

fn apply_review_bootstrap(
    state: &AppState,
    host: &LocalHostId,
    review_id: ReviewId,
    payload: ReviewBootstrapPayload,
) {
    log::info!(
        "dispatch review_bootstrap host={} review={} comments={} suggestions={}",
        host,
        review_id,
        payload.review.comments.len(),
        payload.review.suggestions.len(),
    );
    apply_review_event(
        state,
        host,
        review_id,
        ReviewEventPayload::Snapshot {
            review: payload.review,
        },
    );
}

fn apply_browse_bootstrap(
    state: &AppState,
    host: &LocalHostId,
    stream: &StreamPath,
    payload: BrowseBootstrapPayload,
) {
    log::info!("dispatch browse_bootstrap host={} stream={}", host, stream);
    let key = (host.clone(), stream.clone());
    state.host_browses.update(|browses| {
        let session = browses
            .entry(key.clone())
            .or_insert_with(|| HostBrowseSession {
                local_host_id: host.clone(),
                stream: stream.clone(),
                opened: None,
                entries_by_path: HashMap::new(),
                latest_error: None,
            });
        session.opened = Some(payload.opened);
        match payload.listing {
            BrowseBootstrapListing::Entries { entries } => {
                session.latest_error = None;
                session
                    .entries_by_path
                    .insert(entries.path.clone(), entries);
            }
            BrowseBootstrapListing::Error { error } => {
                session.latest_error = Some(error);
            }
        }
    });
}

fn chat_event_label(event: &ChatEvent) -> &'static str {
    match event {
        ChatEvent::TypingStatusChanged(_) => "TypingStatusChanged",
        ChatEvent::MessageAdded(_) => "MessageAdded",
        ChatEvent::MessageMetadataUpdated(_) => "MessageMetadataUpdated",
        ChatEvent::StreamStart(_) => "StreamStart",
        ChatEvent::StreamDelta(_) => "StreamDelta",
        ChatEvent::StreamReasoningDelta(_) => "StreamReasoningDelta",
        ChatEvent::StreamEnd(_) => "StreamEnd",
        ChatEvent::ToolRequest(_) => "ToolRequest",
        ChatEvent::ToolProgress(_) => "ToolProgress",
        ChatEvent::ToolExecutionCompleted(_) => "ToolExecutionCompleted",
        ChatEvent::GoalCapabilities(_) => "GoalCapabilities",
        ChatEvent::GoalChanged(_) => "GoalChanged",
        ChatEvent::GoalCompleted(_) => "GoalCompleted",
        ChatEvent::SlashCommandsChanged(_) => "SlashCommandsChanged",
        ChatEvent::TaskUpdate(_) => "TaskUpdate",
        ChatEvent::RestartRecovery { .. } => "RestartRecovery",
        ChatEvent::OperationCancelled(_) => "OperationCancelled",
        ChatEvent::RetrySequenceUpdated(_) => "RetrySequenceUpdated",
        ChatEvent::RetryAttempt(_) => "RetryAttempt",
        ChatEvent::Orchestration(_) => "Orchestration",
        ChatEvent::AgentHandoff(_) => "AgentHandoff",
        ChatEvent::ContextCompaction(_) => "ContextCompaction",
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use leptos::prelude::{GetUntracked, WithUntracked};
    use protocol::{
        AgentId, DiffContextMode, Envelope, FrameKind, HostAbsPath, HostBrowseOpenedPayload,
        HostPlatform, ListSessionsPayload, ProjectDiffScope, ProjectFileContentsPayload,
        ProjectGitDiffPayload, ProjectId, ProjectPath, ProjectRootPath, ReviewAiReviewerState,
        ReviewAiReviewerStatus, ReviewComment, ReviewCommentId, ReviewCommentSource,
        ReviewDiffSelection, ReviewEventPayload, ReviewId, ReviewStatus, StreamPath,
        TeamCompactNotifyPayload, TeamCompactStatus, TeamId, TeamMemberId,
    };
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    /// Use only by tests that want the validator state to be unprimed
    /// (e.g. seq-mismatch tests where the first frame must hit the
    /// raw FrontendSeqValidator). Most tests should call `primed_host`.
    fn host(id: &str) -> LocalHostId {
        let host = LocalHostId(id.to_owned());
        reset_inbound_seq_for_host(&host);
        host
    }

    fn primed_host(state: &AppState, id: &str) -> LocalHostId {
        let host = LocalHostId(id.to_owned());
        prime_host_for_tests(state, &host);
        host
    }

    /// Dispatch a synthetic `AgentBootstrap` so subsequent dispatches on
    /// the given agent instance stream pass the bootstrap-first check,
    /// then rewind the per-stream seq counter so the test's first
    /// envelope on that stream can use seq 0.
    fn prime_agent_stream(state: &AppState, host: &LocalHostId, stream: &StreamPath) {
        let bootstrap = protocol::AgentBootstrapPayload {
            status: protocol::AgentControlStatus::Idle,
            error: None,
            events: Vec::new(),
            latest_output: Default::default(),
            activity: protocol::AgentActivity::Idle,
            last_turn_cancelled: false,
            pending_user_questions: Vec::new(),
            pending_permission_request: None,
        };
        let env = Envelope::from_payload(stream.clone(), FrameKind::AgentBootstrap, 0, &bootstrap)
            .expect("synthetic AgentBootstrap");
        dispatch_envelope(state, host, env);
        INBOUND_SEQ.with(|v| {
            v.borrow_mut()
                .expected
                .remove(&(host.clone(), stream.clone()));
        });
    }

    fn envelope<T: serde::Serialize>(
        stream: &str,
        kind: FrameKind,
        seq: u64,
        payload: &T,
    ) -> Envelope {
        Envelope::from_payload(StreamPath(stream.to_owned()), kind, seq, payload).expect("envelope")
    }

    #[wasm_bindgen_test]
    fn heartbeat_ack_records_end_to_end_round_trip() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-heartbeat");
        let sent_at_ms = unix_time_ms().saturating_sub(42);
        state.heartbeat_pending_since_by_host.update(|pending| {
            pending.insert(host.clone(), sent_at_ms);
        });

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-heartbeat",
                FrameKind::HeartbeatAck,
                0,
                &HeartbeatPayload {
                    client_sent_at_ms: sent_at_ms,
                },
            ),
        );

        assert!(
            !state
                .heartbeat_pending_since_by_host
                .with_untracked(|pending| pending.contains_key(&host))
        );
        assert!(
            state
                .heartbeat_round_trip_ms_by_host
                .with_untracked(|round_trips| round_trips.get(&host).copied())
                .is_some_and(|round_trip_ms| round_trip_ms >= 42)
        );
    }

    #[wasm_bindgen_test]
    fn protocol_errors_surface_when_sequence_numbers_gap() {
        let state = AppState::new();
        let host = host("mobile-seq-gap");

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-seq-gap",
                FrameKind::ListSessions,
                1,
                &ListSessionsPayload::default(),
            ),
        );

        assert!(matches!(
            state.connection_statuses.get_untracked().get(&host),
            Some(ConnectionStatus::Error(message))
                if message.contains("sequence-number violation")
                    && message.contains("expected 0, got 1")
        ));
        let error = state
            .mobile_shell_error
            .get_untracked()
            .expect("shell error");
        assert_eq!(error.code, MobileAccessErrorCode::TransportFailed);
        assert!(error.message.contains("closing dispatch"));
    }

    #[wasm_bindgen_test]
    fn list_sessions_command_error_clears_loading_state() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-session-list-error");
        state.session_lists_by_host.update(|lists| {
            let mut list = SessionListLoadState::from_page(
                protocol::SessionListPageInfo {
                    scope: protocol::SessionListScope::RootSessions,
                    cursor: protocol::SessionListCursor {
                        generation: protocol::SessionListGeneration(1),
                        offset: 0,
                    },
                    limit: Some(64),
                    total_count: 100,
                    status: protocol::SessionListPageStatus::More {
                        next_cursor: protocol::SessionListCursor {
                            generation: protocol::SessionListGeneration(1),
                            offset: 64,
                        },
                    },
                },
                64,
            );
            // A user-triggered "load more" is in flight when the error arrives.
            list.loading_more = true;
            lists.insert(host.clone(), list);
        });

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-session-list-error",
                FrameKind::CommandError,
                0,
                &protocol::CommandErrorPayload {
                    workbench_reason: None,
                    context: None,
                    request_id: None,
                    stream: StreamPath("/host/mobile-session-list-error".to_owned()),
                    request_kind: FrameKind::ListSessions,
                    operation: "list_sessions".to_owned(),
                    code: protocol::CommandErrorCode::InvalidInput,
                    message: "stale session list cursor generation 1".to_owned(),
                    fatal: false,
                },
            ),
        );

        assert!(
            state
                .session_lists_by_host
                .with_untracked(|lists| lists.get(&host).is_some_and(|list| !list.loading_more)),
            "ListSessions CommandError should clear the loading-more state"
        );
        assert!(
            state.command_errors_by_host.with_untracked(|errors| errors
                .get(&host)
                .is_some_and(|message| message.contains("stale session list cursor"))),
            "ListSessions CommandError should remain user-visible"
        );
    }

    #[wasm_bindgen_test]
    fn malformed_session_list_clears_loading_state() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-session-list-parse-error");
        state.session_lists_by_host.update(|lists| {
            let mut list = SessionListLoadState::from_page(
                protocol::SessionListPageInfo {
                    scope: protocol::SessionListScope::RootSessions,
                    cursor: protocol::SessionListCursor {
                        generation: protocol::SessionListGeneration(1),
                        offset: 0,
                    },
                    limit: Some(64),
                    total_count: 100,
                    status: protocol::SessionListPageStatus::More {
                        next_cursor: protocol::SessionListCursor {
                            generation: protocol::SessionListGeneration(1),
                            offset: 64,
                        },
                    },
                },
                64,
            );
            // A user-triggered "load more" is in flight when the error arrives.
            list.loading_more = true;
            lists.insert(host.clone(), list);
        });

        dispatch_envelope(
            &state,
            &host,
            Envelope {
                stream: StreamPath("/host/mobile-session-list-parse-error".to_owned()),
                kind: FrameKind::SessionList,
                seq: 0,
                payload: serde_json::json!({
                    "sessions": null,
                    "page": {
                        "cursor": { "generation": 1, "offset": 0 },
                        "limit": 64,
                        "total_count": 100,
                        "status": { "kind": "complete" }
                    }
                }),
            },
        );

        assert!(
            state
                .session_lists_by_host
                .with_untracked(|lists| lists.get(&host).is_some_and(|list| !list.loading_more)),
            "malformed SessionList should clear the loading-more state"
        );
        assert!(matches!(
            state.connection_statuses.get_untracked().get(&host),
            Some(ConnectionStatus::Error(message))
                if message.contains("failed to parse SessionList payload")
        ));
    }

    #[wasm_bindgen_test]
    fn dispatch_project_file_and_diff_updates_host_keyed_state() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-project-foundation");
        let project_id = ProjectId("project-a".to_owned());
        let root = ProjectRootPath("/repo".to_owned());
        let path = ProjectPath {
            root: root.clone(),
            relative_path: "src/lib.rs".to_owned(),
        };
        // ProjectBootstrap is required as the first frame on a /project/ stream.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/project/project-a",
                FrameKind::ProjectBootstrap,
                0,
                &protocol::ProjectBootstrapPayload {
                    project: protocol::Project {
                        id: project_id.clone(),
                        name: "project-a".to_owned(),
                        source: protocol::ProjectSource::Standalone {
                            roots: vec![root.clone()],
                        },
                        sort_order: 0,
                    },
                    file_list: protocol::ProjectFileListPayload {
                        incremental: false,
                        roots: Vec::new(),
                    },
                    git_status: ProjectGitStatusPayload { roots: Vec::new() },
                    review_summaries: Vec::new(),
                },
            ),
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/project/project-a",
                FrameKind::ProjectFileContents,
                1,
                &ProjectFileContentsPayload {
                    path: path.clone(),
                    version: protocol::ProjectFileVersion(1),
                    contents: Some("fn main() {}".to_owned()),
                    is_binary: false,
                    missing: false,
                    binary: None,
                },
            ),
        );
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/project/project-a",
                FrameKind::ProjectGitDiff,
                2,
                &ProjectGitDiffPayload {
                    request_id: None,
                    root: root.clone(),
                    scope: ProjectDiffScope::Uncommitted,
                    revision: protocol::ProjectDiffRevision::WorkingTree,
                    path: Some("src/lib.rs".to_owned()),
                    context_mode: DiffContextMode::Hunks,
                    files: Vec::new(),
                },
            ),
        );

        assert_eq!(state.project_file_contents.get_untracked().len(), 1);
        let diff_key = ProjectDiffRef {
            local_host_id: host,
            project_id,
            root,
            scope: ProjectDiffScope::Uncommitted,
            path: Some("src/lib.rs".to_owned()),
        };
        let diff = state
            .project_diffs
            .get_untracked()
            .get(&diff_key)
            .cloned()
            .expect("diff state");
        assert!(!diff.pending);
        assert_eq!(diff.context_mode, DiffContextMode::Hunks);
    }

    #[wasm_bindgen_test]
    fn dispatch_review_snapshot_and_comment_delta() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-review-foundation");
        let review_id = ReviewId("review-a".to_owned());
        let review = protocol::Review {
            id: review_id.clone(),
            project_id: ProjectId("project-a".to_owned()),
            origin_agent_id: AgentId("agent-a".to_owned()),
            origin_session_id: protocol::SessionId("session-a".to_owned()),
            selection: ReviewDiffSelection::AllUncommitted,
            status: ReviewStatus::Draft,
            diffs: Vec::new(),
            file_snapshots: Vec::new(),
            comments: Vec::new(),
            suggestions: Vec::new(),
            ai_reviewer: ReviewAiReviewerState {
                rounds: Vec::new(),
                status: ReviewAiReviewerStatus::Idle,
                agent_id: None,
                error: None,
                scope: Default::default(),
            },
            created_at_ms: 1,
            updated_at_ms: 1,
        };

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/review/review-a",
                FrameKind::ReviewBootstrap,
                0,
                &protocol::ReviewBootstrapPayload { review },
            ),
        );
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/review/review-a",
                FrameKind::ReviewEvent,
                1,
                &ReviewEventPayload::CommentUpsert {
                    comment: ReviewComment {
                        id: ReviewCommentId("comment-a".to_owned()),
                        location: protocol::ReviewLocation {
                            root: ProjectRootPath("/repo".to_owned()),
                            relative_path: "src/lib.rs".to_owned(),
                            target: protocol::ReviewTarget::UnstagedDiff,
                            anchor: protocol::ReviewAnchor::File,
                        },
                        anchor_status: protocol::ReviewAnchorStatus::Current,
                        body: "Looks good".to_owned(),
                        source: ReviewCommentSource::User,
                        created_at_ms: 2,
                        updated_at_ms: 2,
                    },
                },
            ),
        );

        let key = ReviewRef {
            local_host_id: host,
            review_id,
        };
        let stored = state
            .reviews
            .get_untracked()
            .get(&key)
            .cloned()
            .expect("review stored");
        assert_eq!(stored.comments.len(), 1);
        assert_eq!(stored.comments[0].body, "Looks good");
    }

    #[wasm_bindgen_test]
    fn compaction_completion_preserves_active_chat_and_tap_target() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-compaction-navigation");
        let old_agent_id = AgentId("old-agent".to_owned());
        let new_agent_id = AgentId("new-agent".to_owned());

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-compaction-navigation",
                FrameKind::NewAgent,
                0,
                &protocol::NewAgentPayload {
                    owner: None,
                    tyde_permissions: Default::default(),
                    swarm_membership: None,
                    agent_id: old_agent_id.clone(),
                    name: "Old".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: protocol::BackendKind::Codex,
                    launch_profile_id: None,
                    workspace_roots: Vec::new(),
                    custom_agent_id: None,
                    team_id: None,
                    team_member_id: None,
                    project_id: None,
                    parent_agent_id: None,
                    session_id: None,
                    workflow: None,
                    created_at_ms: 1,
                    instance_stream: StreamPath("/agent/old-agent/inst".to_owned()),
                    activity_summary: Default::default(),
                    activity: protocol::AgentActivity::Idle,
                    review_recipient: false,
                },
            ),
        );
        prime_agent_stream(
            &state,
            &host,
            &StreamPath("/agent/old-agent/inst".to_owned()),
        );
        assert_eq!(
            state.active_agent.get_untracked(),
            Some(ActiveAgentRef {
                local_host_id: host.clone(),
                agent_id: old_agent_id.clone(),
            })
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/agent/old-agent/inst",
                FrameKind::AgentCompactNotify,
                0,
                &AgentCompactNotifyPayload {
                    status: AgentCompactStatus::Started,
                    switch_to: None,
                    old_agent_id: old_agent_id.clone(),
                    old_session_id: None,
                    new_agent_id: None,
                    new_session_id: None,
                    summary_preview: None,
                    message: None,
                },
            ),
        );
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-compaction-navigation",
                FrameKind::NewAgent,
                1,
                &protocol::NewAgentPayload {
                    owner: None,
                    tyde_permissions: Default::default(),
                    swarm_membership: None,
                    agent_id: new_agent_id.clone(),
                    name: "Replacement".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: protocol::BackendKind::Codex,
                    launch_profile_id: None,
                    workspace_roots: Vec::new(),
                    custom_agent_id: None,
                    team_id: None,
                    team_member_id: None,
                    project_id: None,
                    parent_agent_id: None,
                    session_id: None,
                    workflow: None,
                    created_at_ms: 2,
                    instance_stream: StreamPath("/agent/new-agent/inst".to_owned()),
                    activity_summary: Default::default(),
                    activity: protocol::AgentActivity::Idle,
                    review_recipient: false,
                },
            ),
        );
        assert_eq!(
            state.active_agent.get_untracked(),
            Some(ActiveAgentRef {
                local_host_id: host.clone(),
                agent_id: old_agent_id.clone(),
            }),
            "replacement NewAgent during compaction should not auto-open"
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/agent/old-agent/inst",
                FrameKind::AgentCompactNotify,
                1,
                &AgentCompactNotifyPayload {
                    status: AgentCompactStatus::Completed,
                    switch_to: None,
                    old_agent_id: old_agent_id.clone(),
                    old_session_id: None,
                    new_agent_id: Some(new_agent_id.clone()),
                    new_session_id: None,
                    summary_preview: Some("remembered".to_owned()),
                    message: None,
                },
            ),
        );

        assert_eq!(
            state.active_agent.get_untracked(),
            Some(ActiveAgentRef {
                local_host_id: host.clone(),
                agent_id: old_agent_id.clone(),
            }),
            "compaction completion should not auto-switch to the replacement"
        );
        let old_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: old_agent_id.clone(),
        };
        assert_eq!(
            state
                .agent_compactions
                .get_untracked()
                .get(&old_ref)
                .and_then(|payload| payload.new_agent_id.as_ref()),
            Some(&new_agent_id)
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-compaction-navigation",
                FrameKind::AgentClosed,
                2,
                &protocol::AgentClosedPayload {
                    cancelled_bootstraps: Vec::new(),
                    agent_id: old_agent_id,
                },
            ),
        );

        assert_eq!(state.active_agent.get_untracked(), None);
        assert!(
            state.agent_compactions.with_untracked(|map| map
                .get(&old_ref)
                .is_some_and(|payload| payload.new_agent_id.as_ref() == Some(&new_agent_id))),
            "closed compacted agent should retain completed payload for a toast/tap target"
        );
    }

    #[wasm_bindgen_test]
    fn dispatch_team_browse_and_compaction_foundation() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-team-browse-foundation");

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-team-browse-foundation",
                FrameKind::TeamCompactNotify,
                0,
                &TeamCompactNotifyPayload {
                    status: TeamCompactStatus::Started,
                    team_id: TeamId("team-a".to_owned()),
                    member_ids: vec![TeamMemberId("member-a".to_owned())],
                    agent_ids: vec![AgentId("agent-a".to_owned())],
                    results: vec![AgentCompactNotifyPayload {
                        status: AgentCompactStatus::Started,
                        switch_to: None,
                        old_agent_id: AgentId("agent-a".to_owned()),
                        old_session_id: None,
                        new_agent_id: None,
                        new_session_id: None,
                        summary_preview: None,
                        message: None,
                    }],
                    message: None,
                },
            ),
        );
        assert!(state.team_compactions_by_host.with_untracked(|map| {
            map.get(&host)
                .is_some_and(|teams| teams.contains_key(&TeamId("team-a".to_owned())))
        }));

        // BrowseBootstrap must be the first frame on a /browse/ stream.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/browse/browse-a",
                FrameKind::BrowseBootstrap,
                0,
                &protocol::BrowseBootstrapPayload {
                    opened: HostBrowseOpenedPayload {
                        home: HostAbsPath("/Users/mike".to_owned()),
                        root: HostAbsPath("/".to_owned()),
                        separator: '/',
                        platform: HostPlatform::Macos,
                    },
                    listing: protocol::BrowseBootstrapListing::Entries {
                        entries: protocol::HostBrowseEntriesPayload {
                            path: HostAbsPath("/".to_owned()),
                            parent: None,
                            entries: Vec::new(),
                        },
                    },
                },
            ),
        );
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/browse/browse-a",
                FrameKind::HostBrowseOpened,
                1,
                &HostBrowseOpenedPayload {
                    home: HostAbsPath("/Users/mike".to_owned()),
                    root: HostAbsPath("/".to_owned()),
                    separator: '/',
                    platform: HostPlatform::Macos,
                },
            ),
        );
        assert!(state.host_browses.with_untracked(|browses| {
            browses
                .get(&(host, StreamPath("/browse/browse-a".to_owned())))
                .and_then(|session| session.opened.as_ref())
                .is_some()
        }));
    }

    #[wasm_bindgen_test]
    fn host_bootstrap_applies_sessions_projects_and_agents() {
        let state = AppState::new();
        let host = LocalHostId("mobile-host-bootstrap".to_owned());
        reset_inbound_seq_for_host(&host);

        // Welcome at seq 0 + HostBootstrap at seq 1 carry the initial
        // host snapshot — no separate ListSessions, ProjectNotify, etc.
        // is required.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-host-bootstrap",
                FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: None,
                },
            ),
        );
        let session = protocol::SessionSummary {
            owner: None,
            id: protocol::SessionId("sess-1".to_owned()),
            backend_kind: protocol::BackendKind::Codex,
            launch_profile_id: None,
            workspace_roots: Vec::new(),
            project_id: None,
            alias: None,
            user_alias: None,
            parent_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            message_count: 0,
            token_count: None,
            resumable: true,
            compacted_from_session_id: None,
            compacted_to_session_id: None,
            compacted_at_ms: None,
            compaction_summary_preview: None,
        };
        let project = protocol::Project {
            id: ProjectId("p-1".to_owned()),
            name: "Project One".to_owned(),
            source: protocol::ProjectSource::Standalone {
                roots: vec![ProjectRootPath("/repo".to_owned())],
            },
            sort_order: 0,
        };
        let agent_payload = protocol::NewAgentPayload {
            owner: None,
            tyde_permissions: Default::default(),
            swarm_membership: None,
            agent_id: AgentId("a-1".to_owned()),
            name: "Agent One".to_owned(),
            origin: protocol::AgentOrigin::User,
            backend_kind: protocol::BackendKind::Codex,
            launch_profile_id: None,
            workspace_roots: Vec::new(),
            custom_agent_id: None,
            team_id: None,
            team_member_id: None,
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            workflow: None,
            created_at_ms: 1,
            instance_stream: StreamPath("/agent/a-1/inst".to_owned()),
            activity_summary: Default::default(),
            activity: protocol::AgentActivity::Thinking,
            review_recipient: false,
        };
        let bootstrap = settings_model::HostBootstrapPayload {
            profiles: Default::default(),
            agent_lanes: Default::default(),
            workbench_support: Default::default(),
            self_improvement: Default::default(),
            tychat: protocol::TychatStatePayload::default(),
            dots: Default::default(),
            agents_with_background_work: Vec::new(),
            settings: settings_model::HostSettings {
                workbenches: Default::default(),
                resume_previous_agents: settings_model::default_resume_previous_agents(),
                pause_swarms_on_restart: false,
                review: Default::default(),
                self_improvement: Default::default(),
                enabled_backends: vec![protocol::BackendKind::Codex],
                default_backend: Some(protocol::BackendKind::Codex),
                default_launch_profile_id: None,
                enable_mobile_connections: false,

                mobile_direct_hosting_enabled: false,
                mobile_direct_bind_addr: None,
                mobile_direct_public_origin: None,
                mobile_direct_bundle_dir: None,
                tyde_debug_mcp_enabled: false,
                tyde_agent_control_mcp_enabled: true,
                tyde_agent_control_max_depth: settings_model::default_agent_control_max_depth(),
                delegation_launch_profile_order:
                    settings_model::default_delegation_launch_profile_order(),
                complexity_tiers_enabled: false,
                backend_tier_configs: std::collections::HashMap::new(),
                background_agent_features: Default::default(),
                supervisor: Default::default(),
                usage_limits: Default::default(),
                code_intel: Default::default(),
                backend_config: std::collections::HashMap::new(),
                launch_profiles: Default::default(),
                hermes_disabled_providers: Default::default(),
                voice: Default::default(),
                tychat: Default::default(),
                chatgpt_dots_enabled: false,
            },
            settings_etag: String::new(),
            settings_schema: serde_json::Value::Null,
            configured_secrets: Vec::new(),
            mobile_access: protocol::MobileAccessStatePayload {
                connection_status: protocol::MobileConnectionStatus::Disabled,
                pairing: protocol::MobilePairingState::Idle,
                paired_devices: Vec::new(),
                direct_hosting: protocol::MobileDirectHostingStatus::Disabled,
            },
            backend_setup: protocol::BackendSetupPayload {
                backends: Vec::new(),
            },
            session_schemas: Vec::new(),
            backend_config_schemas: Vec::new(),
            backend_config_snapshots: Vec::new(),
            launch_profile_catalog: Default::default(),
            sessions: vec![session.clone()],
            session_list: protocol::SessionListPageInfo {
                scope: protocol::SessionListScope::RootSessions,
                cursor: protocol::SessionListCursor {
                    generation: protocol::SessionListGeneration(1),
                    offset: 0,
                },
                limit: Some(1),
                total_count: 1,
                status: protocol::SessionListPageStatus::Complete,
            },
            projects: vec![project.clone()],
            mcp_servers: Vec::new(),
            skills: Vec::new(),
            steering: Vec::new(),
            custom_agents: Vec::new(),
            team_preset_catalog: protocol::TeamPresetCatalog {
                role_presets: Vec::new(),
                personality_traits: Vec::new(),
                personality_presets: Vec::new(),
                team_templates: Vec::new(),
            },
            swarms: Vec::new(),
            swarm_drafts: Vec::new(),
            team_drafts: Vec::new(),
            teams: Vec::new(),
            team_members: Vec::new(),
            team_member_bindings: Vec::new(),
            project_catalog_warning: None,
            teams_store_load_error: None,
            agent_restoration_failures: Vec::new(),
            agents: vec![agent_payload.clone()],
            task_token_usages: Vec::new(),
            workflow_summaries: Vec::new(),
            workflow_diagnostics: Vec::new(),
            workflow_runs: Vec::new(),
            workflow_locations: Vec::new(),
            agents_view_preferences: None,
        };
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-host-bootstrap",
                FrameKind::HostBootstrap,
                1,
                &bootstrap,
            ),
        );

        // Session list is populated for this host without any
        // ListSessions roundtrip.
        let sessions = state.sessions.get_untracked();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary.id, session.id);
        assert_eq!(sessions[0].local_host_id, host);

        // Projects landed in the per-host list.
        let projects = state.projects.get_untracked();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project.id, project.id);

        // Agent landed in state.agents without auto-focus (the
        // HostBootstrap path must not run NewAgent's auto-open logic).
        let agents = state.agents.get_untracked();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].agent_id, agent_payload.agent_id);
        assert!(
            state.active_agent.get_untracked().is_none(),
            "HostBootstrap-delivered agent must not steal active_agent"
        );

        // Host settings landed for this host.
        let settings = state
            .host_settings_by_host
            .with_untracked(|m| m.get(&host).cloned());
        assert!(
            settings.is_some_and(|s| s.default_backend == Some(protocol::BackendKind::Codex)),
            "HostBootstrap should set host settings"
        );

        // The snapshot is the only liveness a lazy client has for an agent it
        // never opens, so a running agent must read as running straight from
        // HostBootstrap — not only after its AgentBootstrap.
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: agent_payload.agent_id.clone(),
        };
        assert!(
            state
                .agent_turn_active
                .with_untracked(|map| map.get(&agent_ref).copied().unwrap_or(false)),
            "HostBootstrap activity=Thinking must mark the agent's turn active"
        );

        // Later changes for an unattached agent arrive on the host stream.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-host-bootstrap",
                FrameKind::AgentTurnStateNotify,
                2,
                &protocol::AgentTurnStateNotifyPayload {
                    agent_id: agent_payload.agent_id.clone(),
                    activity: protocol::AgentActivity::Idle,
                },
            ),
        );
        assert!(
            !state
                .agent_turn_active
                .with_untracked(|map| map.contains_key(&agent_ref)),
            "AgentTurnStateNotify activity=Idle must settle the agent idle"
        );
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-host-bootstrap",
                FrameKind::AgentTurnStateNotify,
                3,
                &protocol::AgentTurnStateNotifyPayload {
                    agent_id: agent_payload.agent_id.clone(),
                    activity: protocol::AgentActivity::Thinking,
                },
            ),
        );
        assert!(
            state
                .agent_turn_active
                .with_untracked(|map| map.get(&agent_ref).copied().unwrap_or(false)),
            "AgentTurnStateNotify activity=Thinking must mark the agent running again"
        );
    }

    #[wasm_bindgen_test]
    fn agent_bootstrap_replays_inner_events_through_chat_reducer() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-agent-bootstrap");
        let agent_id = AgentId("a-1".to_owned());
        let instance_stream = StreamPath("/agent/a-1/inst".to_owned());

        // Register the agent so resolve_agent_ref finds it for the
        // AgentBootstrap dispatch.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-agent-bootstrap",
                FrameKind::NewAgent,
                0,
                &protocol::NewAgentPayload {
                    owner: None,
                    tyde_permissions: Default::default(),
                    swarm_membership: None,
                    agent_id: agent_id.clone(),
                    name: "Agent One".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: protocol::BackendKind::Codex,
                    launch_profile_id: None,
                    workspace_roots: Vec::new(),
                    custom_agent_id: None,
                    team_id: None,
                    team_member_id: None,
                    project_id: None,
                    parent_agent_id: None,
                    session_id: None,
                    workflow: None,
                    created_at_ms: 1,
                    instance_stream: instance_stream.clone(),
                    activity_summary: Default::default(),
                    activity: protocol::AgentActivity::Idle,
                    review_recipient: false,
                },
            ),
        );

        let agent_start = protocol::AgentStartPayload {
            owner: None,
            tyde_permissions: Default::default(),
            swarm_membership: None,
            agent_id: agent_id.clone(),
            name: "Agent One".to_owned(),
            origin: protocol::AgentOrigin::User,
            backend_kind: protocol::BackendKind::Codex,
            launch_profile_id: None,
            workspace_roots: Vec::new(),
            custom_agent_id: None,
            team_id: None,
            team_member_id: None,
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            workflow: None,
            created_at_ms: 1,
        };
        let chat_event = protocol::ChatEvent::MessageAdded(protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: None,
            timestamp: 2,
            sender: protocol::MessageSender::User,
            content: "Hello".to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        });
        let bootstrap = protocol::AgentBootstrapPayload {
            status: protocol::AgentControlStatus::Idle,
            error: None,
            events: vec![
                protocol::AgentBootstrapEvent::AgentStart(agent_start),
                protocol::AgentBootstrapEvent::ChatEvent(chat_event),
            ],
            latest_output: Default::default(),
            activity: protocol::AgentActivity::Idle,
            last_turn_cancelled: false,
            pending_user_questions: Vec::new(),
            pending_permission_request: None,
        };
        dispatch_envelope(
            &state,
            &host,
            envelope(
                instance_stream.0.as_str(),
                FrameKind::AgentBootstrap,
                0,
                &bootstrap,
            ),
        );

        // AgentStart was replayed → started=true.
        let started = state
            .agents
            .with_untracked(|agents| agents.iter().any(|a| a.agent_id == agent_id && a.started));
        assert!(
            started,
            "AgentStart inside bootstrap should mark agent started"
        );

        // ChatEvent::MessageAdded was replayed through the same reducer
        // as a live ChatEvent → chat_messages has the entry.
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id,
        };
        let msgs = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).cloned())
            .unwrap_or_default();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].message.content, "Hello");
        assert!(
            !state
                .agent_turn_active
                .with_untracked(|map| map.contains_key(&agent_ref)),
            "idle bootstrap should remain idle after replay"
        );
    }

    /// Register an agent on `host` whose `LoadAgent` instance stream is
    /// `instance_stream`, returning its `AgentRef`.
    fn register_agent(
        state: &AppState,
        host: &LocalHostId,
        host_stream: &str,
        seq: u64,
        agent_id: &str,
        instance_stream: &StreamPath,
    ) -> AgentRef {
        dispatch_envelope(
            state,
            host,
            envelope(
                host_stream,
                FrameKind::NewAgent,
                seq,
                &protocol::NewAgentPayload {
                    owner: None,
                    tyde_permissions: Default::default(),
                    swarm_membership: None,
                    agent_id: AgentId(agent_id.to_owned()),
                    name: "Agent One".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: protocol::BackendKind::Codex,
                    launch_profile_id: None,
                    workspace_roots: Vec::new(),
                    custom_agent_id: None,
                    team_id: None,
                    team_member_id: None,
                    project_id: None,
                    parent_agent_id: None,
                    session_id: None,
                    workflow: None,
                    created_at_ms: 1,
                    instance_stream: instance_stream.clone(),
                    activity_summary: Default::default(),
                    activity: protocol::AgentActivity::Idle,
                    review_recipient: false,
                },
            ),
        );
        AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId(agent_id.to_owned()),
        }
    }

    /// A `CommandError(LoadAgent)` must surface a visible error row (which
    /// retires the spinner) while keeping the pending load latch set so the
    /// auto-load effect does not retry, and leaving `agent_loaded` unset.
    #[wasm_bindgen_test]
    fn command_error_load_agent_keeps_latch_and_surfaces_error() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-load-error");
        let instance_stream = StreamPath("/agent/a-1/inst".to_owned());
        let agent_ref = register_agent(
            &state,
            &host,
            "/host/mobile-load-error",
            0,
            "a-1",
            &instance_stream,
        );

        // The chat view latched the load the moment it sent LoadAgent.
        state.agent_load_requests.update(|m| {
            m.insert(agent_ref.clone());
        });

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-load-error",
                FrameKind::CommandError,
                1,
                &CommandErrorPayload {
                    workbench_reason: None,
                    context: None,
                    request_id: None,
                    stream: instance_stream.clone(),
                    request_kind: FrameKind::LoadAgent,
                    operation: "load_agent".to_owned(),
                    code: protocol::CommandErrorCode::Conflict,
                    message: "agent already attached".to_owned(),
                    fatal: false,
                },
            ),
        );

        assert!(
            state
                .agent_load_requests
                .with_untracked(|m| m.contains(&agent_ref)),
            "load latch must stay set so the auto-load effect does not retry"
        );
        assert!(
            !state
                .agent_loaded
                .with_untracked(|m| m.contains(&agent_ref)),
            "agent_loaded must stay unset — no snapshot ever arrived"
        );
        let msgs = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).cloned())
            .unwrap_or_default();
        assert_eq!(msgs.len(), 1, "a visible error row must be surfaced");
        assert!(
            matches!(msgs[0].message.sender, protocol::MessageSender::Error),
            "error row must be tagged as an error message"
        );
        assert!(
            msgs[0].message.content.contains("agent already attached"),
            "error row must carry the server message: {}",
            msgs[0].message.content
        );
        assert!(
            state
                .command_errors_by_host
                .with_untracked(|m| m.get(&host).cloned())
                .is_none(),
            "a chat-local LoadAgent error must not also raise a host-level banner"
        );

        // A second LoadAgent error (the loop the retained latch guards
        // against would deliver more) appends one more row but never clears
        // the latch — the spinner stays gone and there is no runaway.
        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-load-error",
                FrameKind::CommandError,
                2,
                &CommandErrorPayload {
                    workbench_reason: None,
                    context: None,
                    request_id: None,
                    stream: instance_stream.clone(),
                    request_kind: FrameKind::LoadAgent,
                    operation: "load_agent".to_owned(),
                    code: protocol::CommandErrorCode::Conflict,
                    message: "agent already attached".to_owned(),
                    fatal: false,
                },
            ),
        );
        assert!(
            state
                .agent_load_requests
                .with_untracked(|m| m.contains(&agent_ref)),
            "load latch must remain set across repeated errors"
        );
    }

    /// A `CommandError(FetchSessionHistory)` keeps its existing behavior:
    /// clear the per-agent history loading flag and raise a host-level error,
    /// without pushing a chat error row.
    #[wasm_bindgen_test]
    fn command_error_fetch_session_history_clears_loading_only() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-history-error");
        let instance_stream = StreamPath("/agent/a-1/inst".to_owned());
        let agent_ref = register_agent(
            &state,
            &host,
            "/host/mobile-history-error",
            0,
            "a-1",
            &instance_stream,
        );

        state.session_history.update(|m| {
            m.insert(
                agent_ref.clone(),
                SessionHistoryState {
                    message_count: 3,
                    oldest_seq: Some(5),
                    has_more_before: true,
                    pending_request: Some(PendingSessionHistoryRequest {
                        request_id: protocol::HistoryPageRequestId("history-request".to_owned()),
                        before_seq: Some(5),
                    }),
                },
            );
        });

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-history-error",
                FrameKind::CommandError,
                1,
                &CommandErrorPayload {
                    workbench_reason: None,
                    context: None,
                    request_id: None,
                    stream: instance_stream.clone(),
                    request_kind: FrameKind::FetchSessionHistory,
                    operation: "fetch_session_history".to_owned(),
                    code: protocol::CommandErrorCode::Internal,
                    message: "history read failed".to_owned(),
                    fatal: false,
                },
            ),
        );

        let pending = state
            .session_history
            .with_untracked(|m| m.get(&agent_ref).and_then(|h| h.pending_request.clone()));
        assert_eq!(
            pending, None,
            "FetchSessionHistory error must clear the pending history request"
        );
        assert!(
            state
                .chat_messages
                .with_untracked(|m| m.get(&agent_ref).cloned())
                .unwrap_or_default()
                .is_empty(),
            "FetchSessionHistory error must not push a chat error row"
        );
        assert!(
            state
                .command_errors_by_host
                .with_untracked(|m| m.get(&host).cloned())
                .is_some(),
            "FetchSessionHistory error must still raise a host-level error"
        );
    }

    #[wasm_bindgen_test]
    fn message_metadata_updated_patches_existing_row_in_place() {
        let state = AppState::new();
        let agent_ref = AgentRef {
            local_host_id: LocalHostId("mobile-meta-host".to_owned()),
            agent_id: AgentId("a-meta".to_owned()),
        };
        let message_id = protocol::ChatMessageId("msg-meta-1".to_owned());

        let initial = protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(message_id.clone()),
            timestamp: 1,
            sender: protocol::MessageSender::Assistant {
                agent: "test-agent".to_owned(),
            },
            content: "hello world".to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        };
        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::MessageAdded(initial),
        );

        let update = protocol::MessageMetadataUpdateData {
            message_id: message_id.clone(),
            model_info: Some(protocol::ModelInfo {
                model: "gpt-test".to_owned(),
            }),
            token_usage: Some(protocol::MessageTokenUsage::request_known(
                protocol::TokenUsage {
                    input_tokens: 7,
                    output_tokens: 3,
                    total_tokens: 10,
                    cached_prompt_tokens: None,
                    cache_creation_input_tokens: None,
                    reasoning_tokens: None,
                },
            )),
            context_breakdown: None,
        };
        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::MessageMetadataUpdated(update),
        );

        let rows = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).cloned())
            .expect("agent rows");
        assert_eq!(rows.len(), 1, "metadata update must not append a row");
        assert_eq!(rows[0].message.content, "hello world", "content untouched");
        assert!(
            rows[0]
                .message
                .model_info
                .as_ref()
                .is_some_and(|m| m.model == "gpt-test"),
            "model_info patched"
        );
        assert!(
            rows[0]
                .message
                .token_usage
                .as_ref()
                .and_then(|t| t.request.known_usage())
                .is_some_and(|u| u.total_tokens == 10),
            "token_usage request scope patched"
        );
        assert!(
            rows[0].message.context_breakdown.is_none(),
            "None update fields leave existing value alone"
        );

        // A follow-up update that only carries context_breakdown must
        // not stomp on the previously-patched model_info / token_usage.
        let breakdown = protocol::ContextBreakdown {
            system_prompt_bytes: 1,
            tool_io_bytes: 2,
            conversation_history_bytes: 3,
            reasoning_bytes: 4,
            context_injection_bytes: 5,
            input_tokens: 6,
            context_window: 8000,
        };
        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::MessageMetadataUpdated(protocol::MessageMetadataUpdateData {
                message_id: message_id.clone(),
                model_info: None,
                token_usage: None,
                context_breakdown: Some(breakdown),
            }),
        );
        let rows = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).cloned())
            .expect("agent rows");
        assert!(
            rows[0]
                .message
                .model_info
                .as_ref()
                .is_some_and(|m| m.model == "gpt-test"),
            "prior model_info preserved across partial update"
        );
        assert!(
            rows[0]
                .message
                .token_usage
                .as_ref()
                .and_then(|t| t.request.known_usage())
                .is_some_and(|u| u.total_tokens == 10),
            "prior token_usage preserved across partial update"
        );
        assert!(
            rows[0]
                .message
                .context_breakdown
                .as_ref()
                .is_some_and(|c| c.context_window == 8000),
            "context_breakdown patched"
        );

        // Unknown message id is a warning, not a crash.
        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::MessageMetadataUpdated(protocol::MessageMetadataUpdateData {
                message_id: protocol::ChatMessageId("missing".to_owned()),
                model_info: None,
                token_usage: None,
                context_breakdown: None,
            }),
        );
        let rows_after = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).map(|r| r.len()).unwrap_or(0));
        assert_eq!(rows_after, 1, "unknown message id must not append a row");
    }

    #[wasm_bindgen_test]
    fn stream_end_then_metadata_updated_patches_existing_row() {
        let state = AppState::new();
        let agent_ref = AgentRef {
            local_host_id: LocalHostId("mobile-stream-meta".to_owned()),
            agent_id: AgentId("a-stream-meta".to_owned()),
        };
        let message_id = protocol::ChatMessageId("msg-stream-1".to_owned());

        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::StreamStart(protocol::StreamStartData {
                agent: "test-agent".to_owned(),
                model: Some("gpt-test".to_owned()),
            }),
        );

        let chat_message = protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(message_id.clone()),
            timestamp: 1,
            sender: protocol::MessageSender::Assistant {
                agent: "test-agent".to_owned(),
            },
            content: "streamed body".to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        };
        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::StreamEnd(protocol::StreamEndData {
                message: chat_message,
            }),
        );

        let rows_after_stream = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).map(|r| r.len()).unwrap_or(0));
        assert_eq!(rows_after_stream, 1, "StreamEnd appends one row");

        apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::MessageMetadataUpdated(protocol::MessageMetadataUpdateData {
                message_id: message_id.clone(),
                model_info: Some(protocol::ModelInfo {
                    model: "gpt-test".to_owned(),
                }),
                token_usage: Some(protocol::MessageTokenUsage::request_known(
                    protocol::TokenUsage {
                        input_tokens: 7,
                        output_tokens: 3,
                        total_tokens: 10,
                        cached_prompt_tokens: None,
                        cache_creation_input_tokens: None,
                        reasoning_tokens: None,
                    },
                )),
                context_breakdown: None,
            }),
        );

        let rows = state
            .chat_messages
            .with_untracked(|m| m.get(&agent_ref).cloned())
            .expect("agent rows");
        assert_eq!(
            rows.len(),
            1,
            "MessageMetadataUpdated must not append a row after StreamEnd"
        );
        assert_eq!(rows[0].message.content, "streamed body");
        assert!(
            rows[0]
                .message
                .model_info
                .as_ref()
                .is_some_and(|m| m.model == "gpt-test"),
            "model_info patched in place"
        );
        assert!(
            rows[0]
                .message
                .token_usage
                .as_ref()
                .and_then(|t| t.request.known_usage())
                .is_some_and(|u| u.total_tokens == 10),
            "token_usage request scope patched in place"
        );
    }

    #[wasm_bindgen_test]
    fn ordered_stream_events_render_without_client_identity_ownership() {
        let state = AppState::new();
        let agent_ref = AgentRef {
            local_host_id: LocalHostId("mobile-server-ordered-stream".to_owned()),
            agent_id: AgentId("agent".to_owned()),
        };
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamStart(protocol::StreamStartData {
                agent: "codex".to_owned(),
                model: None,
            }),
        );
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamDelta(protocol::StreamTextDeltaData {
                text: "server text".to_owned(),
            }),
        );
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamReasoningDelta(protocol::StreamTextDeltaData {
                text: "server reasoning".to_owned(),
            }),
        );

        let preview = state
            .streaming_text
            .with_untracked(|map| map.get(&agent_ref).cloned())
            .expect("server Start owns the live preview");
        assert_eq!(preview.text.get_untracked(), "server text");
        assert_eq!(preview.reasoning.get_untracked(), "server reasoning");

        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: Some(protocol::ChatMessageId("end-id".to_owned())),
                    timestamp: 1,
                    sender: protocol::MessageSender::Assistant {
                        agent: "codex".to_owned(),
                    },
                    content: "server completion".to_owned(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                },
            }),
        );

        let rows = state
            .chat_messages
            .with_untracked(|map| map.get(&agent_ref).cloned())
            .expect("authoritative completion row");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].message.content, "server completion");
        assert_eq!(
            rows[0].message.message_id,
            Some(protocol::ChatMessageId("end-id".to_owned()))
        );
        assert!(matches!(
            rows[0].message.sender,
            protocol::MessageSender::Assistant { .. }
        ));
        assert!(
            state
                .streaming_text
                .with_untracked(|map| !map.contains_key(&agent_ref))
        );
    }

    #[wasm_bindgen_test]
    fn completed_messages_are_not_rewritten_and_repeated_server_rows_match_history() {
        let state = AppState::new();
        let agent_ref = AgentRef {
            local_host_id: LocalHostId("mobile-empty-completion".to_owned()),
            agent_id: AgentId("agent".to_owned()),
        };
        let assistant_message = |id: &str, content: &str| protocol::ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: Some(protocol::ChatMessageId(id.to_owned())),
            timestamp: 1,
            sender: protocol::MessageSender::Assistant {
                agent: "codex".to_owned(),
            },
            content: content.to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        };

        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamStart(protocol::StreamStartData {
                agent: "codex".to_owned(),
                model: None,
            }),
        );
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: assistant_message("empty-item", ""),
            }),
        );

        let live_empty = state
            .chat_messages
            .with_untracked(|rows| rows.get(&agent_ref).cloned())
            .expect("empty completion row");
        assert_eq!(live_empty.len(), 1);
        assert_eq!(
            live_empty[0].message.message_id,
            Some(protocol::ChatMessageId("empty-item".to_owned()))
        );
        assert!(live_empty[0].message.content.is_empty());

        let mut replay = MobileHistoryReplay::default();
        replay.apply(
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: assistant_message("empty-history", ""),
            }),
            &agent_ref.local_host_id,
            &agent_ref,
        );
        assert_eq!(replay.rows.len(), 1);
        assert!(replay.rows[0].message.content.is_empty());

        let mut authoritative = assistant_message("authoritative", "");
        authoritative.reasoning = Some(protocol::ReasoningData {
            text: "reasoning only".to_owned(),
            tokens: None,
            signature: None,
            blob: None,
        });
        authoritative.tool_calls = vec![protocol::ToolUseData {
            tool_call_id: "tool-call".to_owned(),
            name: "tool".to_owned(),
            arguments: serde_json::json!({}),
            content_offset: None,
        }];
        authoritative.images = Some(vec![protocol::ImageData {
            media_type: "image/png".to_owned(),
            data: "image-data".to_owned(),
        }]);
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: authoritative.clone(),
            }),
        );
        let authoritative_row = state
            .chat_messages
            .with_untracked(|rows| rows.get(&agent_ref).and_then(|rows| rows.last()).cloned())
            .expect("authoritative completion row");
        assert_eq!(
            authoritative_row
                .message
                .reasoning
                .as_ref()
                .map(|value| value.text.as_str()),
            Some("reasoning only")
        );
        assert_eq!(authoritative_row.message.tool_calls.len(), 1);
        assert_eq!(
            authoritative_row.message.images.as_ref().map(Vec::len),
            Some(1)
        );

        let mut authoritative_replay = MobileHistoryReplay::default();
        authoritative_replay.apply(
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: authoritative,
            }),
            &agent_ref.local_host_id,
            &agent_ref,
        );
        assert_eq!(
            authoritative_replay.rows[0]
                .message
                .reasoning
                .as_ref()
                .map(|value| value.text.as_str()),
            Some("reasoning only")
        );
        assert_eq!(authoritative_replay.rows[0].message.tool_calls.len(), 1);
        assert_eq!(
            authoritative_replay.rows[0]
                .message
                .images
                .as_ref()
                .map(Vec::len),
            Some(1)
        );

        let original = assistant_message("message-added", "original");
        let repeated = assistant_message("message-added", "server second row");
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::MessageAdded(original.clone()),
        );
        apply_chat_event(
            &state,
            &agent_ref,
            ChatEvent::MessageAdded(repeated.clone()),
        );
        let live_rows = state
            .chat_messages
            .with_untracked(|rows| rows.get(&agent_ref).cloned())
            .expect("live rows");
        assert_eq!(
            live_rows
                .iter()
                .filter(|entry| {
                    entry.message.message_id
                        == Some(protocol::ChatMessageId("message-added".to_owned()))
                })
                .count(),
            2,
            "server rows render in order even when they carry the same metadata key"
        );
        assert_eq!(
            live_rows
                .iter()
                .filter(|entry| {
                    entry.message.message_id
                        == Some(protocol::ChatMessageId("message-added".to_owned()))
                })
                .map(|entry| entry.message.content.clone())
                .collect::<Vec<_>>(),
            vec!["original".to_owned(), "server second row".to_owned()]
        );

        let mut replay = MobileHistoryReplay::default();
        replay.apply(
            ChatEvent::MessageAdded(original),
            &agent_ref.local_host_id,
            &agent_ref,
        );
        replay.apply(
            ChatEvent::MessageAdded(repeated),
            &agent_ref.local_host_id,
            &agent_ref,
        );
        assert_eq!(replay.rows.len(), 2);
        assert_eq!(
            replay
                .rows
                .iter()
                .filter(|entry| {
                    entry.message.message_id
                        == Some(protocol::ChatMessageId("message-added".to_owned()))
                })
                .count(),
            2
        );
        assert!(
            !replay
                .rows
                .iter()
                .any(|entry| matches!(entry.message.sender, protocol::MessageSender::Error))
        );
    }

    /// The context figure on the chat header comes from the server's
    /// `AgentActivityStats`: a live frame updates it, a bootstrap replays the
    /// server's snapshot over it, a frame naming another agent is refused, and
    /// closing the agent drops it.
    #[wasm_bindgen_test]
    fn agent_activity_stats_land_live_on_bootstrap_and_leave_with_the_agent() {
        let state = AppState::new();
        let host = primed_host(&state, "mobile-activity-stats");
        let instance_stream = StreamPath("/agent/a-1/inst".to_owned());
        let agent_ref = register_agent(
            &state,
            &host,
            "/host/mobile-activity-stats",
            0,
            "a-1",
            &instance_stream,
        );
        let stats = |input_tokens: u64| protocol::AgentActivityStats {
            current_context_usage: Some(protocol::CurrentContextUsage::Known {
                input_tokens,
                context_window: 200_000,
            }),
            ..Default::default()
        };
        let reported = |state: &AppState| {
            state.agent_activity_stats.with_untracked(|m| {
                m.get(&agent_ref)
                    .and_then(|stats| stats.current_context_usage.as_ref())
                    .and_then(protocol::CurrentContextUsage::known)
            })
        };

        let bootstrap = protocol::AgentBootstrapPayload {
            status: protocol::AgentControlStatus::Idle,
            error: None,
            events: vec![protocol::AgentBootstrapEvent::AgentActivityStats(
                protocol::AgentActivityStatsPayload {
                    agent_id: AgentId("a-1".to_owned()),
                    stats: stats(120_000),
                },
            )],
            latest_output: Default::default(),
            activity: protocol::AgentActivity::Idle,
            last_turn_cancelled: false,
            pending_user_questions: Vec::new(),
            pending_permission_request: None,
        };
        dispatch_envelope(
            &state,
            &host,
            envelope(&instance_stream.0, FrameKind::AgentBootstrap, 0, &bootstrap),
        );
        assert_eq!(
            reported(&state),
            Some((120_000, 200_000)),
            "a bootstrap replays the server's snapshot"
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                &instance_stream.0,
                FrameKind::AgentActivityStats,
                1,
                &protocol::AgentActivityStatsPayload {
                    agent_id: AgentId("a-1".to_owned()),
                    stats: stats(60_000),
                },
            ),
        );
        assert_eq!(
            reported(&state),
            Some((60_000, 200_000)),
            "a live frame replaces the figure"
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                &instance_stream.0,
                FrameKind::AgentActivityStats,
                2,
                &protocol::AgentActivityStatsPayload {
                    agent_id: AgentId("someone-else".to_owned()),
                    stats: stats(1),
                },
            ),
        );
        assert_eq!(
            reported(&state),
            Some((60_000, 200_000)),
            "a frame naming another agent on this stream is refused"
        );
        assert!(
            state.agent_activity_stats.with_untracked(|m| {
                !m.contains_key(&AgentRef {
                    local_host_id: host.clone(),
                    agent_id: AgentId("someone-else".to_owned()),
                })
            }),
            "…and is not attributed to that other agent either"
        );

        dispatch_envelope(
            &state,
            &host,
            envelope(
                "/host/mobile-activity-stats",
                FrameKind::AgentClosed,
                1,
                &protocol::AgentClosedPayload {
                    cancelled_bootstraps: Vec::new(),
                    agent_id: AgentId("a-1".to_owned()),
                },
            ),
        );
        assert!(
            state
                .agent_activity_stats
                .with_untracked(|m| !m.contains_key(&agent_ref)),
            "a closed agent leaves no stale figure behind"
        );
    }
}
