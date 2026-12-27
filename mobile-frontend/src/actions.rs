use leptos::prelude::{GetUntracked, Set, Update, WithUntracked, batch};
use protocol::types::AgentCompactPayload;

use crate::bridge::{Accepted, SendRejected};
use crate::send::{SendFrameError, send_frame};
use crate::state::{
    AgentRef, AppState, HostBrowseSession, LocalHostId, ProjectDiffRef, ProjectDiffState,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SpawnChatNavigation {
    Navigate,
    Background,
}

pub async fn spawn_chat(
    state: &AppState,
    host: &LocalHostId,
    host_stream: protocol::StreamPath,
    payload: &protocol::SpawnAgentPayload,
    navigation: SpawnChatNavigation,
    custody: Option<crate::recovery::InputCustody>,
) -> Result<Accepted, SendFrameError> {
    let stream = if crate::native::is_native() {
        let stream = host_stream
            .spawn_child(uuid::Uuid::new_v4())
            .map_err(|e| SendFrameError::Encoding(e.to_string()))?;
        if navigation != SpawnChatNavigation::Background {
            let draft = custody.as_ref().and_then(|input| input.draft.as_ref());
            state
                .native_chat_destination
                .set(Some(crate::state::NativeChatDestination {
                    local_host_id: host.clone(),
                    stream: stream.clone(),
                    tab: state.active_tab.get_untracked(),
                    root_tab: state.chat_root_for_entry(),
                    draft_id: draft.map_or_else(
                        || state.chat_draft_id.get_untracked(),
                        |draft| draft.draft_id,
                    ),
                    source_agent: draft.map_or_else(
                        || state.active_agent.get_untracked(),
                        |draft| draft.agent.clone(),
                    ),
                    created_agent: None,
                    resumed_session: match &payload.params {
                        protocol::SpawnAgentParams::Resume { session_id, .. } => {
                            Some(session_id.clone())
                        }
                        _ => None,
                    },
                    source_draft: draft.map(|draft| draft.text.clone()),
                    source_edit_id: draft
                        .map_or_else(|| state.chat_edit_id.get_untracked(), |draft| draft.edit_id),
                    clears_draft_options: draft.is_some()
                        && matches!(payload.params, protocol::SpawnAgentParams::New { .. }),
                }));
        }
        stream
    } else {
        host_stream
    };
    let result = crate::send::send_frame_with_custody(
        host,
        stream.clone(),
        protocol::FrameKind::SpawnAgent,
        payload,
        custody,
    )
    .await;
    if let Ok(accepted) = &result {
        crate::recovery::hold_spawn(state, host, *accepted, payload);
    }
    if result.is_err()
        && state
            .native_chat_destination
            .get_untracked()
            .as_ref()
            .is_some_and(|target| target.local_host_id == *host && target.stream == stream)
    {
        state.native_chat_destination.set(None);
    }
    result
}

pub async fn spawn_new_chat(
    state: &AppState,
    message: String,
    images: Vec<protocol::ImageData>,
    custody: crate::recovery::InputCustody,
) -> Result<Accepted, SendFrameError> {
    let host = state
        .active_local_host_id
        .get_untracked()
        .ok_or(SendFrameError::Rejected(SendRejected::NotConnected))?;
    let host_stream = state
        .host_stream_untracked(&host)
        .ok_or(SendFrameError::Rejected(SendRejected::NotConnected))?;

    let (backend_kind, default_profile_id) =
        default_spawn_backend(state, &host, state.draft_backend_override.get_untracked())
            .ok_or_else(|| frame_preparation_error("no backend available"))?;

    let custom_agent_id = state.draft_custom_agent_id.get_untracked();
    let session_settings = state.draft_session_settings.get_untracked();

    let active_project = state.active_project.get_untracked();
    let workspace_roots: Vec<String> = if let Some(ref active) = active_project {
        state
            .projects
            .with_untracked(|projects| {
                projects
                    .iter()
                    .find(|p| {
                        p.local_host_id == active.local_host_id && p.project.id == active.project_id
                    })
                    .map(|p| {
                        p.project
                            .root_paths()
                            .into_iter()
                            .map(|root| root.0)
                            .collect()
                    })
            })
            .ok_or_else(|| frame_preparation_error("active project not found"))?
    } else {
        Vec::new()
    };

    let project_id = active_project.map(|ap| ap.project_id);

    let prompt = if message.is_empty() {
        String::new()
    } else {
        message
    };

    let payload = protocol::SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::HumanChat,
        name: None,
        custom_agent_id,
        parent_agent_id: None,
        project_id,
        params: protocol::SpawnAgentParams::New {
            workspace_roots,
            prompt,
            images: if images.is_empty() {
                None
            } else {
                Some(images)
            },
            backend_kind,
            launch_profile_id: default_profile_id,
            cost_hint: None,
            access_mode: Default::default(),
            session_settings: (!session_settings.0.is_empty()).then_some(session_settings),
        },
    };

    let accepted = spawn_chat(
        state,
        &host,
        host_stream,
        &payload,
        SpawnChatNavigation::Navigate,
        Some(custody),
    )
    .await?;

    Ok(accepted)
}

/// The backend and launch profile a new chat on `host` uses: an explicit
/// override, else the host's default launch profile, else its default or
/// first enabled backend.
pub(crate) fn default_spawn_backend(
    state: &AppState,
    host: &LocalHostId,
    backend_override: Option<protocol::BackendKind>,
) -> Option<(protocol::BackendKind, Option<protocol::LaunchProfileId>)> {
    let host_settings = state
        .host_settings_by_host
        .with_untracked(|settings| settings.get(host).cloned());
    let default_profile_id = if backend_override.is_none() {
        state
            .launch_profile_catalog_by_host
            .with_untracked(|catalogs| {
                catalogs
                    .get(host)
                    .and_then(|catalog| catalog.default_profile_id.clone())
            })
    } else {
        None
    };
    let default_profile_backend = state
        .launch_profile_catalog_by_host
        .with_untracked(|catalogs| {
            let catalog = catalogs.get(host)?;
            catalog
                .entries
                .iter()
                .find(|entry| Some(entry.id()) == default_profile_id.as_ref())
                .map(|entry| entry.backend_kind())
        });
    let backend_kind = backend_override
        .or(default_profile_backend)
        .or_else(|| host_settings.as_ref().and_then(|s| s.default_backend))
        .or_else(|| {
            host_settings
                .as_ref()
                .and_then(|s| s.enabled_backends.first().copied())
        })?;
    Some((backend_kind, default_profile_id))
}

/// Spawn a BTW / side question fork of the active agent's session. Mirrors
/// the desktop `spawn_side_question`: the result is an ordinary top-level
/// `AgentOrigin::User` agent that starts from a copy of that session's
/// history, leaving the source transcript untouched. It carries no
/// `parent_agent_id` — the server rejects a fork that names one.
/// `access_mode` is left `None` so the server applies the normal unrestricted
/// default.
pub async fn spawn_side_question(
    state: &AppState,
    prompt: String,
    images: Vec<protocol::ImageData>,
    custody: crate::recovery::InputCustody,
) -> Result<Accepted, SendFrameError> {
    let prompt = prompt.trim().to_owned();
    if prompt.is_empty() && images.is_empty() {
        return Err(frame_preparation_error("prompt or images required"));
    }

    let active = state
        .active_agent
        .get_untracked()
        .ok_or_else(|| frame_preparation_error("no active agent to fork from"))?;

    let agent_info = state
        .agents
        .with_untracked(|agents| {
            agents
                .iter()
                .find(|a| a.local_host_id == active.local_host_id && a.agent_id == active.agent_id)
                .cloned()
        })
        .ok_or_else(|| frame_preparation_error("active agent not found"))?;

    let from_session_id = agent_info
        .session_id
        .clone()
        .ok_or_else(|| frame_preparation_error("active agent has no session id yet"))?;

    let host = active.local_host_id.clone();
    let host_stream = state
        .host_stream_untracked(&host)
        .ok_or(SendFrameError::Rejected(SendRejected::NotConnected))?;

    let payload = protocol::SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::Standard,
        name: None,
        custom_agent_id: None,
        parent_agent_id: None,
        project_id: agent_info.project_id.clone(),
        params: protocol::SpawnAgentParams::Fork {
            from_session_id,
            prompt,
            images: if images.is_empty() {
                None
            } else {
                Some(images)
            },
            access_mode: None,
        },
    };

    spawn_chat(
        state,
        &host,
        host_stream,
        &payload,
        SpawnChatNavigation::Navigate,
        Some(custody),
    )
    .await
}

/// Locate the agent's `instance_stream` so an outbound frame can be sent
/// to that stream. Returns `None` if the agent is gone (e.g. closed
/// out from under us by the host).
fn agent_instance_stream(state: &AppState, agent_ref: &AgentRef) -> Option<protocol::StreamPath> {
    state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|a| {
                a.local_host_id == agent_ref.local_host_id && a.agent_id == agent_ref.agent_id
            })
            .map(|a| a.instance_stream.clone())
    })
}

/// Allows (`true`) or denies the agent's pending request. The card stays until
/// the server says the request is settled.
pub async fn decide_permission_request(
    state: &AppState,
    agent_ref: &AgentRef,
    request: &protocol::AgentTydePermissionRequest,
    allow: bool,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("This chat is closed")?;
    let host = &agent_ref.local_host_id;
    if allow {
        send_action(
            host,
            stream,
            protocol::FrameKind::SetAgentTydePermissions,
            &protocol::SetAgentTydePermissionsPayload {
                access: request.access,
                request_id: Some(request.id),
            },
        )
        .await
    } else {
        send_action(
            host,
            stream,
            protocol::FrameKind::DenyAgentTydePermissionRequest,
            &protocol::DenyAgentTydePermissionRequestPayload { id: request.id },
        )
        .await
    }
}

fn host_stream(state: &AppState, host: &LocalHostId) -> Result<protocol::StreamPath, String> {
    state
        .host_stream_untracked(host)
        .ok_or("no host stream".to_owned())
}

fn frame_preparation_error(message: impl Into<String>) -> SendFrameError {
    SendFrameError::Encoding(message.into())
}

async fn send_action<T: serde::Serialize>(
    host: &LocalHostId,
    stream: protocol::StreamPath,
    kind: protocol::FrameKind,
    payload: &T,
) -> Result<(), String> {
    send_frame(host, stream, kind, payload)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub async fn send_host_action<T: serde::Serialize>(
    state: &AppState,
    host: &LocalHostId,
    kind: protocol::FrameKind,
    payload: &T,
) -> Result<(), String> {
    send_action(host, host_stream(state, host)?, kind, payload).await
}

pub async fn load_agent(state: &AppState, agent_ref: &AgentRef) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::LoadAgent,
        &protocol::LoadAgentPayload {},
    )
    .await
}

pub fn project_stream(project_id: &protocol::ProjectId) -> protocol::StreamPath {
    protocol::StreamPath(format!("/project/{}", project_id.0))
}

pub fn review_stream(review_id: &protocol::ReviewId) -> protocol::StreamPath {
    protocol::StreamPath(format!("/review/{}", review_id.0))
}

fn new_browse_stream() -> protocol::StreamPath {
    protocol::StreamPath(format!(
        "/browse/mobile-{}",
        js_sys::Math::random().to_string().replace("0.", "")
    ))
}

/// Rename an agent. The server echoes back an `AgentRenamed` event
/// which the dispatcher consumes — the UI doesn't need to optimistically
/// update local state.
pub async fn rename_agent(
    state: &AppState,
    agent_ref: &AgentRef,
    new_name: String,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    let payload = protocol::SetAgentNamePayload { name: new_name };
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::SetAgentName,
        &payload,
    )
    .await
}

/// Push edited session settings to a live agent. The server validates them,
/// applies them, and echoes the effective `SessionSettings` back, which the
/// dispatcher stores — the client never computes effective settings itself.
pub async fn set_session_settings(
    state: &AppState,
    agent_ref: &AgentRef,
    values: protocol::SessionSettingsValues,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    let payload = protocol::SetSessionSettingsPayload { values };
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::SetSessionSettings,
        &payload,
    )
    .await
}

/// Close (but don't delete) an agent. Server replies with `AgentClosed`,
/// which the dispatcher consumes and clears UI state.
pub async fn close_agent(state: &AppState, agent_ref: &AgentRef) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::CloseAgent,
        &protocol::CloseAgentPayload {},
    )
    .await
}

/// Cancel a queued (not-yet-sent) message. Server replies with
/// `QueuedMessages` which the dispatcher consumes to update the queue.
pub async fn cancel_queued_message(
    state: &AppState,
    agent_ref: &AgentRef,
    id: protocol::QueuedMessageId,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::CancelQueuedMessage,
        &protocol::CancelQueuedMessagePayload { id },
    )
    .await
}

pub async fn edit_queued_message(
    state: &AppState,
    agent_ref: &AgentRef,
    payload: protocol::EditQueuedMessagePayload,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::EditQueuedMessage,
        &payload,
    )
    .await
}

pub async fn send_queued_message_now(
    state: &AppState,
    agent_ref: &AgentRef,
    id: protocol::QueuedMessageId,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::SendQueuedMessageNow,
        &protocol::SendQueuedMessageNowPayload { id },
    )
    .await
}

pub async fn interrupt_agent(state: &AppState, agent_ref: &AgentRef) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::Interrupt,
        &protocol::InterruptPayload {},
    )
    .await
}

pub async fn compact_agent(
    state: &AppState,
    agent_ref: &AgentRef,
    summary_prompt: Option<String>,
    max_summary_bytes: Option<u32>,
) -> Result<(), String> {
    let stream = agent_instance_stream(state, agent_ref).ok_or("agent not found")?;
    send_action(
        &agent_ref.local_host_id,
        stream,
        protocol::FrameKind::AgentCompact,
        &AgentCompactPayload {
            summary_prompt,
            max_summary_bytes,
        },
    )
    .await
}

/// Select (open) a project: make it the active project and notify the host so
/// the server can warm code intelligence and restore recent history. This is the
/// one central project-open path for mobile, so every selection route flows
/// through it. Home/none must not route here. Duplicate sends on re-selection
/// are fine — the server owns idempotency.
pub fn select_project(state: &AppState, project: crate::state::ActiveProjectRef) {
    state.active_project.set(Some(project.clone()));
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = send_frame(
            &project.local_host_id,
            project_stream(&project.project_id),
            protocol::FrameKind::ProjectAccessed,
            &protocol::ProjectAccessedPayload::default(),
        )
        .await
        {
            log::error!("failed to send ProjectAccessed: {error}");
        }
    });
}

/// Clear the active project so the next spawn goes out unscoped. "No project"
/// is a real answer on mobile, not the absence of one: a quick question that
/// should not be rooted in any workspace is the common case on a phone.
pub fn clear_active_project(state: &AppState) {
    state.active_project.set(None);
}

/// Start a new chat by asking which project it belongs to. Every new-chat
/// affordance routes here so the question is asked exactly once, in one place,
/// and no surface can quietly spawn into whatever project happened to be
/// selected last.
pub fn begin_new_chat(state: &AppState) {
    state.project_picker_open.set(true);
}

pub(crate) fn open_project_chat(state: &AppState, project: crate::state::ActiveProjectRef) {
    batch(|| {
        state.active_project.set(Some(project));
        open_new_chat(state);
    });
}

/// Open the composer for a chat that has no agent yet. Called once the project
/// question is answered; `spawn_new_chat` reads `active_project` when the first
/// message is actually sent.
pub fn open_new_chat(state: &AppState) {
    batch(|| {
        state.chat_draft_id.set(uuid::Uuid::new_v4());
        state.project_picker_open.set(false);
        state.show_new_chat();
        state.set_chat_input(String::new());
        state.chat_images.set(Vec::new());
        state.chat_compress_images.set(true);
    });
}

pub async fn request_project_file(
    project: &crate::state::ActiveProjectRef,
    path: protocol::ProjectPath,
) -> Result<(), String> {
    send_action(
        &project.local_host_id,
        project_stream(&project.project_id),
        protocol::FrameKind::ProjectReadFile,
        &protocol::ProjectReadFilePayload { path },
    )
    .await
}

pub async fn request_project_diff(
    state: &AppState,
    project: &crate::state::ActiveProjectRef,
    root: protocol::ProjectRootPath,
    scope: protocol::ProjectDiffScope,
    path: Option<String>,
    context_mode: protocol::DiffContextMode,
) -> Result<(), String> {
    let key = ProjectDiffRef {
        local_host_id: project.local_host_id.clone(),
        project_id: project.project_id.clone(),
        root: root.clone(),
        scope,
        path: path.clone(),
    };
    let previous = state
        .project_diffs
        .with_untracked(|diffs| diffs.get(&key).cloned());
    state.project_diffs.update(|diffs| {
        diffs.insert(
            key,
            ProjectDiffState::for_request(
                previous.as_ref(),
                root.clone(),
                scope,
                path.clone(),
                context_mode,
            ),
        );
    });

    send_action(
        &project.local_host_id,
        project_stream(&project.project_id),
        protocol::FrameKind::ProjectReadDiff,
        &protocol::ProjectReadDiffPayload {
            request_id: None,
            root,
            scope,
            revision: protocol::ProjectDiffRevision::WorkingTree,
            path,
            context_mode,
            out_of_band: false,
        },
    )
    .await
}

pub async fn subscribe_review(
    state: &AppState,
    host: &LocalHostId,
    review_id: protocol::ReviewId,
) -> Result<(), String> {
    let stream = review_stream(&review_id);
    // Admit first; only record the stream once the subscribe is queued locally.
    // Registering before admission would latch "already subscribed" after a
    // rejection, blocking the subscribe Effect from ever retrying.
    send_action(
        host,
        stream.clone(),
        protocol::FrameKind::ReviewSubscribe,
        // Mobile renders diffs from the project diff pipeline, never from
        // `review.diffs`, so subscribe lightweight (redacts bootstrap +
        // later Snapshot/Cleared diffs; comment/suggestion state is kept).
        &protocol::ReviewSubscribePayload {
            include_diffs: false,
        },
    )
    .await?;
    state.review_streams.update(|streams| {
        streams.insert(
            crate::state::ReviewRef {
                local_host_id: host.clone(),
                review_id,
            },
            stream,
        );
    });
    Ok(())
}

pub async fn send_review_action(
    state: &AppState,
    host: &LocalHostId,
    review_id: protocol::ReviewId,
    action: protocol::ReviewActionPayload,
) -> Result<(), String> {
    let stream = state
        .review_streams
        .with_untracked(|streams| {
            streams
                .get(&crate::state::ReviewRef {
                    local_host_id: host.clone(),
                    review_id: review_id.clone(),
                })
                .cloned()
        })
        .unwrap_or_else(|| review_stream(&review_id));
    send_action(host, stream, protocol::FrameKind::ReviewAction, &action).await
}

pub async fn swarm_command(
    state: &AppState,
    host: &LocalHostId,
    command: protocol::SwarmCommandPayload,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::SwarmCommand,
        &command,
    )
    .await
}

pub async fn create_team(
    state: &AppState,
    host: &LocalHostId,
    name: String,
    manager: protocol::TeamMemberCreateSpec,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamCreate,
        &protocol::TeamCreatePayload { name, manager },
    )
    .await
}

pub async fn rename_team(
    state: &AppState,
    host: &LocalHostId,
    id: protocol::TeamId,
    name: String,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamRename,
        &protocol::TeamRenamePayload { id, name },
    )
    .await
}

pub async fn delete_team(
    state: &AppState,
    host: &LocalHostId,
    id: protocol::TeamId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDelete,
        &protocol::TeamDeletePayload { id },
    )
    .await
}

pub async fn set_team_manager(
    state: &AppState,
    host: &LocalHostId,
    team_id: protocol::TeamId,
    new_manager_member_id: protocol::TeamMemberId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamSetManager,
        &protocol::TeamSetManagerPayload {
            team_id,
            new_manager_member_id,
        },
    )
    .await
}

pub async fn create_team_member(
    state: &AppState,
    host: &LocalHostId,
    team_id: protocol::TeamId,
    member: protocol::TeamMemberCreateSpec,
    session_id: Option<protocol::SessionId>,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamMemberCreate,
        &protocol::TeamMemberCreatePayload {
            team_id,
            member,
            session_id,
        },
    )
    .await
}

pub async fn update_team_member(
    state: &AppState,
    host: &LocalHostId,
    payload: protocol::TeamMemberUpdatePayload,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamMemberUpdate,
        &payload,
    )
    .await
}

pub async fn delete_team_member(
    state: &AppState,
    host: &LocalHostId,
    id: protocol::TeamMemberId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamMemberDelete,
        &protocol::TeamMemberDeletePayload { id },
    )
    .await
}

pub async fn activate_team_member(
    state: &AppState,
    host: &LocalHostId,
    member_id: protocol::TeamMemberId,
    prompt: Option<String>,
    images: Option<Vec<protocol::ImageData>>,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamMemberActivate,
        &protocol::TeamMemberActivatePayload {
            member_id,
            prompt,
            images,
        },
    )
    .await
}

pub async fn compact_team(
    state: &AppState,
    host: &LocalHostId,
    team_id: protocol::TeamId,
    summary_prompt: Option<String>,
    max_summary_bytes: Option<u32>,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamCompact,
        &protocol::TeamCompactPayload {
            team_id,
            summary_prompt,
            max_summary_bytes,
        },
    )
    .await
}

pub async fn shuffle_team_member(
    state: &AppState,
    host: &LocalHostId,
    team_id: protocol::TeamId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamMemberShuffle,
        &protocol::TeamMemberShufflePayload { team_id },
    )
    .await
}

pub async fn create_team_draft(
    state: &AppState,
    host: &LocalHostId,
    template_id: Option<protocol::TeamTemplateId>,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftCreate,
        &protocol::TeamDraftCreatePayload { template_id },
    )
    .await
}

pub async fn update_team_draft(
    state: &AppState,
    host: &LocalHostId,
    update: protocol::TeamDraftUpdatePayload,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftUpdate,
        &update,
    )
    .await
}

pub async fn shuffle_team_draft(
    state: &AppState,
    host: &LocalHostId,
    payload: protocol::TeamDraftShufflePayload,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftShuffle,
        &payload,
    )
    .await
}

pub async fn apply_team_draft_template(
    state: &AppState,
    host: &LocalHostId,
    draft_id: protocol::TeamDraftId,
    template_id: protocol::TeamTemplateId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftApplyTemplate,
        &protocol::TeamDraftApplyTemplatePayload {
            draft_id,
            template_id,
        },
    )
    .await
}

pub async fn commit_team_draft(
    state: &AppState,
    host: &LocalHostId,
    draft_id: protocol::TeamDraftId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftCommit,
        &protocol::TeamDraftCommitPayload { draft_id },
    )
    .await
}

pub async fn discard_team_draft(
    state: &AppState,
    host: &LocalHostId,
    draft_id: protocol::TeamDraftId,
) -> Result<(), String> {
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::TeamDraftDiscard,
        &protocol::TeamDraftDiscardPayload { draft_id },
    )
    .await
}

pub async fn start_host_browse(
    state: &AppState,
    host: &LocalHostId,
    initial: protocol::HostBrowseInitial,
    include_hidden: bool,
) -> Result<protocol::StreamPath, String> {
    let browse_stream = new_browse_stream();
    state.host_browses.update(|browses| {
        browses.insert(
            (host.clone(), browse_stream.clone()),
            HostBrowseSession {
                local_host_id: host.clone(),
                stream: browse_stream.clone(),
                opened: None,
                entries_by_path: Default::default(),
                latest_error: None,
            },
        );
    });
    send_action(
        host,
        host_stream(state, host)?,
        protocol::FrameKind::HostBrowseStart,
        &protocol::HostBrowseStartPayload {
            browse_stream: browse_stream.clone(),
            initial,
            include_hidden,
        },
    )
    .await?;
    Ok(browse_stream)
}

pub async fn list_host_browse_path(
    host: &LocalHostId,
    browse_stream: protocol::StreamPath,
    path: protocol::HostAbsPath,
    include_hidden: bool,
) -> Result<(), String> {
    send_action(
        host,
        browse_stream,
        protocol::FrameKind::HostBrowseList,
        &protocol::HostBrowseListPayload {
            path,
            include_hidden,
        },
    )
    .await
}

pub async fn close_host_browse(
    state: &AppState,
    host: &LocalHostId,
    browse_stream: protocol::StreamPath,
) -> Result<(), String> {
    send_action(
        host,
        browse_stream.clone(),
        protocol::FrameKind::HostBrowseClose,
        &protocol::HostBrowseClosePayload::default(),
    )
    .await?;
    state.host_browses.update(|browses| {
        browses.remove(&(host.clone(), browse_stream));
    });
    Ok(())
}

/// Hands this device's current push subscription to `host`.
///
/// Called on every connect, not just when the user first enables
/// notifications: push services rotate subscriptions, and `pushsubscriptionchange`
/// is not reliably delivered on iOS, so re-sending what the browser currently
/// holds is what keeps the host's copy correct.
pub async fn deliver_push_subscription(state: &AppState, host: LocalHostId) {
    let subscription = match crate::push::current_subscription().await {
        Ok(Some(subscription)) => subscription,
        Ok(None) => {
            if crate::push::availability() == crate::push::PushAvailability::Granted {
                log::warn!(
                    "notification permission is granted but this device holds no push \
                     subscription; hosts cannot notify it until it subscribes again"
                );
            }
            return;
        }
        Err(message) => {
            log::error!("failed to read push subscription: {message}");
            state.set_command_error(&host, format!("Notifications unavailable: {message}"));
            return;
        }
    };
    send_push_subscribe(state, &host, subscription).await;
}

async fn send_push_subscribe(
    state: &AppState,
    host: &LocalHostId,
    subscription: protocol::MobilePushSubscription,
) {
    let Some(host_stream) = state.host_stream_untracked(host) else {
        return;
    };
    let payload = protocol::MobilePushSubscribePayload { subscription };
    if let Err(error) = send_frame(
        host,
        host_stream,
        protocol::FrameKind::MobilePushSubscribe,
        &payload,
    )
    .await
    {
        log::error!("failed to register push subscription with host: {error}");
        state.set_command_error(host, format!("Could not enable notifications: {error}"));
    }
}

/// Subscribes this device and registers it with every connected host. Must run
/// from a user gesture so the permission prompt is allowed.
pub async fn enable_push_notifications(state: &AppState) -> Result<(), String> {
    let subscription = crate::push::enable().await?;
    let hosts = state.bootstrapped_host_ids_untracked();
    if hosts.is_empty() {
        return Err("Connect to a host before enabling notifications.".to_owned());
    }
    for host in hosts {
        send_push_subscribe(state, &host, subscription.clone()).await;
    }
    Ok(())
}

/// Unsubscribes locally and tells every connected host to forget this device.
pub async fn disable_push_notifications(state: &AppState) -> Result<(), String> {
    for host in state.bootstrapped_host_ids_untracked() {
        let Some(host_stream) = state.host_stream_untracked(&host) else {
            continue;
        };
        if let Err(error) = send_frame(
            &host,
            host_stream,
            protocol::FrameKind::MobilePushUnsubscribe,
            &protocol::MobilePushUnsubscribePayload {},
        )
        .await
        {
            log::error!("failed to unregister push subscription with host: {error}");
        }
    }
    crate::push::disable().await
}

/// The reconnect sheet retains its explicit host and leaves the workspace mounted.
pub fn native_sign_in_and_reconnect(
    state: AppState,
    host: LocalHostId,
    provider: crate::bridge::AuthProvider,
) {
    if state
        .native_auth_recovery
        .with_untracked(|pending| pending.as_ref().is_some_and(|pending| pending.busy()))
    {
        return;
    }
    state
        .native_auth_recovery
        .set(Some(crate::state::NativeAuthRecovery {
            local_host_id: host.clone(),
            auth: protocol::MobileServiceAuthState::Authenticating,
        }));
    wasm_bindgen_futures::spawn_local(async move {
        let auth = crate::bridge::native_sign_in(provider).await;
        finish_native_auth_reconnect(&state, host, auth).await;
    });
}

pub fn native_retry_auth_and_reconnect(state: AppState) {
    let Some(pending) = state.native_auth_recovery.get_untracked() else {
        return;
    };
    if pending.busy() {
        return;
    }
    state
        .native_auth_recovery
        .set(Some(crate::state::NativeAuthRecovery {
            local_host_id: pending.local_host_id.clone(),
            auth: protocol::MobileServiceAuthState::Authenticating,
        }));
    wasm_bindgen_futures::spawn_local(async move {
        let auth = crate::bridge::probe_managed_auth().await;
        finish_native_auth_reconnect(&state, pending.local_host_id, auth).await;
    });
}

async fn finish_native_auth_reconnect(
    state: &AppState,
    host: LocalHostId,
    auth: protocol::MobileServiceAuthState,
) {
    let auth = match auth {
        protocol::MobileServiceAuthState::Idle
        | protocol::MobileServiceAuthState::Authenticating => {
            protocol::MobileServiceAuthState::AuthFailed {
                message: "Native authentication did not finish".into(),
            }
        }
        result => result,
    };
    if matches!(auth, protocol::MobileServiceAuthState::Authenticated { .. }) {
        state.native_auth_recovery.set(None);
        if let Err(message) = crate::bridge::connect_paired_host(&host).await {
            log::error!("native sign-in connection startup failed: {message}");
        }
    } else {
        state
            .native_auth_recovery
            .set(Some(crate::state::NativeAuthRecovery {
                local_host_id: host,
                auth,
            }));
    }
}

pub async fn board_command(
    state: &AppState,
    host: &LocalHostId,
    command: &protocol::BoardCommandPayload,
) -> Result<(), String> {
    let stream = state
        .host_stream_untracked(host)
        .ok_or("Host is not connected")?;
    send_frame(host, stream, protocol::FrameKind::BoardCommand, command)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}
