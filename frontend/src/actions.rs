use leptos::prelude::{GetUntracked, Set, Update, With, WithUntracked};
use wasm_bindgen_futures::spawn_local;

use crate::send::send_frame;
use crate::state::{
    ActiveAgentRef, ActiveProjectRef, AppState, ComposerHandle, FileResourceKey, OpenTarget,
    PaneId, PendingFileNavigation, PendingFileOpen, PendingOpenDestination, SidebarTab, TabContent,
    TabId,
};

use protocol::{
    AgentGroupId, BackendKind, ByteRange, CodeIntelCancelReferencesPayload,
    CodeIntelFindReferencesPayload, CodeIntelHoverPayload, CodeIntelNavigatePayload,
    CodeIntelSetVisibleRangePayload, CodeIntelSubscribeFilePayload, CompactionAvailabilityReason,
    CustomAgentId, FrameKind, GitBranchName, ImageData, LaunchProfile, LaunchProfileEntry,
    ProjectDeletePayload, ProjectDeleteRootPayload, ProjectFileVersion, ProjectId,
    ProjectOpenPathAction, ProjectOpenPathPayload, ProjectPath, ProjectReadFilePayload,
    ProjectRenamePayload, ProjectReorderPayload, ProjectReorderScope, ProjectRootPath,
    ProjectSearchCancelPayload, ProjectSearchPayload, RequestedCompactionAvailability, SessionId,
    SessionSettingsValues, SetSessionSettingsPayload, SpawnAgentParams, SpawnAgentPayload,
    StreamPath, WorkbenchCreatePayload, WorkbenchRemovePayload,
};

/// Resume a session on the given host. Synchronously switches the active
/// project context (so the resulting `NewAgent` event lands in the user's
/// current view, upgrading the fresh "New Chat" tab into the resumed chat)
/// and then sends the `SpawnAgent::Resume` frame. Sessions without a
/// `project_id` drop the user to the global/home view.
///
/// Shared by `SessionsPanel` and by team manager/report opens so the
/// project-switch step never gets skipped.
pub fn resume_session(
    state: &AppState,
    host_id: String,
    backend_kind: BackendKind,
    session_id: SessionId,
    project_id: Option<ProjectId>,
) {
    resume_session_with_parent(state, host_id, backend_kind, session_id, project_id, None);
}

pub fn resume_session_with_parent(
    state: &AppState,
    host_id: String,
    backend_kind: BackendKind,
    session_id: SessionId,
    project_id: Option<ProjectId>,
    parent_agent_id: Option<protocol::AgentId>,
) {
    if open_existing_session_agent(
        state,
        &host_id,
        backend_kind,
        &session_id,
        project_id.clone(),
    ) {
        return;
    }

    let target_project = project_id.map(|pid| ActiveProjectRef {
        host_id: host_id.clone(),
        project_id: pid,
    });
    state.switch_active_project(target_project);
    // An explicit New Chat outranks a restore still waiting on its host.
    state.retire_pending_restores();
    state.open_tab(TabContent::empty_chat(), "New Chat".to_owned(), true);
    let error_notice = state.composer_untracked().error;
    let state = state.clone();
    spawn_local(async move {
        // Both failure paths must be USER-visible: a silent failure here
        // strands the just-opened draft tab as a chat that never loads,
        // which reads as "history is broken" (live-reported during the
        // beta.59 voice QA disconnects).
        let Some(host_stream) = state.host_stream_untracked(&host_id) else {
            log::error!("resume_session: host stream missing for {host_id}");
            error_notice.set(Some(format!(
                "Tyde could not load the session because host “{host_id}” is not \
                 connected. Reconnect and pick the session again."
            )));
            return;
        };
        let payload = SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::Standard,
            name: None,
            custom_agent_id: None,
            parent_agent_id,
            project_id: None,
            params: SpawnAgentParams::Resume {
                session_id,
                prompt: None,
            },
        };
        if let Err(error) = crate::send::send_frame_unreported(
            &host_id,
            host_stream,
            FrameKind::SpawnAgent,
            &payload,
        )
        .await
        {
            log::error!("failed to send SpawnAgent (resume): {error}");
            error_notice.set(Some(format!(
                "Tyde could not load the session from host “{host_id}”: {error}. \
                 Reconnect and pick the session again."
            )));
        }
    });
}

fn open_existing_session_agent(
    state: &AppState,
    host_id: &str,
    backend_kind: BackendKind,
    session_id: &SessionId,
    project_id: Option<ProjectId>,
) -> bool {
    let existing = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|agent| {
                agent.host_id == host_id
                    && agent.backend_kind == backend_kind
                    && agent.session_id.as_ref() == Some(session_id)
                    && agent.fatal_error.is_none()
            })
            .cloned()
    });
    let Some(agent) = existing else {
        return false;
    };

    let target_project = project_id.map(|pid| ActiveProjectRef {
        host_id: host_id.to_owned(),
        project_id: pid,
    });
    state.switch_active_project(target_project);
    state.open_tab(
        TabContent::chat_with_agent(ActiveAgentRef {
            host_id: host_id.to_owned(),
            agent_id: agent.agent_id,
        }),
        agent.name,
        true,
    );
    true
}

pub fn begin_new_chat(state: &AppState, backend_override: Option<BackendKind>) {
    match backend_override {
        Some(backend) => begin_new_chat_with(state, Some(backend), None),
        None => begin_new_chat_default(state),
    }
}

/// Begin a new chat from the primary "New Chat" button. If the current chat
/// context host's server-owned catalog names a `default_profile_id` that
/// resolves to an exact ready entry, start from that profile (backend +
/// settings come straight from the server). An unavailable or missing default
/// keeps its exact id so the server rejects the launch visibly, rather than
/// silently selecting another profile.
pub fn begin_new_chat_default(state: &AppState) {
    begin_default_chat_on(state, state.chat_context_host_id_untracked());
}

/// The default launch selection of [`begin_new_chat_default`], bound to an
/// explicit `selection_host` rather than the inferred chat context.
fn begin_default_chat_on(state: &AppState, selection_host: Option<String>) {
    if let Some(host_id) = selection_host.as_ref() {
        let default_selection = state.launch_profile_catalog.with_untracked(|catalogs| {
            let catalog = catalogs.get(host_id)?;
            let default_id = catalog.default_profile_id.as_ref()?;
            let entry = catalog
                .entries
                .iter()
                .find(|entry| entry.id() == default_id);
            Some((default_id.clone(), entry.cloned()))
        });
        if let Some((default_id, entry)) = default_selection {
            match entry {
                Some(LaunchProfileEntry::Ready { profile }) => {
                    begin_new_chat_with_profile(state, profile, None, selection_host);
                }
                entry => {
                    begin_chat_on(
                        state,
                        entry.as_ref().map(LaunchProfileEntry::backend_kind),
                        None,
                        selection_host,
                    );
                    state
                        .composer_untracked()
                        .launch_profile_id
                        .set(Some(default_id));
                }
            }
            return;
        }
    }
    begin_chat_on(state, None, None, selection_host);
}

pub fn begin_new_chat_with(
    state: &AppState,
    backend_override: Option<BackendKind>,
    custom_agent_id: Option<CustomAgentId>,
) {
    // Bind the choice to the host it is being made against, captured before the
    // new tab opens and moves the chat context.
    begin_chat_on(
        state,
        backend_override,
        custom_agent_id,
        state.chat_context_host_id_untracked(),
    );
}

/// The Home role a no-project chat on `selection_host` starts with.
fn home_custom_agent(state: &AppState, selection_host: Option<&String>) -> Option<CustomAgentId> {
    if state.active_project_ref_untracked().is_some() {
        return None;
    }
    state
        .launch_profile_catalog
        .with_untracked(|catalogs| catalogs.get(selection_host?)?.home_custom_agent_id.clone())
}

fn begin_chat_on(
    state: &AppState,
    backend_override: Option<BackendKind>,
    custom_agent_id: Option<CustomAgentId>,
    selection_host: Option<String>,
) {
    // Opening (and activating) the new chat tab drives `active_agent` to None
    // via the Memo derived from `center_zone`.
    // An explicit New Chat outranks a restore still waiting on its host.
    state.retire_pending_restores();
    let Some(tab) = state.open_tab(TabContent::empty_chat(), "New Chat".to_string(), true) else {
        return;
    };
    // The selection belongs to the tab just opened, so it is written after the
    // open rather than before it.
    let composer = state.composer_for(tab);
    composer.clear_selection();
    composer.backend_override.set(backend_override);
    composer
        .custom_agent_id
        .set(custom_agent_id.or_else(|| home_custom_agent(state, selection_host.as_ref())));
    composer.launch_profile_id.set(None);
    composer.selection_host.set(selection_host);
    composer
        .session_settings
        .set(SessionSettingsValues::default());
    composer.session_settings_dirty.set(false);
}

/// Begin a new chat on `selection_host` from a server-provided ready launch
/// profile. The profile carries the authoritative backend and session
/// settings, so we set the draft directly from it — never by parsing the id.
/// `custom_agent_id` composes a custom agent on top of the selected profile.
pub fn begin_new_chat_with_profile(
    state: &AppState,
    profile: LaunchProfile,
    custom_agent_id: Option<CustomAgentId>,
    selection_host: Option<String>,
) {
    let custom_agent_id =
        custom_agent_id.or_else(|| home_custom_agent(state, selection_host.as_ref()));
    begin_profile_chat(state, profile, custom_agent_id, selection_host, None);
}

pub(crate) fn begin_new_chat_with_profile_in_project(
    state: &AppState,
    profile: LaunchProfile,
    custom_agent_id: Option<CustomAgentId>,
    project: ActiveProjectRef,
    group_id: Option<AgentGroupId>,
) {
    if state.active_project_ref_untracked().as_ref() != Some(&project) {
        state.switch_active_project(Some(project.clone()));
    }
    begin_profile_chat(
        state,
        profile,
        custom_agent_id,
        Some(project.host_id),
        group_id,
    );
}

/// Make `host_id` the host that no-project chats open on, persisting it in the
/// configured-host store.
pub(crate) async fn select_new_chat_host(state: &AppState, host_id: &str) -> Result<(), String> {
    if state.selected_host_id.get_untracked().as_deref() == Some(host_id) {
        return Ok(());
    }
    let store = crate::bridge::set_selected_host(crate::bridge::SetSelectedHostRequest {
        host_id: Some(host_id.to_owned()),
    })
    .await?;
    state.configured_hosts.set(store.hosts);
    state.selected_host_id.set(store.selected_host_id);
    Ok(())
}

pub(crate) async fn begin_new_chat_with_profile_at_home(
    state: &AppState,
    profile: LaunchProfile,
    custom_agent_id: Option<CustomAgentId>,
    host_id: String,
    group_id: Option<AgentGroupId>,
) -> Result<(), String> {
    select_new_chat_host(state, &host_id).await?;
    state.switch_active_project(None);
    begin_profile_chat(state, profile, custom_agent_id, Some(host_id), group_id);
    Ok(())
}

/// New Chat at an explicit destination — a project, or no project on `host_id`
/// — with the same default launch selection New Chat applies in that context.
pub(crate) async fn begin_new_chat_default_at(
    state: &AppState,
    host_id: String,
    project: Option<ActiveProjectRef>,
) -> Result<(), String> {
    let selection_host = match project {
        Some(project) => {
            if state.active_project_ref_untracked().as_ref() != Some(&project) {
                state.switch_active_project(Some(project.clone()));
            }
            project.host_id
        }
        None => {
            select_new_chat_host(state, &host_id).await?;
            state.switch_active_project(None);
            host_id
        }
    };
    begin_default_chat_on(state, Some(selection_host));
    Ok(())
}

fn begin_profile_chat(
    state: &AppState,
    profile: LaunchProfile,
    custom_agent_id: Option<CustomAgentId>,
    selection_host: Option<String>,
    group_id: Option<AgentGroupId>,
) {
    // An explicit New Chat outranks a restore still waiting on its host.
    state.retire_pending_restores();
    let Some(tab) = state.open_tab(TabContent::empty_chat(), "New Chat".to_string(), true) else {
        return;
    };
    let composer = state.composer_for(tab);
    composer.backend_override.set(Some(profile.backend_kind));
    composer.custom_agent_id.set(custom_agent_id);
    composer.launch_profile_id.set(Some(profile.id));
    composer.selection_host.set(selection_host);
    composer.launch_group.set(group_id);
    // Show the profile's settings as the effective draft values, but mark them
    // clean so spawn defers to server-owned profile resolution unless the user
    // edits them.
    composer.session_settings.set(profile.session_settings);
    composer.session_settings_dirty.set(false);
}

/// Open a fresh new-chat tab in the given host/project context and pre-fill the
/// composer with an editable `prompt`, in one state transition.
///
/// Used by the Workflows authoring CTA: the active draft (project context +
/// default backend) and the prefilled composer text must be set together so they
/// can never drift apart. This deliberately reuses the ordinary new-chat draft
/// path — no backend is chosen here and no agent is spawned until the user
/// edits and sends. The prompt remains fully editable in the composer.
pub fn open_new_chat_with_prefill(
    state: &AppState,
    host_id: String,
    project_id: Option<ProjectId>,
    prompt: String,
) {
    // Switch to the target project context (or global) so the new chat is
    // created against the same host/project where the workflow file will be
    // saved. A no-op when that context is already active.
    let target_project = project_id.map(|pid| ActiveProjectRef {
        host_id: host_id.clone(),
        project_id: pid,
    });
    state.switch_active_project(target_project);

    // Ordinary new-chat draft: no backend override, no custom agent, default
    // session settings. Backend selection stays on the host/project default.
    state.clear_draft_selection();

    // Open (and activate) the new chat tab, then seed that tab's composer. The
    // composer mirrors its text signal into the textarea reactively, so the
    // prefill appears immediately and the user can edit before sending.
    // An explicit New Chat outranks a restore still waiting on its host.
    state.retire_pending_restores();
    let Some(tab) = state.open_tab(TabContent::empty_chat(), "New Chat".to_string(), true) else {
        return;
    };
    state.composer_for(tab).text.set(prompt);
}

pub fn resolve_backend(
    state: &AppState,
    composer: &ComposerHandle,
    host_id: &str,
) -> Option<BackendKind> {
    let draft = composer.backend_override.get_untracked();
    draft.or_else(|| {
        state
            .host_settings_by_host
            .get_untracked()
            .get(host_id)
            .and_then(|settings| {
                settings
                    .default_backend
                    .or_else(|| settings.enabled_backends.first().copied())
            })
    })
}

/// Discard a draft selection bound to a host other than the spawn target.
///
/// Returns whether anything was discarded.
///
/// Extracted from `spawn_new_chat` so the binding rule is reachable without the
/// browser send path: the spawn itself ends in `spawn_local`, which panics off
/// wasm, so an end-to-end native test cannot get far enough to observe this.
/// The rule is the security-relevant half — a profile id is meaningless in
/// another host's catalog, and a backend override can name one the target host
/// has disabled — so it is tested directly, and the payload it protects is
/// covered in the browser.
///
/// The *whole* draft goes, not just the backend and profile: the custom agent
/// and the profile-derived session settings were chosen against the same host
/// and would otherwise be read further down and sent to this one.
pub(crate) fn discard_foreign_draft_for_spawn(composer: &ComposerHandle, host_id: &str) -> bool {
    let draft_host = composer.selection_host.get_untracked();
    if draft_host.as_deref().is_none_or(|bound| bound == host_id) {
        return false;
    }
    log::warn!(
        "spawn_new_chat: discarding a draft selection bound to {draft_host:?} \
         for a spawn against {host_id}"
    );
    composer.clear_selection();
    true
}

/// Spawn the agent a draft chat describes.
///
/// `composer` is the submitting chat's own composer, not the globally visible
/// one: with a composer per pane, the pane that was submitted must be the pane
/// whose backend, profile, and session settings are sent.
pub fn spawn_new_chat(
    state: &AppState,
    composer: &ComposerHandle,
    initial_message: String,
    initial_images: Option<Vec<ImageData>>,
    on_send_error: impl FnOnce(String) + 'static,
) -> bool {
    let initial_message = initial_message.trim().to_owned();
    if initial_message.is_empty()
        && initial_images
            .as_ref()
            .is_none_or(|images| images.is_empty())
    {
        log::error!("spawn_new_chat: initial input must include text or images");
        return false;
    }

    let active_project = state.active_project_ref_untracked();
    let (host_id, host_stream, project_id, roots) = match active_project {
        Some(active_project) => {
            let Some(project) = state.active_project_info_untracked() else {
                log::error!("spawn_new_chat: active project not found");
                return false;
            };
            let Some(host_stream) = state.host_stream_untracked(&active_project.host_id) else {
                log::error!("spawn_new_chat: host stream missing for active project host");
                return false;
            };
            (
                active_project.host_id,
                host_stream,
                Some(project.project.id.clone()),
                project
                    .project
                    .root_paths()
                    .into_iter()
                    .map(|root| root.0)
                    .collect::<Vec<String>>(),
            )
        }
        None => match state.selected_host_stream_untracked() {
            Some((host_id, host_stream)) => (host_id, host_stream, None, Vec::new()),
            None => {
                log::error!("spawn_new_chat: no selected connected host");
                return false;
            }
        },
    };

    // Enforce the draft's host binding here, where the target host and the
    // payload are both known. The reactive guard that clears a foreign draft
    // runs on a context change; relying on it alone leaves a window in which a
    // synchronous submit right after a host switch could carry host A's
    // backend override or profile id into a spawn against B. A profile id is
    // meaningless in another host's catalog, and an override can name a backend
    // B has disabled.
    discard_foreign_draft_for_spawn(composer, &host_id);

    let backend_kind = match resolve_backend(state, composer, &host_id) {
        Some(kind) => kind,
        None => {
            log::error!("spawn_new_chat: no backend available — enable one in settings");
            return false;
        }
    };

    let custom_agent_id = composer.custom_agent_id.get_untracked();
    let launch_profile_id = composer.launch_profile_id.get_untracked().or_else(|| {
        if composer.backend_override.get_untracked().is_some() {
            return None;
        }
        state
            .launch_profile_catalog
            .with_untracked(|catalogs| catalogs.get(&host_id)?.default_profile_id.clone())
    });

    let draft_settings = composer.session_settings.get_untracked();
    let settings_dirty = composer.session_settings_dirty.get_untracked();
    // With a launch profile selected and no user edits, defer to server-owned
    // profile resolution rather than echoing a stale copy of the profile's
    // settings back as explicit overrides.
    let defer_to_profile = launch_profile_id.is_some() && !settings_dirty;
    let session_settings = if defer_to_profile || draft_settings.0.is_empty() {
        None
    } else {
        Some(draft_settings.clone())
    };
    let launch_group = composer.launch_group.get_untracked();
    let pending_settings_project_id = project_id.clone();
    let pending_settings_id = state.queue_pending_agent_session_settings(
        host_id.clone(),
        pending_settings_project_id.clone(),
        draft_settings,
    );

    if launch_group.is_none() {
        composer.clear_selection();
    }

    let pending_state = state.clone();
    spawn_local(async move {
        let payload = SpawnAgentPayload {
            launch_context: protocol::AgentLaunchContext::HumanChat,
            name: None,
            custom_agent_id,
            parent_agent_id: None,
            project_id,
            params: SpawnAgentParams::New {
                workspace_roots: roots,
                prompt: initial_message,
                images: initial_images,
                backend_kind,
                launch_profile_id,
                cost_hint: None,
                access_mode: Default::default(),
                session_settings,
            },
        };
        let result = match launch_group {
            Some(group_id) => {
                let launch = protocol::types::GroupedAgentLaunch {
                    host_id: protocol::HostFilterId(host_id.clone()),
                    host_stream,
                    group_id,
                    spawn: payload,
                };
                match crate::bridge::launch_grouped_agent(&launch).await {
                    Ok(()) => Ok(()),
                    Err(
                        protocol::types::GroupedAgentLaunchError::NotStarted(message)
                        | protocol::types::GroupedAgentLaunchError::Unconfirmed(message),
                    ) => Err(message),
                    Err(protocol::types::GroupedAgentLaunchError::Placement(message)) => {
                        crate::components::header::report_user_error(format!(
                            "The agent was created but could not be added to the group: {message}"
                        ));
                        Ok(())
                    }
                }
            }
            None => {
                crate::send::send_frame_unreported(
                    &host_id,
                    host_stream,
                    FrameKind::SpawnAgent,
                    &payload,
                )
                .await
            }
        };
        if let Err(error) = result {
            pending_state.discard_pending_agent_session_settings(
                &host_id,
                pending_settings_project_id.as_ref(),
                pending_settings_id,
            );
            log::error!("failed to send SpawnAgent: {error}");
            on_send_error(error);
        }
    });
    true
}

/// Build the spawn payload for a BTW / side-question fork. Kept pure (no
/// signals, no IO) so the payload shape can be asserted directly in tests.
///
/// A fork is defined solely by the session it branches from
/// (`from_session_id`), which it does not mutate. It is a stand-alone
/// top-level agent, so it carries no `parent_agent_id` — the server rejects
/// a fork that names one. `access_mode` is left `None` so the server applies
/// the normal unrestricted default.
pub fn fork_payload(
    from_session_id: SessionId,
    project_id: Option<ProjectId>,
    prompt: String,
    images: Option<Vec<ImageData>>,
) -> SpawnAgentPayload {
    SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::Standard,
        name: None,
        custom_agent_id: None,
        parent_agent_id: None,
        project_id,
        params: SpawnAgentParams::Fork {
            from_session_id,
            prompt,
            images,
            access_mode: None,
        },
    }
}

/// Spawn a BTW / side-question fork of the currently active agent's session.
/// The result is an ordinary top-level agent (`AgentOrigin::User`) that
/// happens to start from a copy of that session's history, so the source
/// transcript is left untouched and the new chat outlives it. No-ops (with a
/// logged reason) when there is no active agent or when its backend session
/// id hasn't been reported yet.
/// Fork `target`'s session and send `prompt` to the fork.
///
/// `target` is passed in rather than read from `active_agent`: every chat pane
/// has its own composer, so a fork issued from the pane the user is not focused
/// on must still fork *that* pane's agent (dev-docs/32 §7).
pub fn spawn_side_question(
    state: &AppState,
    target: ActiveAgentRef,
    prompt: String,
    images: Option<Vec<ImageData>>,
) {
    let prompt = prompt.trim().to_owned();
    if prompt.is_empty() && images.as_ref().is_none_or(|images| images.is_empty()) {
        log::error!("spawn_side_question: prompt or images required");
        return;
    }

    let active_agent = target;

    let agent_info = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|a| a.host_id == active_agent.host_id && a.agent_id == active_agent.agent_id)
            .cloned()
    });
    let Some(agent_info) = agent_info else {
        log::error!("spawn_side_question: active agent not found in registry");
        return;
    };

    let Some(from_session_id) = agent_info.session_id.clone() else {
        log::error!(
            "spawn_side_question: active agent {} has no session id yet; cannot fork",
            agent_info.agent_id
        );
        return;
    };

    let Some(host_stream) = state.host_stream_untracked(&active_agent.host_id) else {
        log::error!("spawn_side_question: host stream missing for active agent host");
        return;
    };

    let host_id = active_agent.host_id;
    let payload = fork_payload(
        from_session_id,
        agent_info.project_id.clone(),
        prompt,
        images,
    );

    spawn_local(async move {
        if let Err(error) = send_frame(&host_id, host_stream, FrameKind::SpawnAgent, &payload).await
        {
            log::error!("failed to send SpawnAgent (side question fork): {error}");
        }
    });
}

pub fn open_project_path(state: &AppState, path: ProjectPath) {
    open_project_path_at(state, path, OpenTarget::Focused);
}

/// Open a file for an explicit owning host/project rather than deriving the
/// route from the currently active project. Review/comment tabs use this so a
/// project switch cannot redirect a stored location into another workspace.
pub fn open_project_path_for(
    state: &AppState,
    host_id: String,
    project_id: ProjectId,
    path: ProjectPath,
) -> Option<TabId> {
    open_project_path_for_navigation(state, host_id, project_id, path, None)
}

pub(crate) fn open_project_path_for_navigation(
    state: &AppState,
    host_id: String,
    project_id: ProjectId,
    path: ProjectPath,
    navigation: Option<PendingFileNavigation>,
) -> Option<TabId> {
    let destination = state
        .center_zone
        .with_untracked(|center_zone| center_zone.resolve(OpenTarget::Focused));
    open_file_resource_in(
        state,
        FileResourceKey {
            host_id,
            project_id,
            path,
        },
        destination,
        navigation,
        false,
    )
}

pub fn open_project_path_at(state: &AppState, path: ProjectPath, target: OpenTarget) {
    let destination = state
        .center_zone
        .with_untracked(|center_zone| center_zone.resolve(target));
    let _ = open_project_path_in_mode(
        state,
        path,
        destination,
        None,
        matches!(target, OpenTarget::Beside),
    );
}

pub fn open_project_path_at_navigation(
    state: &AppState,
    path: ProjectPath,
    target: OpenTarget,
    navigation: PendingFileNavigation,
) -> Option<TabId> {
    let destination = state
        .center_zone
        .with_untracked(|center_zone| center_zone.resolve(target));
    open_project_path_in_mode(
        state,
        path,
        destination,
        Some(navigation),
        matches!(target, OpenTarget::Beside),
    )
}

pub fn open_project_path_in(
    state: &AppState,
    path: ProjectPath,
    destination: PaneId,
    navigation: Option<PendingFileNavigation>,
) -> Option<TabId> {
    open_project_path_in_mode(state, path, destination, navigation, false)
}

fn open_project_path_in_mode(
    state: &AppState,
    path: ProjectPath,
    destination: PaneId,
    navigation: Option<PendingFileNavigation>,
    duplicate_loaded: bool,
) -> Option<TabId> {
    let Some(active_project) = state.active_project_ref_untracked() else {
        log::error!("open_project_path: no active project");
        return None;
    };

    open_file_resource_in(
        state,
        FileResourceKey {
            host_id: active_project.host_id,
            project_id: active_project.project_id,
            path,
        },
        destination,
        navigation,
        duplicate_loaded,
    )
}

fn open_file_resource_in(
    state: &AppState,
    key: FileResourceKey,
    destination: PaneId,
    navigation: Option<PendingFileNavigation>,
    duplicate_loaded: bool,
) -> Option<TabId> {
    if let Some(tab) = state.file_occurrence_in(destination, &key) {
        state.activate_tab(tab);
        if let Some(navigation) = navigation {
            state.target_file_navigation(tab, navigation);
        }
        return Some(tab);
    }

    if !duplicate_loaded && let Some((_, tab)) = state.resolve_file_occurrence(&key, destination) {
        state.activate_tab(tab);
        if let Some(navigation) = navigation {
            state.target_file_navigation(tab, navigation);
        }
        return Some(tab);
    }

    let loaded = state
        .open_files
        .with_untracked(|files| files.contains_key(&key));
    if loaded {
        if duplicate_loaded
            && let Some((_, source)) = state.resolve_file_occurrence(&key, destination.other())
        {
            if let Some(tab) = state.duplicate_file_in_result(destination, source).tab_id() {
                if let Some(navigation) = navigation {
                    state.target_file_navigation(tab, navigation);
                }
                return Some(tab);
            }
            return None;
        }
        let label = file_label(state, &key);
        let tab = state.open_tab_in(destination, TabContent::File { key }, label, true);
        if let Some(tab) = tab
            && let Some(navigation) = navigation
        {
            state.target_file_navigation(tab, navigation);
        }
        return tab;
    }

    if state.host_stream_untracked(&key.host_id).is_none() {
        crate::components::header::report_user_error("Cannot open file: host is disconnected.");
        return None;
    }

    state.record_pending_file_open(
        key.clone(),
        PendingFileOpen::Open {
            destination: PendingOpenDestination::new(destination),
            navigation,
        },
    );

    let perf_key = format!("file:{}", key.path.relative_path);
    crate::perf::mark_start(&perf_key);
    crate::perf::log_phase("file_open", "click", &perf_key, "");

    send_read_and_subscribe(key.host_id, key.project_id.0, key.path);
    None
}

pub(crate) fn file_label(state: &AppState, key: &FileResourceKey) -> String {
    let path = &key.path;
    let base = path
        .relative_path
        .rsplit('/')
        .next()
        .unwrap_or(&path.relative_path);
    let label = protocol::visible_file_path(base);
    let multi_root = state.projects.with_untracked(|projects| {
        projects.iter().any(|project| {
            project.host_id == key.host_id
                && project.project.id == key.project_id
                && project.project.root_paths().len() > 1
        })
    });
    if multi_root {
        format!("{label} · {}", crate::state::root_display_name(&path.root))
    } else {
        label
    }
}

/// Re-read an already-open file in the background after the server reports its
/// version advanced (`ProjectEventPayload::FilesChanged`). Records an
/// in-place refresh unless a user open already owns the route, then issues the same
/// read + subscribe an open does. Re-reading (rather than just bumping the
/// tracked version) is required for correctness: code-intel results are
/// computed against byte offsets, so the client must hold the *new* text before
/// its queries can be honored, otherwise offsets would be resolved against
/// stale content.
pub fn refresh_open_file(
    state: &AppState,
    host_id: String,
    project_id: ProjectId,
    path: ProjectPath,
) {
    let key = FileResourceKey {
        host_id: host_id.clone(),
        project_id: project_id.clone(),
        path: path.clone(),
    };
    state.record_pending_file_open(key, PendingFileOpen::RefreshInPlace);
    send_read_and_subscribe(host_id, project_id.0, path);
}

pub fn request_project_path_action(key: FileResourceKey, action: ProjectOpenPathAction) {
    let payload = ProjectOpenPathPayload {
        path: key.path,
        action,
    };
    let stream = StreamPath(format!("/project/{}", key.project_id.0));
    spawn_local(async move {
        if let Err(error) =
            send_frame(&key.host_id, stream, FrameKind::ProjectOpenPath, &payload).await
        {
            log::error!("failed to send ProjectOpenPath: {error}");
        }
    });
}

/// Pull a file's contents and code-intel subscription for a **diff** tab.
///
/// The diff viewer needs the same two things a file tab needs — the exact text
/// (to turn a caret into an absolute byte offset) and a subscription (the LSP
/// provider declines hover/navigate for a path it has not `didOpen`'d; see
/// `query_context` in `server/src/code_intel/lsp_provider.rs`). It deliberately
/// records no `PendingFileOpen`, so the arriving `ProjectFileContents` lands in
/// `open_files` and sets the rendered version without opening a tab.
///
/// Idempotent per `(tab, path)`: the hold is what makes it a no-op on repeat, so
/// a mousemove burst over one file sends exactly one read + subscribe.
pub fn hold_file_for_diff_code_intel(state: &AppState, tab: TabId, key: &FileResourceKey) {
    if !state.hold_diff_code_intel(tab, key) {
        return;
    }
    send_read_and_subscribe(
        key.host_id.clone(),
        key.project_id.0.clone(),
        key.path.clone(),
    );
}

/// Send `ProjectReadFile` then `CodeIntelSubscribeFile` for `path` on the
/// project stream. Order matters: the server processes them in arrival order,
/// so the read resolves the file version the subscribe then peeks — the pushed
/// semantic model carries the same version as the rendered contents.
pub(crate) fn send_read_and_subscribe(host_id: String, project_id: String, path: ProjectPath) {
    let read_payload = ProjectReadFilePayload { path: path.clone() };
    let subscribe_payload = CodeIntelSubscribeFilePayload { path };
    let project_stream = StreamPath(format!("/project/{project_id}"));

    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream.clone(),
            FrameKind::ProjectReadFile,
            &read_payload,
        )
        .await
        {
            log::error!("failed to send ProjectReadFile: {error}");
            return;
        }
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelSubscribeFile,
            &subscribe_payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelSubscribeFile: {error}");
        }
    });
}

/// Mint the next code-intel domain id (shared by navigate + hover, like a
/// monotonic `search_id`).
fn next_code_intel_id(state: &AppState) -> u64 {
    let mut id = 0;
    state.code_intel_request_seq.update(|seq| {
        *seq = seq.wrapping_add(1).max(1);
        id = *seq;
    });
    id
}

/// Cmd/Ctrl+click / F12 go-to-definition (M3). First consult the **pushed**
/// whole-file model for a resolved definition under `offset`: if the occurrence
/// there already carries a target (and the model matches the rendered version),
/// jump **locally** with no server round-trip. Only on a miss — the occurrence
/// hasn't resolved yet, or no model has arrived — fall back to the on-demand
/// `code_intel_navigate` miss-fill (M2).
pub fn navigate_to_definition(
    state: &AppState,
    tab: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    offset: u32,
) {
    if try_local_definition_jump(state, tab, &key, version, offset) {
        return;
    }
    request_navigate(state, tab, key, version, offset);
}

/// Attempt a local go-to-definition against the pushed model. Returns `true`
/// (and performs the jump) when an occurrence containing `offset` has at least
/// one resolved `definition` target at the rendered version; otherwise `false`,
/// leaving navigation to the on-demand fallback.
fn try_local_definition_jump(
    state: &AppState,
    source_tab: TabId,
    source: &FileResourceKey,
    version: ProjectFileVersion,
    offset: u32,
) -> bool {
    let key = crate::state::CodeIntelKey {
        host_id: source.host_id.clone(),
        project_id: source.project_id.clone(),
        path: source.path.clone(),
    };
    let target = state.code_intel.with_untracked(|map| {
        let file = map.get(&key)?;
        // Version-equals-rendered: never navigate from a model computed against
        // text the user is no longer viewing.
        if file.rendered_version != Some(version) {
            return None;
        }
        // Multiple targets (overloads / trait impls) take the first for now,
        // matching the M2 on-demand result handling.
        file.resolved_definition_at(version, offset)
            .map(|(_, location)| location)
    });
    match target {
        Some(location) => {
            // Supersede any in-flight M2 miss-fill: an earlier unresolved click
            // may have sent a `code_intel_navigate` and recorded its context. If
            // we jump locally now, a late `code_intel_navigate_result` for that
            // older click must NOT still yank the user to its (stale) target.
            // Clearing the context makes `apply_code_intel_navigate_result` drop
            // any such result on arrival.
            state.code_intel_navigate_ctx.set(None);
            jump_to_definition_target(state, source_tab, &source.path, location)
        }
        None => false,
    }
}

/// Reveal a resolved definition target from the occurrence in `source_tab`.
///
/// Jumping *within* the source tab is only correct when that tab actually
/// renders the target file — a file tab showing the same path. A **diff** tab
/// renders a diff of the file, and its scroll position is in diff-row space,
/// not file-line space: `PendingFileNavigation` there would set a signal only
/// `FileView` consumes, so the jump would silently do nothing. Navigating from
/// a diff always opens the file itself.
///
/// Returns whether the target could be revealed.
pub(crate) fn jump_to_definition_target(
    state: &AppState,
    source_tab: TabId,
    source_path: &ProjectPath,
    location: protocol::CodeIntelLocation,
) -> bool {
    let source_tab_renders_target = location.path == *source_path
        && state.center_zone.with_untracked(|center_zone| {
            center_zone
                .tab(source_tab)
                .is_some_and(|tab| matches!(tab.content, crate::state::TabContent::File { .. }))
        });
    if source_tab_renders_target {
        state.activate_tab(source_tab);
        state.target_file_navigation(
            source_tab,
            PendingFileNavigation::Offset(location.range.start),
        );
        return true;
    }
    let Some(destination) = state
        .center_zone
        .with_untracked(|center_zone| center_zone.locate_tab(source_tab))
    else {
        return false;
    };
    open_project_path_in(
        state,
        location.path,
        destination,
        Some(PendingFileNavigation::Offset(location.range.start)),
    );
    true
}

/// Send a `code_intel_set_visible_range` hint so the server prioritizes
/// resolving the on-screen occurrences first (M3). Pure prioritization — it
/// never changes which identifiers are clickable. Debounced at the call site so
/// scrolling doesn't flood the stream. The caller supplies the exact mounted
/// occurrence; stale timers from an unmounted or changed file are ignored.
pub fn send_visible_range(
    state: &AppState,
    tab: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    range: ByteRange,
) {
    if !state.file_occurrence_is_current(tab, &key, version) {
        return;
    }
    let payload = CodeIntelSetVisibleRangePayload {
        path: key.path,
        version,
        range,
    };
    let project_stream = StreamPath(format!("/project/{}", key.project_id.0));
    let host_id = key.host_id;
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelSetVisibleRange,
            &payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelSetVisibleRange: {error}");
        }
    });
}

/// On-demand go-to-definition (M2 miss-fill): resolve the definition at
/// `offset` bytes into `path`. Mints a fresh `navigate_id`, records it as the
/// active one (so a superseded result is ignored), and streams the request to
/// the active project. The jump happens later, when the correlated
/// `code_intel_navigate_result` arrives (see `dispatch.rs`).
pub fn request_navigate(
    state: &AppState,
    tab: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    offset: u32,
) {
    let navigate_id = next_code_intel_id(state);
    // Record the full context so the result is only acted on while it still
    // applies (same host/project, source file still open at this version).
    state
        .code_intel_navigate_ctx
        .set(Some(crate::state::CodeIntelNavigateContext {
            navigate_id,
            tab,
            key: key.clone(),
            version,
        }));
    let payload = CodeIntelNavigatePayload {
        navigate_id,
        path: key.path,
        version,
        offset,
    };
    let project_stream = StreamPath(format!("/project/{}", key.project_id.0));
    let host_id = key.host_id;
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelNavigate,
            &payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelNavigate: {error}");
        }
    });
}

/// On-demand hover: request type/doc markdown at `offset` bytes into an exact
/// mounted file occurrence.
/// Mints a fresh `hover_id`, records it active (superseding older hovers), and
/// seeds the popover with the captured anchor rect and `None` contents — the
/// popover renders nothing until the correlated result fills the markdown in.
#[allow(clippy::too_many_arguments)]
pub fn request_hover(
    state: &AppState,
    tab: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    offset: u32,
    anchor_left: f64,
    anchor_top: f64,
    anchor_bottom: f64,
) {
    if !state.file_occurrence_is_current(tab, &key, version) {
        return;
    }
    let hover_id = next_code_intel_id(state);
    state.code_intel_active_hover.set(hover_id);
    state.code_intel_hover.set(Some(crate::state::HoverPopover {
        hover_id,
        tab,
        key: key.clone(),
        version,
        offset,
        anchor_left,
        anchor_top,
        anchor_bottom,
        contents: None,
    }));
    let payload = CodeIntelHoverPayload {
        hover_id,
        path: key.path,
        version,
        offset,
    };
    let project_stream = StreamPath(format!("/project/{}", key.project_id.0));
    let host_id = key.host_id;
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelHover,
            &payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelHover: {error}");
        }
    });
}

/// Dismiss the hover popover and supersede any in-flight hover so its late
/// result is ignored. Called on mouseleave / scroll. Supersedes the active
/// hover id **even when no popover is currently visible**, so a request that is
/// still in flight (debounce fired, result not yet back) is dropped on arrival.
pub fn dismiss_hover(state: &AppState) {
    // Mints a fresh id as the active hover so any in-flight result (which
    // carries an older id) is dropped by `apply_code_intel_hover_result`.
    state.dismiss_code_intel_hover();
}

/// Start a streamed find-references query (Shift+F12 / M5). Mints a fresh
/// `references_id` (which supersedes any prior query — late frames for an older
/// id are dropped by `dispatch`), resets the panel to an in-flight empty state,
/// switches the left dock to the References tab, and streams the request to the
/// initiating file resource. Results arrive incrementally on
/// `code_intel_references_results` frames and finish with a
/// `code_intel_references_complete`.
pub fn start_find_references(
    state: &AppState,
    tab: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    offset: u32,
    symbol: Option<String>,
) {
    if !state.file_occurrence_is_current(tab, &key, version) {
        log::error!("start_find_references: initiating file occurrence is stale");
        return;
    }
    let references_id = next_code_intel_id(state);
    state
        .references_state
        .set(crate::state::ProjectReferencesUiState {
            source_tab: Some(tab),
            source_key: Some(key.clone()),
            source_version: Some(version),
            active_references_id: references_id,
            in_flight: true,
            symbol,
            ..Default::default()
        });
    state.activate_sidebar_tab(SidebarTab::References);

    let payload = CodeIntelFindReferencesPayload {
        references_id,
        path: key.path,
        version,
        offset,
        include_declaration: true,
    };
    let project_stream = StreamPath(format!("/project/{}", key.project_id.0));
    let host_id = key.host_id;
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelFindReferences,
            &payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelFindReferences: {error}");
        }
    });
}

/// Cancel the in-flight find-references query (if any). Marks the panel not
/// in-flight and sends a `code_intel_cancel_references` for the active id; the
/// server terminates the query with a `cancelled` completion. A no-op when no
/// query is active.
pub fn cancel_find_references(state: &AppState) {
    let (mode, references_id) = state
        .references_state
        .with_untracked(|s| (s.mode, s.active_references_id));
    if mode != crate::state::ProjectReferencesMode::References {
        return;
    }
    if references_id == 0 {
        return;
    }
    let Some((host_id, project_id)) = state.references_state.with_untracked(|s| {
        let (_, key, _) = s.source()?;
        Some((key.host_id.clone(), key.project_id.clone()))
    }) else {
        return;
    };
    state.references_state.update(|s| s.in_flight = false);
    let payload = CodeIntelCancelReferencesPayload { references_id };
    let project_stream = StreamPath(format!("/project/{}", project_id.0));
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::CodeIntelCancelReferences,
            &payload,
        )
        .await
        {
            log::error!("failed to send CodeIntelCancelReferences: {error}");
        }
    });
}

/// Dismiss the references panel: cancel any in-flight query and clear the
/// results. Resetting `active_references_id` to `0` means any late frame for the
/// old id is dropped by `dispatch`.
pub fn clear_references(state: &AppState) {
    cancel_find_references(state);
    state
        .references_state
        .set(crate::state::ProjectReferencesUiState::default());
}

/// Issue a project-wide search using the current `search_state` parameters.
/// Assigns a fresh `search_id`, clears the previous results, and streams the
/// request to the active project. An empty (whitespace-only) query clears the
/// results and sends nothing.
pub fn start_project_search(state: &AppState) {
    let Some(active_project) = state.active_project_ref_untracked() else {
        log::error!("start_project_search: no active project");
        return;
    };
    // An empty query clears the results and cancels any still-running walk on
    // the server (the previous `search_id`), rather than leaving it churning.
    if state
        .search_state
        .with_untracked(|s| s.query.trim().is_empty())
    {
        cancel_project_search(state);
        state.search_state.update(|s| {
            s.results.clear();
            s.total_files = 0;
            s.total_matches = 0;
            s.truncated = false;
            s.error = None;
        });
        return;
    }

    let project_stream = StreamPath(format!("/project/{}", active_project.project_id.0));
    let host_id = active_project.host_id.clone();

    let mut payload: Option<ProjectSearchPayload> = None;
    state.search_state.update(|s| {
        let new_id = s.active_search_id.wrapping_add(1).max(1);
        s.active_search_id = new_id;
        s.results.clear();
        s.total_files = 0;
        s.total_matches = 0;
        s.truncated = false;
        s.error = None;
        s.in_flight = true;
        payload = Some(ProjectSearchPayload {
            search_id: new_id,
            query: s.query.clone(),
            case_sensitive: s.case_sensitive,
            whole_word: s.whole_word,
            use_regex: s.use_regex,
            include_ignored: s.include_ignored,
            roots: s.folder.iter().map(|path| path.root.clone()).collect(),
            path_prefix: s.folder.as_ref().map(|path| path.relative_path.clone()),
            max_results: None,
        });
    });

    let Some(payload) = payload else {
        return;
    };

    let state = state.clone();
    spawn_local(async move {
        if let Err(error) = crate::send::send_frame_unreported(
            &host_id,
            project_stream,
            FrameKind::ProjectSearch,
            &payload,
        )
        .await
        {
            state.fail_project_search(&active_project, payload.search_id, error);
        }
    });
}

/// Cancel the in-flight project search (if any) for the active project.
///
/// Bumps `active_search_id` to a fresh tombstone id *before* sending the
/// cancel for the old id, so any result frames still in flight from the
/// cancelled walk no longer match the active id and are dropped by dispatch
/// instead of being appended after the UI was cleared.
pub fn cancel_project_search(state: &AppState) {
    let Some(active_project) = state.active_project_ref_untracked() else {
        return;
    };
    let Some(cancelled_id) = state
        .search_state
        .with_untracked(|s| s.in_flight.then_some(s.active_search_id))
    else {
        return;
    };
    state.search_state.update(|s| {
        // Advance the active id so the cancelled search's late frames are
        // ignored; the next real search advances it again.
        s.active_search_id = s.active_search_id.wrapping_add(1).max(1);
        s.in_flight = false;
    });
    let project_stream = StreamPath(format!("/project/{}", active_project.project_id.0));
    let host_id = active_project.host_id.clone();
    let payload = ProjectSearchCancelPayload {
        search_id: cancelled_id,
    };
    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            project_stream,
            FrameKind::ProjectSearchCancel,
            &payload,
        )
        .await
        {
            log::error!("failed to send ProjectSearchCancel: {error}");
        }
    });
}

/// Reveal and focus the Search panel in the left dock (Cmd/Ctrl+Shift+F).
pub fn open_search_panel(state: &AppState) {
    reveal_search(state, None);
}

pub fn search_in_folder(state: &AppState, root: ProjectRootPath, relative_path: String) {
    reveal_search(
        state,
        Some(ProjectPath {
            root,
            relative_path,
        }),
    );
}

fn reveal_search(state: &AppState, folder: Option<ProjectPath>) {
    state.settings_open.set(false);
    state.activate_sidebar_tab(SidebarTab::Search);
    state
        .search_focus_seq
        .update(|seq| *seq = seq.wrapping_add(1));
    if state.search_state.with_untracked(|s| s.folder != folder) {
        state.search_state.update(|s| s.folder = folder);
        start_project_search(state);
    }
}

pub fn rename_project(state: &AppState, host_id: String, project_id: ProjectId, name: String) {
    let name = name.trim().to_owned();
    if name.is_empty() {
        log::error!("rename_project: name must not be empty");
        return;
    }
    let Some(host_stream) = state.host_stream_untracked(&host_id) else {
        log::error!("rename_project: host stream missing for {host_id}");
        return;
    };
    let payload = ProjectRenamePayload {
        id: project_id,
        name,
    };
    spawn_local(async move {
        if let Err(error) =
            send_frame(&host_id, host_stream, FrameKind::ProjectRename, &payload).await
        {
            log::error!("failed to send ProjectRename: {error}");
        }
    });
}

pub fn delete_project_root(
    state: &AppState,
    host_id: String,
    project_id: ProjectId,
    root: ProjectRootPath,
) {
    submit_project_mutation(
        state,
        host_id,
        protocol::ProjectMutation::DeleteRoot(ProjectDeleteRootPayload {
            id: project_id,
            root,
        }),
    );
}

pub fn delete_project(state: &AppState, host_id: String, project_id: ProjectId) {
    submit_project_mutation(
        state,
        host_id,
        protocol::ProjectMutation::Delete(ProjectDeletePayload { id: project_id }),
    );
}

pub fn reorder_projects(
    state: &AppState,
    host_id: String,
    dragged_project_id: ProjectId,
    target_project_id: ProjectId,
    insert_after: bool,
) {
    let Some(host_stream) = state.host_stream_untracked(&host_id) else {
        log::error!("reorder_projects: host stream missing for {host_id}");
        return;
    };

    let host_projects: Vec<_> = state
        .projects
        .get_untracked()
        .into_iter()
        .filter(|project| project.host_id == host_id.as_str())
        .collect();

    let Some(dragged) = host_projects
        .iter()
        .find(|project| project.project.id == dragged_project_id)
    else {
        log::error!(
            "reorder_projects: dragged project {} not found",
            dragged_project_id
        );
        return;
    };

    // Reorder is scoped: dragging a top-level project reorders top-level only;
    // dragging a workbench reorders that parent's children only. Cross-scope
    // drags are rejected — the protocol does not represent moving a workbench
    // out from under its parent.
    let scope = match dragged.project.parent_project_id().cloned() {
        Some(parent_project_id) => ProjectReorderScope::WorkbenchChildren { parent_project_id },
        None => ProjectReorderScope::TopLevel,
    };

    let current_ids: Vec<ProjectId> = host_projects
        .iter()
        .filter(|project| match &scope {
            ProjectReorderScope::TopLevel => !project.project.is_workbench(),
            ProjectReorderScope::WorkbenchChildren { parent_project_id } => {
                project.project.parent_project_id() == Some(parent_project_id)
            }
        })
        .map(|project| project.project.id.clone())
        .collect();

    let Some(dragged_index) = current_ids.iter().position(|id| *id == dragged_project_id) else {
        log::error!(
            "reorder_projects: dragged project {} not found in scope",
            dragged_project_id
        );
        return;
    };
    let Some(target_index) = current_ids.iter().position(|id| *id == target_project_id) else {
        log::error!(
            "reorder_projects: target project {} not found in scope",
            target_project_id
        );
        return;
    };

    if dragged_index == target_index {
        return;
    }

    let mut reordered_ids = current_ids;
    let dragged_id = reordered_ids.remove(dragged_index);
    let Some(mut insert_index) = reordered_ids.iter().position(|id| *id == target_project_id)
    else {
        log::error!(
            "reorder_projects: target project {} disappeared during reorder",
            target_project_id
        );
        return;
    };
    if insert_after {
        insert_index += 1;
    }
    reordered_ids.insert(insert_index, dragged_id);

    // A person arranges projects for themselves; workbenches keep one order.
    if matches!(scope, ProjectReorderScope::TopLevel)
        && leptos::prelude::untrack(|| state.joined_host(&host_id))
    {
        state.change_view(
            &host_id,
            protocol::ProfileViewUpdate::SetProjectOrder {
                project_ids: reordered_ids,
            },
        );
        return;
    }

    let payload = ProjectReorderPayload {
        scope,
        project_ids: reordered_ids,
    };
    spawn_local(async move {
        if let Err(error) =
            send_frame(&host_id, host_stream, FrameKind::ProjectReorder, &payload).await
        {
            log::error!("failed to send ProjectReorder: {error}");
        }
    });
}

pub fn create_workbench(
    state: &AppState,
    host_id: String,
    parent_project_id: ProjectId,
    branch: String,
) {
    let trimmed = branch.trim().to_owned();
    if trimmed.is_empty() {
        log::error!("create_workbench: branch must not be empty");
        return;
    }
    submit_project_mutation(
        state,
        host_id,
        protocol::ProjectMutation::CreateWorkbench(WorkbenchCreatePayload {
            parent_project_id,
            branch: GitBranchName(trimmed.clone()),
            name: trimmed,
        }),
    );
}

pub fn remove_workbench(state: &AppState, host_id: String, workbench_id: ProjectId, force: bool) {
    submit_project_mutation(
        state,
        host_id,
        protocol::ProjectMutation::RemoveWorkbench(WorkbenchRemovePayload {
            id: workbench_id,
            force,
        }),
    );
}

pub fn submit_project_mutation(
    state: &AppState,
    host_id: String,
    mutation: protocol::ProjectMutation,
) {
    let Some(stream) = state.host_stream_untracked(&host_id) else {
        crate::notices::report_project_send_failure(
            state,
            host_id,
            mutation,
            "Host is not connected.",
        );
        return;
    };
    let state = state.clone();
    spawn_local(async move {
        let result = match &mutation {
            protocol::ProjectMutation::Create(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectCreate,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::Delete(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectDelete,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::AddRoot(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectAddRoot,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::DeleteRoot(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectDeleteRoot,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::CreateWorkbench(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::WorkbenchCreate,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::RecoverWorkbench(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::WorkbenchRecover,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::RemoveWorkbench(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::WorkbenchRemove,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::Rename(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectRename,
                    payload,
                )
                .await
            }
            protocol::ProjectMutation::Reorder(payload) => {
                crate::send::send_frame_unreported(
                    &host_id,
                    stream,
                    FrameKind::ProjectReorder,
                    payload,
                )
                .await
            }
        };
        if let Err(error) = result {
            crate::notices::report_project_send_failure(&state, host_id, mutation, &error);
        }
    });
}

/// Push edited session settings to `target`.
///
/// `target` is explicit rather than read from `active_agent`: each chat pane
/// renders its own settings bar, so an edit made in the pane the user is not
/// focused on must reach that pane's agent (dev-docs/32 §7).
pub fn send_set_session_settings(
    state: &AppState,
    target: ActiveAgentRef,
    values: SessionSettingsValues,
) {
    let active_agent = target;

    let instance_stream = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|a| a.host_id == active_agent.host_id && a.agent_id == active_agent.agent_id)
            .map(|a| a.instance_stream.clone())
    });

    let Some(instance_stream) = instance_stream else {
        log::error!("send_set_session_settings: agent not found");
        return;
    };

    let host_id = active_agent.host_id;
    let payload = SetSessionSettingsPayload { values };

    spawn_local(async move {
        if let Err(error) = send_frame(
            &host_id,
            instance_stream,
            FrameKind::SetSessionSettings,
            &payload,
        )
        .await
        {
            log::error!("failed to send SetSessionSettings: {error}");
        }
    });
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use protocol::{AgentId, LaunchProfileId};
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    /// A BTW fork must branch from the source session, claim no owning
    /// parent (the server rejects a fork that names one, and a parent would
    /// make the new chat a sub-agent that dies with its owner), and leave
    /// `access_mode` unset so the server applies the normal unrestricted
    /// default.
    #[wasm_bindgen_test]
    fn fork_payload_targets_source_session_and_claims_no_parent() {
        let payload = fork_payload(
            SessionId("session-parent".to_owned()),
            Some(ProjectId("proj-1".to_owned())),
            "why is this slow?".to_owned(),
            None,
        );

        assert!(payload.parent_agent_id.is_none());
        assert_eq!(payload.project_id, Some(ProjectId("proj-1".to_owned())));
        assert!(payload.custom_agent_id.is_none());

        match payload.params {
            SpawnAgentParams::Fork {
                from_session_id,
                prompt,
                images,
                access_mode,
            } => {
                assert_eq!(from_session_id, SessionId("session-parent".to_owned()));
                assert_eq!(prompt, "why is this slow?");
                assert!(images.is_none());
                // Unset → server's unrestricted default applies.
                assert!(access_mode.is_none());
            }
            other => panic!("expected Fork params, got {other:?}"),
        }
    }

    #[wasm_bindgen_test]
    fn resume_session_opens_current_agent_locally() {
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let state = AppState::new();
            let session_id = SessionId("codex-session".to_owned());
            let agent_id = AgentId("codex-agent".to_owned());
            state.agents.update(|agents| {
                agents.push(crate::state::AgentInfo {
                    owner: None,
                    tyde_permissions: Default::default(),
                    host_id: "host-a".to_owned(),
                    agent_id: AgentId("claude-agent".to_owned()),
                    name: "Claude collision".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: BackendKind::Claude,
                    workspace_roots: vec!["/repo".to_owned()],
                    project_id: Some(ProjectId("project-a".to_owned())),
                    parent_agent_id: None,
                    team_member_id: None,
                    session_id: Some(session_id.clone()),
                    custom_agent_id: None,
                    workflow: None,
                    created_at_ms: 0,
                    instance_stream: StreamPath("/agent/claude-agent".to_owned()),
                    started: true,
                    fatal_error: None,
                    activity_summary: Default::default(),
                    review_recipient: false,
                });
                agents.push(crate::state::AgentInfo {
                    owner: None,
                    tyde_permissions: Default::default(),
                    host_id: "host-a".to_owned(),
                    agent_id: agent_id.clone(),
                    name: "Codex chat".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: BackendKind::Codex,
                    workspace_roots: vec!["/repo".to_owned()],
                    project_id: Some(ProjectId("project-a".to_owned())),
                    parent_agent_id: None,
                    team_member_id: None,
                    session_id: Some(session_id.clone()),
                    custom_agent_id: None,
                    workflow: None,
                    created_at_ms: 0,
                    instance_stream: StreamPath("/agent/codex-agent".to_owned()),
                    started: true,
                    fatal_error: None,
                    activity_summary: Default::default(),
                    review_recipient: false,
                });
            });

            resume_session(
                &state,
                "host-a".to_owned(),
                BackendKind::Codex,
                session_id,
                Some(ProjectId("project-a".to_owned())),
            );

            assert_eq!(
                state.active_project.get_untracked(),
                Some(ActiveProjectRef {
                    host_id: "host-a".to_owned(),
                    project_id: ProjectId("project-a".to_owned()),
                })
            );
            assert_eq!(
                state.active_agent.get_untracked(),
                Some(ActiveAgentRef {
                    host_id: "host-a".to_owned(),
                    agent_id,
                })
            );
        });
    }

    #[wasm_bindgen_test]
    async fn resume_session_spawns_replacement_for_terminated_agent() {
        let calls = install_send_stub();
        let owner = leptos::reactive::owner::Owner::new();
        let state = owner.with(|| {
            let state = AppState::new();
            let session_id = SessionId("terminated-session".to_owned());
            state.host_streams.update(|streams| {
                streams.insert("host-a".to_owned(), StreamPath("/host/host-a".to_owned()));
            });
            state.agents.update(|agents| {
                agents.push(crate::state::AgentInfo {
                    owner: None,
                    tyde_permissions: Default::default(),
                    host_id: "host-a".to_owned(),
                    agent_id: AgentId("terminated-agent".to_owned()),
                    name: "Terminated chat".to_owned(),
                    origin: protocol::AgentOrigin::User,
                    backend_kind: BackendKind::Codex,
                    workspace_roots: vec!["/repo".to_owned()],
                    project_id: Some(ProjectId("project-a".to_owned())),
                    parent_agent_id: None,
                    team_member_id: None,
                    session_id: Some(session_id.clone()),
                    custom_agent_id: None,
                    workflow: None,
                    created_at_ms: 0,
                    instance_stream: StreamPath("/agent/terminated".to_owned()),
                    started: true,
                    fatal_error: Some("backend crashed".to_owned()),
                    activity_summary: Default::default(),
                    review_recipient: false,
                });
            });

            assert!(
                !open_existing_session_agent(
                    &state,
                    "host-a",
                    BackendKind::Codex,
                    &session_id,
                    Some(ProjectId("project-a".to_owned())),
                ),
                "a terminated actor cannot satisfy Resume by local focus"
            );
            resume_session(
                &state,
                "host-a".to_owned(),
                BackendKind::Codex,
                session_id,
                Some(ProjectId("project-a".to_owned())),
            );
            state
        });

        for _ in 0..4 {
            tick().await;
        }

        assert_eq!(
            state.active_agent.get_untracked(),
            None,
            "Resume must leave the terminated actor and focus the replacement draft"
        );
        let params = recorded_spawn_params(&calls);
        let resume = params
            .iter()
            .find(|params| params.get("kind").and_then(|kind| kind.as_str()) == Some("resume"))
            .expect("one SpawnAgent Resume frame");
        assert_eq!(
            resume.get("session_id").and_then(|value| value.as_str()),
            Some("terminated-session")
        );
        assert_eq!(
            params
                .iter()
                .filter(|params| {
                    params.get("kind").and_then(|kind| kind.as_str()) == Some("resume")
                })
                .count(),
            1,
            "Resume emits exactly one replacement spawn"
        );
    }

    #[wasm_bindgen_test]
    async fn resume_session_opens_focused_draft_for_spawn_echo() {
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let state = AppState::new();
            state.open_tab(TabContent::AgentMonitor, "Agents".to_owned(), true);

            resume_session(
                &state,
                "host-a".to_owned(),
                BackendKind::Codex,
                SessionId("historical-session".to_owned()),
                Some(ProjectId("project-a".to_owned())),
            );

            assert_eq!(
                state.active_project.get_untracked(),
                Some(ActiveProjectRef {
                    host_id: "host-a".to_owned(),
                    project_id: ProjectId("project-a".to_owned()),
                })
            );
            state.center_zone.with_untracked(|center_zone| {
                assert_eq!(
                    center_zone.active_tab().map(|tab| tab.content.clone()),
                    Some(TabContent::empty_chat()),
                    "the resume echo needs an active draft to upgrade into the restored agent"
                );
            });
        });
        // Keep the owner alive until `resume_session`'s spawned host-stream
        // lookup has run, rather than leaking a disposed signal into later tests.
        tick().await;
    }

    fn install_send_stub() -> js_sys::Array {
        use wasm_bindgen::JsCast;
        let code = r#"
            (function() {
                window.__test_send_calls = [];
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    window.__test_send_calls.push([cmd, JSON.stringify(args || {})]);
                    return Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
                return window.__test_send_calls;
            })();
        "#;
        js_sys::eval(code)
            .expect("install tauri stub")
            .dyn_into::<js_sys::Array>()
            .expect("array")
    }

    async fn tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    /// Parse the `params` object of every `spawn_agent` frame recorded against
    /// the send stub.
    fn recorded_spawn_params(calls: &js_sys::Array) -> Vec<serde_json::Value> {
        use wasm_bindgen::JsCast;
        let mut out = Vec::new();
        for entry in calls.iter() {
            let Ok(arr) = entry.dyn_into::<js_sys::Array>() else {
                continue;
            };
            if arr.get(0).as_string().as_deref() != Some("send_host_line") {
                continue;
            }
            let Some(args_json) = arr.get(1).as_string() else {
                continue;
            };
            let Ok(args) = serde_json::from_str::<serde_json::Value>(&args_json) else {
                continue;
            };
            let Some(line) = args.get("line").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(envelope) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if envelope.get("kind").and_then(|v| v.as_str()) != Some("spawn_agent") {
                continue;
            }
            if let Some(params) = envelope
                .get("payload")
                .and_then(|p| p.get("params"))
                .cloned()
            {
                out.push(params);
            }
        }
        out
    }

    fn install_profile_host(state: &AppState) {
        state.selected_host_id.set(Some("host-a".to_owned()));
        state.host_streams.update(|m| {
            m.insert("host-a".to_owned(), StreamPath("/host/host-a".to_owned()));
        });
        state.host_settings_by_host.update(|m| {
            m.insert(
                "host-a".to_owned(),
                settings_model::HostSettings {
                    workbenches: Default::default(),
                    resume_previous_agents: settings_model::default_resume_previous_agents(),
                    pause_swarms_on_restart: false,
                    review: Default::default(),
                    self_improvement: Default::default(),
                    enabled_backends: vec![BackendKind::Hermes],
                    default_backend: Some(BackendKind::Hermes),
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
            );
        });
    }

    fn profile_with_model(model: &str) -> LaunchProfile {
        let mut values = std::collections::HashMap::new();
        values.insert(
            "model".to_owned(),
            protocol::SessionSettingValue::String(model.to_owned()),
        );
        LaunchProfile {
            id: LaunchProfileId("hermes:claude".to_owned()),
            kind: protocol::LaunchProfileKind::Custom,
            label: "Hermes · Claude".to_owned(),
            description: None,
            backend_kind: BackendKind::Hermes,
            session_settings: SessionSettingsValues(values),
        }
    }

    /// A launch profile selected but not edited must NOT re-send its settings as
    /// explicit `session_settings` overrides — the server owns profile
    /// resolution. The spawn still carries the `launch_profile_id`.
    #[wasm_bindgen_test]
    async fn spawn_omits_session_settings_for_unedited_profile() {
        let calls = install_send_stub();
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let state = AppState::new();
            install_profile_host(&state);
            begin_new_chat_with_profile(
                &state,
                profile_with_model("opus"),
                None,
                state.chat_context_host_id_untracked(),
            );
            assert!(spawn_new_chat(
                &state,
                &state.composer_untracked(),
                "hello".to_owned(),
                None,
                |_| {},
            ));
        });
        for _ in 0..4 {
            tick().await;
        }

        let params = recorded_spawn_params(&calls);
        let new = params
            .iter()
            .find(|p| p.get("kind").and_then(|k| k.as_str()) == Some("new"))
            .expect("a spawn_agent New frame must be emitted");
        assert_eq!(
            new.get("launch_profile_id").and_then(|v| v.as_str()),
            Some("hermes:claude"),
            "spawn must carry the selected launch profile id"
        );
        assert!(
            new.get("session_settings").is_none(),
            "unedited profile settings must not be sent as explicit overrides: {new:?}"
        );
    }

    /// Editing the draft settings after selecting a profile marks them dirty, so
    /// the spawn sends them as explicit `session_settings`.
    #[wasm_bindgen_test]
    async fn spawn_sends_session_settings_when_profile_edited() {
        let calls = install_send_stub();
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let state = AppState::new();
            install_profile_host(&state);
            begin_new_chat_with_profile(
                &state,
                profile_with_model("opus"),
                None,
                state.chat_context_host_id_untracked(),
            );
            // Simulate a user edit in the session-settings bar.
            let mut edited = std::collections::HashMap::new();
            edited.insert(
                "model".to_owned(),
                protocol::SessionSettingValue::String("sonnet".to_owned()),
            );
            state
                .composer_untracked()
                .session_settings
                .set(SessionSettingsValues(edited));
            state.composer_untracked().session_settings_dirty.set(true);
            assert!(spawn_new_chat(
                &state,
                &state.composer_untracked(),
                "hello".to_owned(),
                None,
                |_| {},
            ));
        });
        for _ in 0..4 {
            tick().await;
        }

        let params = recorded_spawn_params(&calls);
        let new = params
            .iter()
            .find(|p| p.get("kind").and_then(|k| k.as_str()) == Some("new"))
            .expect("a spawn_agent New frame must be emitted");
        let model = new
            .get("session_settings")
            .and_then(|s| s.get("model"))
            .and_then(|m| m.get("string"))
            .and_then(|v| v.as_str());
        assert_eq!(
            model,
            Some("sonnet"),
            "user-edited settings must be sent as explicit overrides: {new:?}"
        );
    }
}

// ── Context compaction ──────────────────────────────────────────────────

/// Can this agent be asked to compact right now?
///
/// Capability answers "is a compaction route available at all", never "is the
/// agent free this instant". A busy agent still accepts the request and the
/// server reports it deferred, so momentary activity must not disable the
/// control — hiding it while the agent is thinking is exactly the behaviour
/// that made compaction feel unreliable. What *does* disable it: an
/// already-outstanding request, a disconnected host, and an agent that is
/// initializing or dead.
#[derive(Clone, Debug, PartialEq)]
pub enum CompactionControlState {
    /// Offerable now.
    Enabled,
    /// Visible, disabled, with a reason the user can read. `&'static str`
    /// because every reason is a fixed phrase and the command palette's
    /// `CommandAvailability::Disabled` requires one — keeping the two the same
    /// shape stops the header, card, and palette reasons from drifting apart.
    Disabled(&'static str),
}

impl CompactionControlState {
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Enabled)
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Enabled => None,
            Self::Disabled(reason) => Some(reason),
        }
    }
}

fn availability_reason_text(reason: CompactionAvailabilityReason) -> &'static str {
    match reason {
        CompactionAvailabilityReason::CapabilityStillDetermining => {
            "Still checking what this backend supports"
        }
        CompactionAvailabilityReason::NativeTriggerUnavailable => {
            "This backend has no compaction Tyde can trigger"
        }
        CompactionAvailabilityReason::BackendAutomaticOnly => {
            "This backend compacts on its own and cannot be asked to"
        }
        CompactionAvailabilityReason::InlineFallbackDisabled => {
            "Tyde's fallback compaction is turned off"
        }
    }
}

/// The single capability + gate selector every compaction control uses:
/// the agent card action, the command palette entry, and the team
/// control. One selector means one set of rules and one place a rule
/// can be wrong.
pub fn compaction_control_state(
    state: &AppState,
    agent: &ActiveAgentRef,
) -> CompactionControlState {
    use crate::state::ConnectionStatus;

    if !matches!(
        state.connection_status_for_host(&agent.host_id),
        ConnectionStatus::Connected
    ) {
        return CompactionControlState::Disabled("Host is not connected");
    }

    // Tracked reads throughout. This selector is called from inside view
    // closures, so an untracked read means the control renders once and never
    // updates — it would sit at "still determining" forever after the server
    // sends capability, and would not disable when another surface starts a
    // compaction. Callers in event handlers run outside a reactive owner, where
    // a tracked read simply registers nothing.
    let agent_info = state.agents.with(|agents| {
        agents
            .iter()
            .find(|candidate| {
                candidate.host_id == agent.host_id && candidate.agent_id == agent.agent_id
            })
            .cloned()
    });
    let Some(agent_info) = agent_info else {
        return CompactionControlState::Disabled("Agent is not available");
    };
    if agent_info.fatal_error.is_some() {
        return CompactionControlState::Disabled("Agent has stopped");
    }
    if !agent_info.started {
        return CompactionControlState::Disabled("Agent is still starting");
    }

    // An outstanding request or admitted operation. This is the shared
    // duplicate-submit gate: whichever control fires first owns the request
    // and every other control disables until it terminates.
    let in_flight = state
        .context_compactions
        .with(|map| map.get(&agent.agent_id).is_some_and(|op| op.is_in_flight()));
    // The legacy replacement path sets its own flag and is still live until
    // that path is retired. Without this the two protocols each guard only
    // themselves, and a legacy compaction in flight leaves this control armed.
    let legacy_in_flight = state
        .compaction_in_progress
        .with(|map| map.contains_key(&agent.agent_id));
    if in_flight || legacy_in_flight {
        return CompactionControlState::Disabled("Compaction already in progress");
    }

    // Fail closed. Only an explicit `Available` enables the control: a missing
    // snapshot means the server has not spoken yet, and dispatching on unknown
    // capability is how a client sends a request the backend cannot serve and
    // then has to explain the refusal after the fact. A missing snapshot can
    // resolve after initialization; an unknown protocol remains fail-closed.
    let availability = state.compaction_capability.with(|map| {
        map.get(&agent.agent_id)
            .map(|snapshot| snapshot.availability.clone())
    });
    match availability {
        Some(RequestedCompactionAvailability::Available { .. }) => CompactionControlState::Enabled,
        None => CompactionControlState::Disabled(availability_reason_text(
            CompactionAvailabilityReason::CapabilityStillDetermining,
        )),
        Some(RequestedCompactionAvailability::Determining { reason })
        | Some(RequestedCompactionAvailability::AutomaticOnly { reason })
        | Some(RequestedCompactionAvailability::Unavailable { reason }) => {
            CompactionControlState::Disabled(availability_reason_text(reason))
        }
    }
}

/// The gate for a team-wide compaction: every bound member must be individually
/// eligible.
///
/// Deliberately the *same* per-agent selector, not a parallel rule. The team
/// button previously used legacy binding-idle rules and legacy replacement
/// state, so a team could refuse a request the per-member button accepted (and
/// vice versa) for the same agents.
pub fn team_compaction_control_state(
    state: &AppState,
    members: &[ActiveAgentRef],
) -> CompactionControlState {
    if members.is_empty() {
        return CompactionControlState::Disabled("No bound team members");
    }
    for member in members {
        match compaction_control_state(state, member) {
            CompactionControlState::Enabled => {}
            // The first blocker is the reason shown: it is a real, specific
            // explanation, and a generic "some member is not ready" would be
            // less useful than any of the individual reasons.
            blocked => return blocked,
        }
    }
    CompactionControlState::Enabled
}

/// The confirmation the user sees before a compaction.
///
/// Every clause of the previous copy ("a fresh replacement will start", "the
/// original session is closed", "it can't be resumed") describes the legacy
/// replacement protocol and is false for in-place compaction. Promising a
/// destructive outcome that no longer happens is worse than saying nothing.
pub fn compaction_confirm_message(agent_name: &str) -> String {
    format!(
        "Compact the model context for \"{agent_name}\"?\n\nThe model's working \
         context will be summarized so it has room to keep going. Your conversation \
         history here is not changed — nothing is deleted, and the agent, its session, \
         and your open tabs all stay the same.\n\nIf a turn is running, compaction \
         waits for it to finish. This can take several minutes."
    )
}

/// Confirm, claim the shared gate, and send. Used by every control.
///
/// The gate is claimed *before* the send so two controls cannot both submit
/// while neither has seen an operation id yet.
pub async fn request_context_compaction(
    state: AppState,
    agent: ActiveAgentRef,
    agent_name: String,
) {
    if !compaction_control_state(&state, &agent).is_enabled() {
        return;
    }
    let message = compaction_confirm_message(&agent_name);
    if !crate::bridge::confirm_dialog("Compact context", &message).await {
        return;
    }

    // Re-evaluate after the await, exactly as the team action does. The dialog
    // is open for as long as the user takes to read it, and every input to the
    // decision can change in that window: a legacy compaction can start, the
    // server can revoke capability, the host can disconnect, the agent can die.
    // Eligibility established before the dialog is stale by the time we act on
    // it, and `begin_compaction_request` is not an equivalent recheck — it
    // arbitrates only the typed protocol.
    if !compaction_control_state(&state, &agent).is_enabled() {
        log::info!(
            "compact: agent {} is no longer eligible after confirmation; not sending",
            agent.agent_id.0
        );
        return;
    }
    if !state.begin_compaction_request(&agent.agent_id) {
        return;
    }
    let agent_stream = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|candidate| {
                candidate.host_id == agent.host_id && candidate.agent_id == agent.agent_id
            })
            .map(|candidate| candidate.instance_stream.clone())
    });
    let Some(agent_stream) = agent_stream else {
        state
            .abandon_compaction_request(&agent.agent_id, "Agent is no longer available".to_owned());
        return;
    };
    if let Err(error) = crate::send::compact_agent(&agent.host_id, agent_stream).await {
        log::error!("failed to send AgentCompact: {error}");
        state.abandon_compaction_request(&agent.agent_id, error);
    }
}

pub fn switch_agent_backend(
    state: &AppState,
    agent: ActiveAgentRef,
    profile: protocol::LaunchProfile,
) {
    let stream = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|candidate| {
                candidate.host_id == agent.host_id && candidate.agent_id == agent.agent_id
            })
            .map(|candidate| candidate.instance_stream.clone())
    });
    let Some(stream) = stream else {
        crate::notices::report_agent_error(&agent, "This chat is no longer running.");
        return;
    };
    spawn_local(async move {
        let payload = protocol::SwitchAgentBackendPayload {
            backend_kind: profile.backend_kind,
            launch_profile_id: profile.id,
        };
        if let Err(error) =
            crate::send::switch_agent_backend(&agent.host_id, stream, &payload).await
        {
            crate::notices::report_agent_error(&agent, error);
        }
    });
}

pub async fn control_native_goal(
    state: &AppState,
    agent: ActiveAgentRef,
    control: protocol::GoalControl,
) -> Result<(), String> {
    crate::notices::clear_request(
        &crate::notices::NoticeScope::Agent(agent.host_id.clone(), agent.agent_id.clone()),
        FrameKind::GoalControl,
    );
    let stream = state
        .agents
        .with_untracked(|agents| {
            agents
                .iter()
                .find(|entry| entry.agent_id == agent.agent_id && entry.host_id == agent.host_id)
                .map(|entry| entry.instance_stream.clone())
        })
        .ok_or_else(|| "Agent is no longer connected".to_owned())?;
    crate::send::send_frame_unreported(&agent.host_id, stream, FrameKind::GoalControl, &control)
        .await
}
