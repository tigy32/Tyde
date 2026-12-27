//! The **In-flight tray**: the single live surface for everything a chat's
//! agent currently has running in the background — first-class Tyde child
//! agents, native sub-agents, workflow runs — plus the user's queued
//! messages, which are also "pending while the agent is busy" state.
//!
//! The tray exists because live progress used to render inside tool cards,
//! where one child agent appeared in *both* its spawn card and any await
//! card watching it — two identical live monitors by construction. Tool
//! cards are now historical receipts; this tray is the only place live
//! background state renders. It is deliberately independent of
//! `ToolOutputMode`: operational awareness of running work must not
//! disappear because the user prefers compact transcript history.
//!
//! Shape: a dock attached to the top of the composer — a one-line
//! summary header ("2 running · 1 queued · …") over per-process rows.
//! It starts expanded so live work is visible without interaction;
//! collapsing is an explicit, persisted choice. When nothing is in
//! flight the tray renders nothing at all.
//!
//! The tray shows **active work only**: starting/running agents, running
//! workflows and commands, and queued messages. Completed, idle, and
//! failed items leave the tray the moment they stop being active —
//! a deliberate product decision (2026-07) to keep this surface minimal.
//! The earlier design kept finished rows until "Clear finished" and
//! pinned failures until dismissed; in practice the dismissal state was
//! session-local UI bookkeeping that resurrected rows, and the permanent
//! record of every outcome (including failures) already lives in the
//! transcript's tool cards and error output.

use std::collections::HashSet;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use protocol::{
    AgentActivityStats, AgentActivitySummary, AgentActivitySummaryStaleReason,
    AgentActivitySummaryState, AgentId, BackendKind, CancelBackgroundTaskPayload,
    CancelQueuedMessagePayload, EditQueuedMessagePayload, FrameKind, ImageData, MessageOrigin,
    QueuedMessageId, SendQueuedMessageNowPayload, SessionSettingValue, SubAgentProgress,
    ToolExecutionMode, ToolProgressUpdate, ToolRequestType, WorkflowRunState, WorkflowRunStatus,
};

use crate::components::agents_panel::{DerivedAgentState, derive_agent_state};
use crate::components::chat_message::{format_compact, token_badge_data};
use crate::components::tool_card::{
    PersistentAgentResolution, agent_display_name, agent_open_action, persistent_agent_resolution,
};
use crate::components::workflow_view::run_status_label;
use crate::send::send_frame;
use crate::state::{ActiveAgentRef, AppState, TabContent, ToolCallId};

const STORAGE_INFLIGHT_TRAY_EXPANDED: &str = "tyde-inflight-tray-expanded";

#[derive(Clone, PartialEq)]
struct QueuedEditKey {
    owner: ActiveAgentRef,
    id: QueuedMessageId,
}

#[derive(Clone, PartialEq)]
struct QueuedEditSubmission {
    request_id: String,
    message: String,
    images: Vec<ImageData>,
    baseline_message: String,
    baseline_images: Vec<ImageData>,
}

#[derive(Clone, PartialEq)]
struct QueuedEditDraft {
    owner: ActiveAgentRef,
    id: QueuedMessageId,
    original_message: String,
    message: String,
    images: Vec<ImageData>,
    saving: bool,
    admitted: bool,
    submitted: Option<QueuedEditSubmission>,
    missing: bool,
    error: Option<String>,
}

fn queued_entry_is_user_editable(origin: Option<&MessageOrigin>) -> bool {
    !matches!(
        origin,
        Some(MessageOrigin::Supervisor | MessageOrigin::LaneKeepWorking)
    )
}

fn close_queued_edit(
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedEditKey>>,
) {
    if let Some(draft) = queued_edit.get_untracked() {
        let target = QueuedEditKey {
            owner: draft.owner,
            id: draft.id,
        };
        queued_edit.set(None);
        focus_return.set(Some(target));
    }
}

fn schedule_queued_edit_focus(
    focus_return: RwSignal<Option<QueuedEditKey>>,
    target: QueuedEditKey,
    edit_button_ref: NodeRef<leptos::html::Button>,
) {
    let callback_target = target.clone();
    let callback = Closure::once_into_js(move || {
        if focus_return.get_untracked().as_ref() != Some(&callback_target) {
            return;
        }
        let Some(button) = edit_button_ref.get_untracked() else {
            log::warn!("queued edit focus target disappeared before restoration");
            return;
        };
        if button.focus().is_err() {
            log::warn!("queued edit focus restoration was rejected by the webview");
            return;
        }
        let restored = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| active.is_same_node(Some(&button)));
        if restored {
            focus_return.set(None);
        } else {
            log::warn!("queued edit focus restoration did not change the active element");
        }
    });
    let Some(window) = web_sys::window() else {
        log::warn!("queued edit focus restoration has no window");
        return;
    };
    if window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
        .is_err()
    {
        log::warn!("queued edit focus restoration could not schedule a task");
    }
}

fn schedule_queued_editor_focus(
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    target: QueuedEditKey,
    editor_ref: NodeRef<leptos::html::Textarea>,
) {
    let callback = Closure::once_into_js(move || {
        let still_editing = queued_edit.with_untracked(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| draft.owner == target.owner && draft.id == target.id)
        });
        if !still_editing {
            return;
        }
        let Some(textarea) = editor_ref.get_untracked() else {
            log::warn!("queued editor focus target disappeared before autofocus");
            return;
        };
        resize_queued_editor(&textarea);
        if textarea.focus().is_err() {
            log::warn!("queued editor autofocus was rejected by the webview");
            return;
        }
        let focused = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| active.is_same_node(Some(&textarea)));
        if !focused {
            log::warn!("queued editor autofocus did not change the active element");
        }
    });
    let Some(window) = web_sys::window() else {
        log::warn!("queued editor autofocus has no window");
        return;
    };
    if window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
        .is_err()
    {
        log::warn!("queued editor autofocus could not schedule a task");
    }
}

fn resize_queued_editor(textarea: &web_sys::HtmlTextAreaElement) {
    let html: web_sys::HtmlElement = textarea.clone().unchecked_into();
    let style = html.style();
    let _ = style.set_property("height", "auto");
    let _ = style.set_property("overflow-y", "hidden");
    let border_height = textarea.offset_height() - textarea.client_height();
    let _ = style.set_property(
        "height",
        &format!("{}px", textarea.scroll_height() + border_height),
    );
    let overflow = if textarea.scroll_height() > textarea.client_height() {
        "auto"
    } else {
        "hidden"
    };
    let _ = style.set_property("overflow-y", overflow);
}

fn copy_queued_draft(text: String, status: RwSignal<&'static str>) {
    spawn_local(async move {
        let copied = if let Some(window) = web_sys::window() {
            wasm_bindgen_futures::JsFuture::from(window.navigator().clipboard().write_text(&text))
                .await
                .is_ok()
        } else {
            false
        };
        status.set(if copied { "Copied" } else { "Copy failed" });
    });
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn load_expanded() -> bool {
    // Expanded is the default: with no persisted choice the tray must be
    // readable at a glance, not a mystery one-liner. Only an explicit
    // collapse (stored "false") starts it collapsed.
    local_storage()
        .and_then(|storage| {
            storage
                .get_item(STORAGE_INFLIGHT_TRAY_EXPANDED)
                .ok()
                .flatten()
        })
        .map(|value| value == "true")
        .unwrap_or(true)
}

fn persist_expanded(expanded: bool) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(
            STORAGE_INFLIGHT_TRAY_EXPANDED,
            if expanded { "true" } else { "false" },
        );
    }
}

/// Live status of one first-class child agent, derived from server-owned
/// startup, activity and compaction state.
#[derive(Clone, PartialEq)]
enum ChildAgentStatus {
    Starting,
    Running,
    Compacting,
    AwaitingUser,
    Idle,
    Failed(String),
}

impl ChildAgentStatus {
    fn label(&self) -> String {
        match self {
            Self::Starting => "Starting".to_owned(),
            Self::Running => "Running".to_owned(),
            Self::Compacting => "Compacting context".to_owned(),
            Self::AwaitingUser => "Needs your answer".to_owned(),
            Self::Idle => "Idle".to_owned(),
            Self::Failed(message) if message.trim().is_empty() => "Failed".to_owned(),
            Self::Failed(message) => format!("Failed: {}", truncate_inline(message, 72)),
        }
    }

    fn class(&self) -> &'static str {
        match self {
            Self::Starting | Self::Running | Self::Compacting => "tool-live-agent-status running",
            Self::AwaitingUser => "tool-live-agent-status awaiting",
            Self::Idle => "tool-live-agent-status idle",
            Self::Failed(_) => "tool-live-agent-status failed",
        }
    }
}

fn backend_label(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Tycode => "Tycode",
        BackendKind::Kiro => "Kiro",
        BackendKind::Claude => "Claude",
        BackendKind::Codex => "Codex",
        BackendKind::Antigravity => "Antigravity",
        BackendKind::Hermes => "Hermes",
        BackendKind::Grok => "Grok",
        BackendKind::Bob => "IBM Bob",
        BackendKind::Opencode => "OpenCode",
        BackendKind::Muse => "Muse",
    }
}

fn derive_child_status(state: &AppState, agent: &crate::state::AgentInfo) -> ChildAgentStatus {
    let derived = derive_agent_state(state, agent);
    match derived {
        DerivedAgentState::Initializing => ChildAgentStatus::Starting,
        // A compacting child is running, but "Running" alone hides *why* it
        // will produce no output for the next few minutes. The parent's own
        // compaction never appears here — it has the dedicated banner.
        DerivedAgentState::CompactionQueued | DerivedAgentState::Compacting => {
            ChildAgentStatus::Compacting
        }
        DerivedAgentState::Thinking
        | DerivedAgentState::Cancelling
        | DerivedAgentState::SwitchingBackend => ChildAgentStatus::Running,
        DerivedAgentState::AwaitingUser => ChildAgentStatus::AwaitingUser,
        // The tray tracks whether work is in flight, not how the last turn
        // ended; a cancelled child is idle for its purposes. A child's own
        // background work is the child's tray to show, not the parent's.
        DerivedAgentState::Idle
        | DerivedAgentState::Cancelled
        | DerivedAgentState::BackgroundWork => ChildAgentStatus::Idle,
        DerivedAgentState::Terminated => ChildAgentStatus::Failed(
            agent
                .fatal_error
                .clone()
                .unwrap_or_else(|| "Agent terminated".to_owned()),
        ),
    }
}

fn queue_heading(count: usize, move_blocked: bool) -> String {
    if move_blocked {
        format!("{count} queued until project move completes")
    } else {
        format!("{count} queued")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct TrayCounts {
    running: usize,
    queued: usize,
}

/// Identity snapshot of everything the tray shows. Rows resolve their own
/// live detail reactively; this memo only decides *which* rows exist and
/// the header counts, so per-snapshot progress updates don't remount rows.
#[derive(Clone, PartialEq, Default)]
struct TraySnapshot {
    children: Vec<AgentId>,
    workflows: Vec<ToolCallId>,
    subagents: Vec<ToolCallId>,
    /// Backgrounded shell commands from server-reduced `BackgroundTask`
    /// progress snapshots.
    commands: Vec<ToolCallId>,
    queued: Vec<QueuedMessageId>,
    counts: TrayCounts,
    move_blocked: bool,
}

impl TraySnapshot {
    fn is_empty(&self) -> bool {
        self.children.is_empty()
            && self.workflows.is_empty()
            && self.subagents.is_empty()
            && self.commands.is_empty()
            && self.queued.is_empty()
    }
}

fn compute_snapshot(state: &AppState, parent: &ActiveAgentRef) -> TraySnapshot {
    let parent_is_fatal = state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == parent.host_id
                && agent.agent_id == parent.agent_id
                && agent.fatal_error.is_some()
        })
    });
    if parent_is_fatal {
        return TraySnapshot::default();
    }

    let mut snapshot = TraySnapshot::default();
    let mut child_ids: HashSet<AgentId> = HashSet::new();

    state.agents.with(|agents| {
        for agent in agents {
            if agent.host_id != parent.host_id
                || agent.parent_agent_id.as_ref() != Some(&parent.agent_id)
            {
                continue;
            }
            child_ids.insert(agent.agent_id.clone());
            // Active-only: an idle or failed child leaves the tray
            // immediately. Its outcome stays on the transcript's cards.
            match derive_child_status(state, agent) {
                ChildAgentStatus::Starting
                | ChildAgentStatus::Running
                | ChildAgentStatus::Compacting => {
                    snapshot.counts.running += 1;
                    snapshot.children.push(agent.agent_id.clone());
                }
                // Nothing is in flight while the child waits on the user.
                ChildAgentStatus::AwaitingUser
                | ChildAgentStatus::Idle
                | ChildAgentStatus::Failed(_) => {}
            }
        }
    });

    state.tool_progress.with(|map| {
        for ((agent_id, call_id), progress) in map.iter() {
            if *agent_id != parent.agent_id {
                continue;
            }
            let progress = progress.get();
            match progress.update {
                ToolProgressUpdate::Workflow(run) => {
                    if run.status == WorkflowRunStatus::Running {
                        snapshot.counts.running += 1;
                        snapshot.workflows.push(call_id.clone());
                    }
                }
                ToolProgressUpdate::SubAgent(sub) => {
                    // A sub-agent with a registry record already renders as a
                    // child row; a second row here would recreate the exact
                    // spawn/await duplication this tray exists to remove.
                    if child_ids.contains(&sub.agent_id) || sub.completed {
                        continue;
                    }
                    snapshot.counts.running += 1;
                    snapshot.subagents.push(call_id.clone());
                }
                ToolProgressUpdate::Other { .. }
                    if progress.execution_mode == ToolExecutionMode::Background =>
                {
                    snapshot.counts.running += 1;
                    snapshot.commands.push(call_id.clone());
                }
                _ => {}
            }
        }
    });
    // HashMap iteration order is unstable; sort so rows don't shuffle
    // between renders.
    snapshot.workflows.sort_by(|a, b| a.0.cmp(&b.0));
    snapshot.subagents.sort_by(|a, b| a.0.cmp(&b.0));
    snapshot.commands.sort_by(|a, b| a.0.cmp(&b.0));

    snapshot.queued = state.agent_message_queue.with(|queue| {
        queue
            .get(&parent.agent_id)
            .map(|entries| {
                snapshot.move_blocked = entries.iter().any(|entry| entry.queued_for_project_move);
                entries.iter().map(|entry| entry.id.clone()).collect()
            })
            .unwrap_or_default()
    });
    snapshot.counts.queued = snapshot.queued.len();
    snapshot
}

#[component]
pub fn InflightTray(agent_ref: Signal<Option<ActiveAgentRef>>) -> impl IntoView {
    let state = expect_context::<AppState>();
    let question_viewport =
        use_context::<crate::components::tool_card::ask_user_question::QuestionViewport>();

    let expanded = RwSignal::new(load_expanded());
    let queued_edit = RwSignal::new(None::<QueuedEditDraft>);
    let queued_edit_focus_return = RwSignal::new(None::<QueuedEditKey>);

    let snapshot = Memo::new({
        let state = state.clone();
        move |_| {
            let Some(parent) = agent_ref.get() else {
                return TraySnapshot::default();
            };
            compute_snapshot(&state, &parent)
        }
    });

    let queued_row_ids = Signal::derive(move || {
        let mut ids = snapshot.get().queued;
        let active = agent_ref.get();
        if let Some(draft) = queued_edit.get()
            && active.as_ref() == Some(&draft.owner)
            && !ids.contains(&draft.id)
        {
            ids.push(draft.id);
        }
        ids
    });

    let state_for_edit_confirmation = state.clone();
    Effect::new(move |_| {
        let Some(draft) = queued_edit.get() else {
            return;
        };
        let fatal = state_for_edit_confirmation.agents.with(|agents| {
            agents.iter().any(|agent| {
                agent.host_id == draft.owner.host_id
                    && agent.agent_id == draft.owner.agent_id
                    && agent.fatal_error.is_some()
            })
        });
        let entry = state_for_edit_confirmation
            .agent_message_queue
            .with(|queue| {
                queue
                    .get(&draft.owner.agent_id)
                    .and_then(|entries| entries.iter().find(|entry| entry.id == draft.id))
                    .cloned()
            });
        match entry {
            Some(entry) if draft.saving && draft.admitted => {
                let Some(submitted) = draft.submitted.as_ref() else {
                    queued_edit.update(|current| {
                        if let Some(current) = current
                            && current.owner == draft.owner
                            && current.id == draft.id
                        {
                            current.saving = false;
                            current.admitted = false;
                            current.error = Some(
                                "The save could not be confirmed. Your draft is preserved."
                                    .to_owned(),
                            );
                        }
                    });
                    return;
                };
                if let Some(error) = state_for_edit_confirmation.command_errors_by_request.with(|errors| {
                    errors.get(&submitted.request_id).cloned()
                }) {
                    state_for_edit_confirmation.command_errors_by_request.update(|errors| {
                        errors.remove(&submitted.request_id);
                    });
                    queued_edit.update(|current| {
                        if let Some(current) = current {
                            current.saving = false;
                            current.admitted = false;
                            current.submitted = None;
                            current.error = Some(error);
                        }
                    });
                    return;
                }
                if entry.message == submitted.message && entry.images == submitted.images {
                    if draft.message == submitted.message && draft.images == submitted.images {
                        close_queued_edit(queued_edit, queued_edit_focus_return);
                    } else {
                        queued_edit.update(|current| {
                            if let Some(current) = current
                                && current.owner == draft.owner
                                && current.id == draft.id
                            {
                                current.original_message = submitted.message.clone();
                                current.saving = false;
                                current.admitted = false;
                                current.submitted = None;
                                current.missing = false;
                                current.error = Some(
                                    "The saved version is in the queue. Your newer edits are still here."
                                        .to_owned(),
                                );
                            }
                        });
                    }
                } else if entry.message != submitted.baseline_message
                    || entry.images != submitted.baseline_images
                {
                    queued_edit.update(|current| {
                        if let Some(current) = current
                            && current.owner == draft.owner
                            && current.id == draft.id
                        {
                            current.saving = false;
                            current.admitted = false;
                            current.submitted = None;
                            current.missing = false;
                            current.error = Some(
                                "The queued message changed before this save was confirmed. Your draft is preserved."
                                    .to_owned(),
                            );
                        }
                    });
                }
            }
            None if !draft.missing => {
                queued_edit.update(|current| {
                    if let Some(current) = current
                        && current.owner == draft.owner
                        && current.id == draft.id
                    {
                        current.missing = true;
                        current.saving = false;
                        current.admitted = false;
                        current.submitted = None;
                        current.error = None;
                    }
                });
            }
            Some(_) if draft.missing && !fatal => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft.owner
                    && current.id == draft.id
                {
                    current.missing = false;
                    current.error = Some(
                        "This message returned to the queue. Review your preserved draft before saving."
                            .to_owned(),
                    );
                }
            }),
            Some(_) if fatal && !draft.missing => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft.owner
                    && current.id == draft.id
                {
                    current.missing = true;
                    current.saving = false;
                    current.admitted = false;
                    current.submitted = None;
                    current.error = None;
                }
            }),
            _ => {}
        }
    });

    let waiting = Signal::derive({
        let state = state.clone();
        move || -> Option<String> {
            let parent = agent_ref.get()?;
            let mut agents = state.tool_progress.with(|map| {
                let mut agents = Vec::new();
                for ((owner, _), progress) in map {
                    if *owner != parent.agent_id {
                        continue;
                    }
                    progress.with(|progress| {
                        if let ToolProgressUpdate::AgentControl(progress) = &progress.update
                            && progress.progress_kind == protocol::AgentControlProgressKind::Await
                            && progress.status == protocol::AgentControlProgressStatus::Running
                        {
                            agents.extend(progress.agents.iter().cloned());
                        }
                    });
                }
                agents
            });
            if agents.is_empty() {
                return None;
            }
            agents.sort_by(|left, right| {
                left.agent_id
                    .0
                    .cmp(&right.agent_id.0)
                    .then_with(|| left.name.cmp(&right.name))
            });
            agents.dedup_by(|left, right| left.agent_id == right.agent_id);
            let names = agents
                .iter()
                .map(|agent| {
                    agent_display_name(
                        &state,
                        Some(parent.clone()),
                        &agent.agent_id,
                        agent.name.as_deref(),
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Some(format!("waiting on {names}"))
        }
    });

    let pending_questions: Signal<Vec<protocol::ToolRequest>> = Memo::new({
        let state = state.clone();
        move |_| {
            let Some(parent) = agent_ref.get() else {
                return Vec::new();
            };
            let parent_is_fatal = state.agents.with(|agents| {
                agents.iter().any(|agent| {
                    agent.host_id == parent.host_id
                        && agent.agent_id == parent.agent_id
                        && agent.fatal_error.is_some()
                })
            });
            if parent_is_fatal {
                return Vec::new();
            }
            state.pending_user_questions.with(|map| {
                map.get(&parent.agent_id)
                    .into_iter()
                    .flatten()
                    .filter(|request| {
                        !question_viewport.is_some_and(|viewport| {
                            viewport.contains(&parent, &request.tool_call_id)
                        })
                    })
                    .cloned()
                    .collect()
            })
        }
    })
    .into();
    let permission_state = state.clone();
    let permission_request = Memo::new(move |_| {
        let agent = agent_ref.get()?;
        permission_state
            .pending_permission_requests
            .with(|map| map.get(&(agent.host_id, agent.agent_id)).cloned())
    });
    let has_permission_request = move || permission_request.get().is_some();
    let has_questions = move || !pending_questions.with(|questions| questions.is_empty());
    let question_open = RwSignal::new(false);
    let active_question_call_id = RwSignal::new(None::<String>);
    let seen_question_ids = RwSignal::new((None::<ActiveAgentRef>, Vec::<String>::new()));

    let chat_appearance = state.chat_appearance;
    let is_ink = move || chat_appearance.get().uses_ink_chrome();
    let has_work = move || !snapshot.get().is_empty() || !queued_row_ids.get().is_empty();
    let ink_open = RwSignal::new(false);
    let ink_tab = NodeRef::<leptos::html::Button>::new();
    let ink_owner = Memo::new(move |_| agent_ref.get());
    Effect::new(move |_| {
        ink_owner.track();
        chat_appearance.track();
        ink_open.set(false);
    });
    Effect::new(move |_| {
        if !has_work() {
            ink_open.set(false);
        }
    });
    Effect::new(move |_| {
        let owner = ink_owner.get();
        let questions = pending_questions.get();
        let ids: Vec<String> = questions
            .iter()
            .map(|question| question.tool_call_id.clone())
            .collect();
        if ids.is_empty() {
            question_open.set(false);
            active_question_call_id.set(None);
            seen_question_ids.set((owner, Vec::new()));
            return;
        }
        let (prev_owner, prev_ids) = seen_question_ids.get_untracked();
        let owner_changed = prev_owner != owner;
        let has_new = owner_changed || ids.iter().any(|id| !prev_ids.contains(id));
        if has_new && question_viewport.is_none() {
            if !question_open.get_untracked() {
                expanded.set(false);
            }
            question_open.set(true);
        }
        seen_question_ids.set((owner, ids.clone()));
        let current = active_question_call_id.get_untracked();
        if current.as_ref().is_none_or(|id| !ids.contains(id)) {
            active_question_call_id.set(ids.first().cloned());
        }
    });

    let closed_question_label = move || {
        if question_open.get() {
            return None;
        }
        pending_questions.with(|requests| match requests.as_slice() {
            [] => None,
            [request] if question_viewport.is_some() => match &request.tool_type {
                protocol::ToolRequestType::AskUserQuestion { questions, .. } => {
                    match questions.as_slice() {
                        [question] => Some(
                            question
                                .header
                                .as_deref()
                                .map(str::trim)
                                .filter(|header| !header.is_empty())
                                .unwrap_or(&question.question)
                                .to_owned(),
                        ),
                        _ => Some(count_label(questions.len(), "question", "questions")),
                    }
                }
                _ => Some(count_label(1, "question", "questions")),
            },
            requests => Some(count_label(requests.len(), "question", "questions")),
        })
    };
    let show_answer_action =
        move || question_viewport.is_some() && has_questions() && !question_open.get();
    let header_text = move || {
        let snapshot = snapshot.get();
        let mut parts = Vec::new();
        if let Some(label) = closed_question_label() {
            parts.push(label);
        }
        if snapshot.counts.running > 0 {
            parts.push(format!("{} running", snapshot.counts.running));
        }
        if snapshot.counts.queued > 0 {
            parts.push(queue_heading(snapshot.counts.queued, snapshot.move_blocked));
        }
        if let Some(waiting) = waiting.get() {
            parts.push(waiting);
        }
        if parts.is_empty() && queued_edit.get().is_some() {
            parts.push("queued edit needs recovery".to_owned());
        }
        parts.join(" \u{b7} ")
    };

    let on_toggle = move |_: web_sys::MouseEvent| {
        if has_questions() && !question_open.get_untracked() {
            question_open.set(true);
            expanded.set(false);
            return;
        }
        let next = !expanded.get_untracked();
        expanded.set(next);
        persist_expanded(next);
    };

    let collapse_current_question = Callback::new(move |()| {
        question_open.set(false);
        expanded.set(false);
        persist_expanded(false);
    });
    let collapse_ink_question = Callback::new(move |()| {
        question_open.set(false);
        ink_open.set(false);
        if let Some(tab) = ink_tab.get_untracked()
            && let Err(error) = tab.focus()
        {
            log::error!("Cannot return focus to background activity: {error:?}");
        }
    });
    let collapse_ink = Callback::new(move |()| {
        if ink_open.get_untracked() {
            ink_open.set(false);
        } else {
            question_open.set(false);
        }
        if let Some(tab) = ink_tab.get_untracked()
            && let Err(error) = tab.focus()
        {
            log::error!("Cannot return focus to background activity: {error:?}");
        }
    });
    let ink_tab_text = move || {
        let snapshot = snapshot.get();
        let mut parts = Vec::new();
        if let Some(label) = closed_question_label() {
            parts.push(label);
        }
        let agents = snapshot.children.len() + snapshot.subagents.len();
        if agents > 0 {
            parts.push(count_label(agents, "agent", "agents"));
        }
        if !snapshot.workflows.is_empty() {
            parts.push(count_label(
                snapshot.workflows.len(),
                "workflow",
                "workflows",
            ));
        }
        if !snapshot.commands.is_empty() {
            parts.push(count_label(snapshot.commands.len(), "command", "commands"));
        }
        let queued = queued_row_ids.get().len();
        if queued > 0 {
            parts.push(queue_heading(queued, snapshot.move_blocked));
        }
        parts.join(" \u{b7} ")
    };

    view! {
        <Show when=move || (has_work() || has_questions() || has_permission_request()) && is_ink()>
            <div class="ink-activity" data-testid="ink-activity">
                <div
                    class="ink-activity-drawer"
                    class:expanded=move || has_work() && ink_open.get() && (!has_questions() || question_open.get())
                    class:question-open=move || has_permission_request() || (has_questions() && question_open.get())
                    on:keydown=move |event: leptos::ev::KeyboardEvent| {
                        if event.key() == "Escape"
                            && (ink_open.get_untracked()
                                || (has_questions() && question_open.get_untracked()))
                        {
                            event.prevent_default();
                            event.stop_propagation();
                            collapse_ink.run(());
                        }
                    }
                >
                    <PermissionRequestSection agent_ref=agent_ref request=permission_request />
                    <Show when=move || has_questions() && question_open.get()>
                        <PinnedQuestionSection
                            agent_ref=agent_ref
                            pending_questions=pending_questions
                            active_question_call_id=active_question_call_id
                            on_collapse=collapse_ink_question
                        />
                    </Show>
                    <Show when=move || has_work() || (has_questions() && !question_open.get())>
                        <button
                            type="button"
                            class="ink-activity-tab"
                            node_ref=ink_tab
                            aria-expanded=move || {
                                (if has_questions() && !question_open.get() {
                                    false
                                } else {
                                    ink_open.get()
                                })
                                .to_string()
                            }
                            on:click=move |_| {
                                if has_questions() && !question_open.get_untracked() {
                                    question_open.set(true);
                                    ink_open.set(false);
                                } else if has_work() {
                                    ink_open.update(|open| *open = !*open);
                                } else {
                                    question_open.set(false);
                                }
                            }
                        >
                            <span class="ink-activity-dot" aria-hidden="true"></span>
                            <span class="ink-activity-tab-text">{ink_tab_text}</span>
                            <Show when=show_answer_action><span>"Answer"</span></Show>
                            <svg class="ink-activity-chevron" viewBox="0 0 16 16" aria-hidden="true">
                                <path d="M4 10L8 6L12 10" />
                            </svg>
                        </button>
                    </Show>
                    <div
                        class="ink-activity-reveal"
                        role="region"
                        aria-label="Background activity"
                        aria-hidden=move || {
                            (!(has_work() && ink_open.get() && (!has_questions() || question_open.get()))).to_string()
                        }
                        inert=move || !(has_work() && ink_open.get() && (!has_questions() || question_open.get()))
                    >
                        <div class="ink-activity-clip">
                            <div class="ink-activity-list">
                                {move || waiting.get().map(|waiting| view! {
                                    <p class="ink-activity-waiting">{waiting}</p>
                                })}
                                <Show when=move || snapshot.with(|snapshot| {
                                    !snapshot.children.is_empty() || !snapshot.subagents.is_empty()
                                })>
                                    <section class="ink-activity-section ink-activity-agents">
                                        <h3>"Agents"</h3>
                                        <For
                                            each=move || snapshot.get().children
                                            key=|agent_id| agent_id.0.clone()
                                            let:agent_id
                                        >
                                            <ChildAgentRow parent_ref=agent_ref agent_id=agent_id />
                                        </For>
                                        <For
                                            each=move || snapshot.get().subagents
                                            key=|call_id| call_id.0.clone()
                                            let:call_id
                                        >
                                            <SubagentRow parent_ref=agent_ref tool_call_id=call_id />
                                        </For>
                                    </section>
                                </Show>
                                <Show when=move || snapshot.with(|snapshot| !snapshot.workflows.is_empty())>
                                    <section class="ink-activity-section ink-activity-workflows">
                                        <h3>"Workflows"</h3>
                                        <For
                                            each=move || snapshot.get().workflows
                                            key=|call_id| call_id.0.clone()
                                            let:call_id
                                        >
                                            <WorkflowRow parent_ref=agent_ref tool_call_id=call_id />
                                        </For>
                                    </section>
                                </Show>
                                <Show when=move || snapshot.with(|snapshot| !snapshot.commands.is_empty())>
                                    <section class="ink-activity-section ink-activity-commands">
                                        <h3>"Commands"</h3>
                                        <For
                                            each=move || snapshot.get().commands
                                            key=|call_id| call_id.0.clone()
                                            let:call_id
                                        >
                                            <CommandRow parent_ref=agent_ref tool_call_id=call_id />
                                        </For>
                                    </section>
                                </Show>
                                <Show when=move || !queued_row_ids.get().is_empty()>
                                    <section class="ink-activity-section ink-activity-queued">
                                        <h3>"Queued messages"</h3>
                                        <div class="inflight-tray-queue">
                                            <For
                                                each=move || queued_row_ids.get()
                                                key=|id| id.0.clone()
                                                let:id
                                            >
                                                <QueuedMessageRow
                                                    id=id
                                                    agent_ref=agent_ref
                                                    queued_edit=queued_edit
                                                    focus_return=queued_edit_focus_return
                                                />
                                            </For>
                                        </div>
                                    </section>
                                </Show>
                            </div>
                        </div>
                    </div>
                </div>
            </div>
        </Show>
        <Show when=move || (has_work() || has_questions() || has_permission_request()) && !is_ink()>
            <div
                class="inflight-tray"
                class:question-open=move || has_permission_request() || (has_questions() && question_open.get())
                class:activity-open=move || has_work() && expanded.get() && (!has_questions() || question_open.get())
            >
                <PermissionRequestSection agent_ref=agent_ref request=permission_request />
                <Show when=move || has_questions() && question_open.get()>
                    <PinnedQuestionSection
                        agent_ref=agent_ref
                        pending_questions=pending_questions
                        active_question_call_id=active_question_call_id
                        on_collapse=collapse_current_question
                    />
                </Show>
                <Show when=move || has_work() || (has_questions() && !question_open.get())>
                    <button type="button" class="inflight-tray-header" on:click=on_toggle
                        aria-expanded=move || {
                            (has_work() && expanded.get()
                                && (!has_questions() || question_open.get())).to_string()
                        }
                    >
                        <span
                            class="inflight-tray-chevron"
                            class:expanded=move || {
                                has_work()
                                    && expanded.get()
                                    && (!has_questions() || question_open.get())
                            }
                            aria-hidden="true"
                        >
                            "\u{25b6}"
                        </span>
                        <span class="inflight-tray-summary">{header_text}</span>
                        <Show when=show_answer_action><span>"Answer"</span></Show>
                    </button>
                </Show>
                <Show when=move || {
                    has_work() && expanded.get() && (!has_questions() || question_open.get())
                }>
                    <div class="inflight-tray-body">
                        <For
                            each=move || snapshot.get().children
                            key=|agent_id| agent_id.0.clone()
                            let:agent_id
                        >
                            <ChildAgentRow parent_ref=agent_ref agent_id=agent_id />
                        </For>
                        <For
                            each=move || snapshot.get().workflows
                            key=|call_id| call_id.0.clone()
                            let:call_id
                        >
                            <WorkflowRow parent_ref=agent_ref tool_call_id=call_id />
                        </For>
                        <For
                            each=move || snapshot.get().subagents
                            key=|call_id| call_id.0.clone()
                            let:call_id
                        >
                            <SubagentRow parent_ref=agent_ref tool_call_id=call_id />
                        </For>
                        <For
                            each=move || snapshot.get().commands
                            key=|call_id| call_id.0.clone()
                            let:call_id
                        >
                            <CommandRow parent_ref=agent_ref tool_call_id=call_id />
                        </For>
                        <Show when=move || !queued_row_ids.get().is_empty()>
                            <div class="inflight-tray-queue">
                                <For
                                    each=move || queued_row_ids.get()
                                    key=|id| id.0.clone()
                                    let:id
                                >
                                    <QueuedMessageRow
                                        id=id
                                        agent_ref=agent_ref
                                        queued_edit=queued_edit
                                        focus_return=queued_edit_focus_return
                                    />
                                </For>
                            </div>
                        </Show>
                    </div>
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn PermissionRequestSection(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    request: Memo<Option<protocol::AgentTydePermissionRequest>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let menus = state.agent_header_menu;
    let agents = state.agents;
    view! {
        {move || request.get().map(|pending| {
            let id = pending.id;
            view! {
                <section class="pinned-question-section permission-request-section" aria-label="Permission request">
                    <div class="pinned-question-bar"><span class="pinned-question-dot"></span><span class="pinned-question-title">"Change agent permissions?"</span></div>
                    <div class="pinned-question-body">
                        <strong>{move || agent_ref.get().and_then(|target| agents.with(|agents| agents.iter().find(|agent| agent.host_id == target.host_id && agent.agent_id == target.agent_id).map(|agent| agent.tyde_permissions.label())))}" → "{pending.access.label()}</strong>
                        <p>{pending.reason}</p>
                        <p class="permission-request-scope">{pending.access.control_description()}</p>
                        <div class="permission-request-actions">
                            <button type="button" class="permission-request-deny" on:click=move |_| {
                                if let Some(target) = agent_ref.get_untracked()
                                    && let Some(agent) = agents.with_untracked(|agents| agents.iter().find(|agent| agent.host_id == target.host_id && agent.agent_id == target.agent_id).cloned()) {
                                    wasm_bindgen_futures::spawn_local(async move {
                                        if let Err(error) = crate::send::send_frame(&target.host_id, agent.instance_stream,
                                            protocol::FrameKind::DenyAgentTydePermissionRequest,
                                            &protocol::DenyAgentTydePermissionRequestPayload { id }).await {
                                            crate::notices::report_agent_error(&target, &error);
                                        }
                                    });
                                }
                            }>"Deny"</button>
                            <button type="button" class="ask-question-submit" on:click=move |_| {
                                if let Some(target) = agent_ref.get_untracked() { menus.set(Some((target, crate::state::AgentHeaderMenu::Permissions))); }
                            }>"Review permissions"</button>
                        </div>
                    </div>
                </section>
            }
        })}
    }
}

#[component]
fn PinnedQuestionSection(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_questions: Signal<Vec<protocol::ToolRequest>>,
    active_question_call_id: RwSignal<Option<String>>,
    on_collapse: Callback<()>,
) -> impl IntoView {
    let total = Signal::derive(move || pending_questions.with(|questions| questions.len()));
    let active_index = Signal::derive(move || {
        let current = active_question_call_id.get();
        pending_questions.with(|questions| {
            current
                .as_deref()
                .and_then(|id| questions.iter().position(|q| q.tool_call_id == id))
                .unwrap_or(0)
        })
    });
    // Pane focus and unrelated agent events must not rebuild an answer form
    // between pointer-down and click, including its text-node hit target.
    let active_request = Memo::new(move |_| {
        let owner = agent_ref.get();
        let idx = active_index.get();
        pending_questions.with(|questions| questions.get(idx).cloned().map(|q| (owner, q)))
    });

    view! {
        <section
            class="pinned-question-section"
            data-testid="pinned-question-section"
            aria-label="Pending question"
        >
            <div class="pinned-question-bar" data-testid="pinned-question-bar">
                <span class="pinned-question-dot" aria-hidden="true"></span>
                <span class="pinned-question-title" data-testid="pinned-question-title">
                    {move || count_label(total.get(), "question", "questions")}
                </span>
                <Show when={move || total.get() > 1}>
                    <div class="pinned-question-pager" data-testid="pinned-question-pager">
                        <button
                            type="button"
                            class="pinned-question-nav"
                            data-testid="pinned-question-prev"
                            aria-label="Previous question"
                            prop:disabled={move || active_index.get() == 0}
                            on:click=move |ev| {
                                ev.stop_propagation();
                                let idx = active_index.get_untracked();
                                if idx > 0
                                    && let Some(prev_id) =
                                        pending_questions.with_untracked(|questions| {
                                            questions.get(idx - 1).map(|q| q.tool_call_id.clone())
                                        })
                                {
                                    active_question_call_id.set(Some(prev_id));
                                }
                            }
                        >
                            "\u{2039}"
                        </button>
                        <span
                            class="pinned-question-position"
                            data-testid="pinned-question-position"
                        >
                            {move || format!("{} of {}", active_index.get() + 1, total.get())}
                        </span>
                        <button
                            type="button"
                            class="pinned-question-nav"
                            data-testid="pinned-question-next"
                            aria-label="Next question"
                            prop:disabled={move || active_index.get() + 1 >= total.get()}
                            on:click=move |ev| {
                                ev.stop_propagation();
                                let idx = active_index.get_untracked();
                                if let Some(next_id) =
                                    pending_questions.with_untracked(|questions| {
                                        questions.get(idx + 1).map(|q| q.tool_call_id.clone())
                                    })
                                {
                                    active_question_call_id.set(Some(next_id));
                                }
                            }
                        >
                            "\u{203a}"
                        </button>
                    </div>
                </Show>
                <button
                    type="button"
                    class="pinned-question-toggle"
                    data-testid="pinned-question-toggle"
                    aria-label="Collapse question"
                    aria-expanded="true"
                    on:click=move |ev| {
                        ev.stop_propagation();
                        on_collapse.run(());
                    }
                >
                    <svg class="pinned-question-chevron" viewBox="0 0 16 16" aria-hidden="true">
                        <path d="M4 6L8 10L12 6" />
                    </svg>
                </button>
            </div>
            <div class="pinned-question-body" data-testid="pinned-question-body">
                {move || {
                    active_request.get().map(|(_, request)| {
                        crate::components::tool_card::ask_user_question::render(
                            agent_ref,
                            &request.tool_call_id,
                            &request.tool_type,
                            None,
                            crate::state::ToolOutputMode::Full,
                        )
                    })
                }}
            </div>
        </section>
    }
}

/// One first-class child agent: live name, status, streaming preview while it
/// runs, server-owned activity summary/stats, and an open action. This is the
/// merged successor of the spawn card's preview row and the await card's
/// summary/stats row — one row, one surface.
#[component]
fn ChildAgentRow(parent_ref: Signal<Option<ActiveAgentRef>>, agent_id: AgentId) -> impl IntoView {
    let state = expect_context::<AppState>();
    let handle = persistent_agent_resolution(&state, parent_ref, agent_id.clone(), None);

    // The parent's call that is running this child.
    let stop_call = Signal::derive({
        let state = state.clone();
        move || {
            let parent = parent_ref.get()?;
            state.tool_progress.with(|map| {
                map.iter()
                    .find(|((owner, _), progress)| {
                        *owner == parent.agent_id
                            && progress.with(|progress| {
                                matches!(
                                    &progress.update,
                                    ToolProgressUpdate::SubAgent(child)
                                        if !child.completed && child.agent_id == agent_id
                                )
                            })
                    })
                    .map(|((_, tool_call_id), _)| tool_call_id.clone())
            })
        }
    });

    let status = Signal::derive({
        let state = state.clone();
        move || match handle.resolution.get() {
            PersistentAgentResolution::Resolved(agent) => Some(derive_child_status(&state, &agent)),
            _ => None,
        }
    });

    // Backend + model provenance: "Codex · gpt-5.3" next to the status.
    // The backend comes from the registry record. The model prefers the
    // live stream announcement (what is actually serving this turn) and
    // falls back to the agent's session-settings value; when neither is
    // known yet the label is the backend alone — never a guessed model.
    let backend_model = Signal::derive({
        let state = state.clone();
        move || -> Option<String> {
            let PersistentAgentResolution::Resolved(agent) = handle.resolution.get() else {
                return None;
            };
            let backend = agent.backend_kind;
            let live_agent_id = agent.agent_id;
            let model = state
                .streaming_text
                .with(|map| {
                    map.get(&live_agent_id)
                        .and_then(|stream| stream.model.clone())
                })
                .or_else(|| {
                    state.agent_session_settings.with(|map| {
                        map.get(&live_agent_id)
                            .and_then(|values| match values.0.get("model") {
                                Some(SessionSettingValue::String(value))
                                    if !value.trim().is_empty() =>
                                {
                                    Some(value.clone())
                                }
                                _ => None,
                            })
                    })
                });
            Some(match model {
                Some(model) => format!("{} \u{b7} {model}", backend_label(backend)),
                None => backend_label(backend).to_owned(),
            })
        }
    });

    let preview = Signal::derive({
        let state = state.clone();
        move || {
            let live_agent_id = match handle.resolution.get() {
                PersistentAgentResolution::Resolved(agent) => agent.agent_id,
                _ => return None,
            };
            let handles = state.streaming_text.with(|map| {
                map.get(&live_agent_id)
                    .map(|stream| (stream.text.clone(), stream.reasoning.clone()))
            })?;
            let text = handles.0.get();
            let preview_source = if text.trim().is_empty() {
                handles.1.get()
            } else {
                text
            };
            streaming_preview(&preview_source)
        }
    });

    // Server-owned activity summary, rendered verbatim — the frontend never
    // infers a summary from streaming text. Shown only while no live
    // streaming preview is available, so a row carries one detail line.
    let activity_summary = Signal::derive({
        move || match handle.resolution.get() {
            PersistentAgentResolution::Resolved(agent) => Some(agent.activity_summary),
            _ => None,
        }
    });

    let activity_stats: Signal<Option<AgentActivityStats>> = Signal::derive({
        let state = state.clone();
        move || {
            let PersistentAgentResolution::Resolved(agent) = handle.resolution.get() else {
                return None;
            };
            let key = ActiveAgentRef {
                host_id: agent.host_id,
                agent_id: agent.agent_id,
            };
            state
                .agent_activity_stats
                .with(|map| map.get(&key).cloned())
        }
    });

    view! {
        <div class="tool-live-agent-row inflight-tray-row">
            <div class="tool-live-agent-main">
                <span class="tool-live-agent-name">{move || handle.display_name.get()}</span>
                {move || status.get().map(|status| view! {
                    <span class=status.class()>{status.label()}</span>
                })}
                {move || backend_model.get().map(|label| view! {
                    <span class="tool-live-agent-backend">{label}</span>
                })}
            </div>
            <div class="inflight-tray-row-actions">
                {agent_open_action(state, handle.resolution, "tool-live-link")}
                <StopTaskButton parent_ref tool_call_id=stop_call label="Stop this agent" />
            </div>
            {move || {
                if let Some(text) = preview.get() {
                    return Some(
                        view! { <div class="tool-live-agent-preview">{text}</div> }.into_any(),
                    );
                }
                match activity_summary.get().unwrap_or_default() {
                    AgentActivitySummaryState::Disabled => activity_stats
                        .get()
                        .and_then(|stats| stats.last_output_line)
                        .filter(|line| !line.trim().is_empty())
                        .map(|line| {
                            view! { <div class="tool-live-agent-output">{line}</div> }.into_any()
                        }),
                    enabled => agent_activity_summary_view(enabled),
                }
            }}
            {move || {
                activity_stats
                    .get()
                    .filter(stats_has_content)
                    .map(agent_control_stats_line)
            }}
        </div>
    }
}

/// One workflow run: name, status, per-agent completion count, and a link to
/// the dedicated workflow tab. Live run detail (phase rows) stays on the
/// workflow tab and card; the tray row is the at-a-glance status.
#[component]
fn WorkflowRow(
    parent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: ToolCallId,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let run: Signal<Option<WorkflowRunState>> = Signal::derive({
        let state = state.clone();
        let tool_call_id = tool_call_id.clone();
        move || {
            let parent = parent_ref.get()?;
            let key = (parent.agent_id, tool_call_id.clone());
            let progress = state.tool_progress.with(|map| map.get(&key).cloned())?;
            match progress.get().update {
                ToolProgressUpdate::Workflow(run) => Some(run),
                _ => None,
            }
        }
    });

    let title = move || {
        run.get().map(|run| {
            let done = run
                .agents
                .iter()
                .filter(|agent| agent.state == protocol::WorkflowAgentStatus::Done)
                .count();
            let total = run.agents.len();
            if total > 0 {
                format!("{} \u{b7} {done}/{total} agents done", run.workflow_name)
            } else {
                run.workflow_name
            }
        })
    };

    let status_label = move || run.get().map(|run| run_status_label(run.status).to_owned());
    let status_class = move || match run.get().map(|run| run.status) {
        Some(WorkflowRunStatus::Running) => "tool-live-agent-status running",
        Some(WorkflowRunStatus::Failed) => "tool-live-agent-status failed",
        _ => "tool-live-agent-status idle",
    };

    let open_state = state.clone();
    let open_call_id = tool_call_id.clone();
    let stop_call = Signal::derive(move || Some(tool_call_id.clone()));
    let on_open = move |_: web_sys::MouseEvent| {
        let Some(parent) = parent_ref.get_untracked() else {
            log::error!("Open workflow clicked on an in-flight row with no resolved agent");
            return;
        };
        let Some(run) = run.get_untracked() else {
            log::error!("Open workflow clicked before any run snapshot");
            return;
        };
        open_state.open_tab(
            TabContent::Workflow {
                agent_ref: parent,
                tool_call_id: open_call_id.clone(),
            },
            format!("Workflow: {}", run.workflow_name),
            true,
        );
    };

    view! {
        <div class="tool-live-agent-row inflight-tray-row">
            <div class="tool-live-agent-main">
                <span class="tool-live-agent-name">{title}</span>
                <span class=status_class>{status_label}</span>
            </div>
            <div class="inflight-tray-row-actions">
                <button type="button" class="tool-live-link" on:click=on_open>
                    "Open workflow"
                </button>
                <StopTaskButton parent_ref tool_call_id=stop_call label="Stop this workflow" />
            </div>
        </div>
    }
}

/// Stops one background task by its card. Only the backend that can actually
/// address this one task says so: offering it on a card nothing can stop would
/// be a button that lies.
#[component]
fn StopTaskButton(
    parent_ref: Signal<Option<ActiveAgentRef>>,
    #[prop(into)] tool_call_id: Signal<Option<ToolCallId>>,
    label: &'static str,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let cancellable = Signal::derive({
        let state = state.clone();
        move || {
            let (Some(parent), Some(tool_call_id)) = (parent_ref.get(), tool_call_id.get()) else {
                return false;
            };
            let key = (parent.agent_id, tool_call_id);
            state
                .tool_progress
                .with(|map| map.get(&key).cloned())
                .is_some_and(|progress| progress.get().cancellable)
        }
    });
    let on_cancel = Callback::new(move |_: web_sys::MouseEvent| {
        let (Some(active), Some(tool_call_id)) =
            (parent_ref.get_untracked(), tool_call_id.get_untracked())
        else {
            return;
        };
        let agents = state.agents.get_untracked();
        let Some(agent) = agents.iter().find(|agent| {
            agent.host_id == active.host_id
                && agent.agent_id == active.agent_id
                && agent.fatal_error.is_none()
        }) else {
            return;
        };
        let host_id = agent.host_id.clone();
        let stream = agent.instance_stream.clone();
        spawn_local(async move {
            if let Err(error) = send_frame(
                &host_id,
                stream,
                FrameKind::CancelBackgroundTask,
                &CancelBackgroundTaskPayload {
                    tool_call_id: tool_call_id.0,
                },
            )
            .await
            {
                log::error!("failed to send cancel_background_task: {error}");
            }
        });
    });

    view! {
        <Show when=move || cancellable.get()>
            <button
                type="button"
                class="inflight-tray-cancel"
                title=label
                aria-label=label
                on:click=move |event| on_cancel.run(event)
            >
                "\u{00d7}"
            </button>
        </Show>
    }
}

/// One backgrounded shell command, shown only while it runs (the tray is
/// active-only); the row carries the actual command.
#[component]
fn CommandRow(
    parent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: ToolCallId,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let title: Signal<Option<String>> = Signal::derive({
        let state = state.clone();
        let tool_call_id = tool_call_id.clone();
        move || {
            let parent = parent_ref.get()?;
            let key = (parent.agent_id.clone(), tool_call_id.clone());
            let progress = state.tool_progress.with(|map| map.get(&key).cloned())?;
            let progress = progress.get();
            if progress.execution_mode != ToolExecutionMode::Background {
                return None;
            }
            let description = match &progress.update {
                ToolProgressUpdate::Other { payload } => payload
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_owned),
                _ => None,
            };
            state
                .chat_row_for_tool(&parent.agent_id, &tool_call_id.0)
                .and_then(|row| row.message_entry().cloned())
                .and_then(|entry| {
                    entry.with(|entry| {
                        entry
                            .tool_requests
                            .iter()
                            .find(|tool| tool.request.tool_call_id == tool_call_id.0)
                            .map(|tool| match &tool.request.tool_type {
                                ToolRequestType::RunCommand { command, .. } => command.clone(),
                                _ => tool.tool_name.clone(),
                            })
                    })
                })
                .or(description)
                .or_else(|| Some("Background tool".to_owned()))
        }
    });

    let stop_call = Signal::derive(move || Some(tool_call_id.clone()));
    let status_label = || "Running";
    let status_class = || "tool-live-agent-status running";

    view! {
        <div class="tool-live-agent-row inflight-tray-row">
            <div class="tool-live-agent-main">
                <span class="tool-live-agent-name">{title}</span>
                <span class=status_class>{status_label}</span>
            </div>
            <div class="inflight-tray-row-actions">
                <StopTaskButton parent_ref tool_call_id=stop_call label="Stop this background command" />
            </div>
        </div>
    }
}

/// A native sub-agent that has live progress but no registry record — the
/// only case a `SubAgentProgress` snapshot is the sole evidence it exists.
/// With no registry record its owning project can't be resolved, so no open
/// action is offered (a button that logs an error is worse than none).
#[component]
fn SubagentRow(
    parent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: ToolCallId,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let progress: Signal<Option<SubAgentProgress>> = Signal::derive({
        let state = state.clone();
        let tool_call_id = tool_call_id.clone();
        move || {
            let parent = parent_ref.get()?;
            let key = (parent.agent_id, tool_call_id.clone());
            let progress = state.tool_progress.with(|map| map.get(&key).cloned())?;
            match progress.get().update {
                ToolProgressUpdate::SubAgent(sub) => Some(sub),
                _ => None,
            }
        }
    });

    let stop_call = Signal::derive(move || Some(tool_call_id.clone()));
    let title = move || {
        progress.get().map(|sub| {
            if sub.completed {
                format!(
                    "\u{2713} {} finished \u{b7} {} tool calls",
                    sub.agent_name, sub.tool_calls
                )
            } else {
                let last_tool = sub
                    .last_tool_name
                    .map(|name| format!(" \u{b7} last tool: {name}"))
                    .unwrap_or_default();
                format!(
                    "\u{27f3} {} running{last_tool} \u{b7} {} tool calls",
                    sub.agent_name, sub.tool_calls
                )
            }
        })
    };

    view! {
        <div class="tool-live-agent-row inflight-tray-row">
            <div class="tool-live-agent-main">
                <span class="tool-live-agent-name">{title}</span>
            </div>
            <div class="inflight-tray-row-actions">
                <StopTaskButton parent_ref tool_call_id=stop_call label="Stop this agent" />
            </div>
        </div>
    }
}

fn save_queued_edit(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    id: &QueuedMessageId,
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedEditKey>>,
) {
    let Some(draft) = queued_edit.get_untracked() else {
        return;
    };
    if draft.id != *id || draft.saving || draft.missing {
        return;
    }
    if draft.message.trim().is_empty() && draft.images.is_empty() {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error =
                    Some("Add text or keep at least one image before saving.".to_owned());
            }
        });
        return;
    }
    if draft.message == draft.original_message {
        close_queued_edit(queued_edit, focus_return);
        return;
    }
    if agent_ref.get_untracked().as_ref() != Some(&draft.owner) {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error = Some("Return to this agent before saving the edit.".to_owned());
            }
        });
        return;
    }

    let current_entry = state.agent_message_queue.with_untracked(|queue| {
        queue
            .get(&draft.owner.agent_id)
            .and_then(|entries| entries.iter().find(|entry| entry.id == draft.id))
            .cloned()
    });
    let Some(current_entry) = current_entry else {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.missing = true;
                current.error = None;
            }
        });
        return;
    };
    if !queued_entry_is_user_editable(current_entry.origin.as_ref()) {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error = Some("This queued message can no longer be edited.".to_owned());
            }
        });
        return;
    }

    let agent = state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|agent| {
                agent.host_id == draft.owner.host_id
                    && agent.agent_id == draft.owner.agent_id
                    && agent.fatal_error.is_none()
            })
            .cloned()
    });
    let Some(agent) = agent else {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error = Some("The agent is no longer available.".to_owned());
            }
        });
        return;
    };

    let request_id = crate::state::next_client_request_id("queue-edit");
    queued_edit.update(|current| {
        if let Some(current) = current {
            current.saving = true;
            current.admitted = false;
            current.submitted = Some(QueuedEditSubmission {
                request_id: request_id.clone(),
                message: draft.message.clone(),
                images: draft.images.clone(),
                baseline_message: current_entry.message.clone(),
                baseline_images: current_entry.images.clone(),
            });
            current.error = None;
        }
    });
    let draft_owner = draft.owner.clone();
    let payload = EditQueuedMessagePayload {
        request_id: Some(request_id.clone()),
        id: draft.id.clone(),
        message: draft.message,
        images: draft.images,
    };
    spawn_local(async move {
        match send_frame(
            &agent.host_id,
            agent.instance_stream,
            FrameKind::EditQueuedMessage,
            &payload,
        )
        .await
        {
            Ok(_) => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft_owner
                    && current.id == payload.id
                    && current
                        .submitted
                        .as_ref()
                        .is_some_and(|save| save.request_id == request_id)
                {
                    current.admitted = true;
                }
            }),
            Err(error) => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft_owner
                    && current.id == payload.id
                    && current
                        .submitted
                        .as_ref()
                        .is_some_and(|save| save.request_id == request_id)
                {
                    current.saving = false;
                    current.admitted = false;
                    current.submitted = None;
                    current.error = Some(format!("Could not save this edit: {error}"));
                }
            }),
        }
    });
}

/// One queued outbound message with its send-next/delete actions. Lives in
/// the tray (not the composer) because a queued message is in-flight session
/// state: it exists exactly while the agent is busy, alongside the running
/// work it is queued behind.
#[component]
fn QueuedMessageRow(
    id: QueuedMessageId,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedEditKey>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let id_for_lookup = id.clone();
    let id_for_send = id.clone();
    let id_for_cancel = id.clone();
    let id_for_edit = id.clone();
    let state_preview = state.clone();
    let state_send = state.clone();
    let state_cancel = state.clone();
    let state_edit = state.clone();
    let copy_status = RwSignal::new("Copy draft");
    let editor_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
    let edit_button_ref: NodeRef<leptos::html::Button> = NodeRef::new();
    let editor_focus_requested = RwSignal::new(false);

    let preview = move || {
        let Some(active) = agent_ref.get() else {
            return String::new();
        };
        let queue = state_preview.agent_message_queue.read();
        let Some(entries) = queue.get(&active.agent_id) else {
            return String::new();
        };
        let Some(entry) = entries.iter().find(|entry| entry.id == id_for_lookup) else {
            return String::new();
        };
        if let Some(feedback) = entry
            .origin
            .as_ref()
            .and_then(MessageOrigin::review_feedback)
        {
            let count = feedback.comments.len();
            return format!(
                "Review · {count} {}",
                if count == 1 { "comment" } else { "comments" }
            );
        }
        let mut chars = entry.message.chars();
        let mut preview = chars.by_ref().take(80).collect::<String>();
        if chars.next().is_some() {
            preview.push('…');
        }
        preview
    };

    let editable = Signal::derive({
        let state = state.clone();
        let id = id.clone();
        move || {
            let Some(active) = agent_ref.get() else {
                return false;
            };
            state.agent_message_queue.with(|queue| {
                queue
                    .get(&active.agent_id)
                    .and_then(|entries| entries.iter().find(|entry| entry.id == id))
                    .is_some_and(|entry| queued_entry_is_user_editable(entry.origin.as_ref()))
            })
        }
    });

    let is_editing = Signal::derive({
        let id = id.clone();
        move || {
            let active = agent_ref.get();
            queued_edit.with(|draft| {
                draft
                    .as_ref()
                    .is_some_and(|draft| active.as_ref() == Some(&draft.owner) && draft.id == id)
            })
        }
    });

    let on_edit = move |_| {
        if queued_edit.get_untracked().is_some() {
            return;
        }
        let Some(owner) = agent_ref.get_untracked() else {
            return;
        };
        let entry = state_edit.agent_message_queue.with_untracked(|queue| {
            queue
                .get(&owner.agent_id)
                .and_then(|entries| entries.iter().find(|entry| entry.id == id_for_edit))
                .cloned()
        });
        let Some(entry) = entry else {
            return;
        };
        if !queued_entry_is_user_editable(entry.origin.as_ref()) {
            return;
        }
        focus_return.set(None);
        queued_edit.set(Some(QueuedEditDraft {
            owner,
            id: entry.id,
            original_message: entry.message.clone(),
            message: entry.message,
            images: entry.images,
            saving: false,
            admitted: false,
            submitted: None,
            missing: false,
            error: None,
        }));
    };

    let on_send_now = move |_| {
        let Some(active) = agent_ref.get_untracked() else {
            return;
        };
        let agents = state_send.agents.get_untracked();
        let Some(agent) = agents.iter().find(|agent| {
            agent.host_id == active.host_id
                && agent.agent_id == active.agent_id
                && agent.fatal_error.is_none()
        }) else {
            return;
        };
        let host_id = agent.host_id.clone();
        let stream = agent.instance_stream.clone();
        let id = id_for_send.clone();
        spawn_local(async move {
            if let Err(error) = send_frame(
                &host_id,
                stream,
                FrameKind::SendQueuedMessageNow,
                &SendQueuedMessageNowPayload { id },
            )
            .await
            {
                log::error!("failed to send send_queued_message_now: {error}");
            }
        });
    };

    let on_delete = move |_| {
        let Some(active) = agent_ref.get_untracked() else {
            return;
        };
        let agents = state_cancel.agents.get_untracked();
        let Some(agent) = agents.iter().find(|agent| {
            agent.host_id == active.host_id
                && agent.agent_id == active.agent_id
                && agent.fatal_error.is_none()
        }) else {
            return;
        };
        let host_id = agent.host_id.clone();
        let stream = agent.instance_stream.clone();
        let id = id_for_cancel.clone();
        spawn_local(async move {
            if let Err(error) = send_frame(
                &host_id,
                stream,
                FrameKind::CancelQueuedMessage,
                &CancelQueuedMessagePayload { id },
            )
            .await
            {
                log::error!("failed to send cancel_queued_message: {error}");
            }
        });
    };

    let focus_id = id.clone();
    Effect::new(move |_| {
        let active = agent_ref.get();
        let editing = queued_edit.with(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| active.as_ref() == Some(&draft.owner) && draft.id == focus_id)
        });
        if editing {
            if !editor_focus_requested.get()
                && let Some(owner) = active
            {
                editor_focus_requested.set(true);
                schedule_queued_editor_focus(
                    queued_edit,
                    QueuedEditKey {
                        owner,
                        id: focus_id.clone(),
                    },
                    editor_ref,
                );
            }
        } else {
            editor_focus_requested.set(false);
        }
    });

    let return_focus_id = id.clone();
    Effect::new(move |_| {
        let Some(target) = focus_return.get() else {
            return;
        };
        let active = agent_ref.get();
        if is_editing.get()
            || active.as_ref() != Some(&target.owner)
            || target.id != return_focus_id
            || !editable.get()
        {
            return;
        }
        schedule_queued_edit_focus(focus_return, target, edit_button_ref);
    });

    let save_state = state.clone();
    let save_id = id.clone();
    let on_save =
        move |_| save_queued_edit(&save_state, agent_ref, &save_id, queued_edit, focus_return);
    let key_state = state.clone();
    let key_id = id.clone();
    let on_keydown = move |event: leptos::ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.prevent_default();
            close_queued_edit(queued_edit, focus_return);
        } else if event.key() == "Enter" && (event.meta_key() || event.ctrl_key()) {
            event.prevent_default();
            save_queued_edit(&key_state, agent_ref, &key_id, queued_edit, focus_return);
        }
    };
    let value_id = id.clone();
    let input_id = id.clone();
    let notice_id = id;

    view! {
        <div class="queued-message-item">
            <div class="queued-message-display" hidden=move || is_editing.get()>
                <span class="queued-message-preview">{preview}</span>
                <button
                    type="button"
                    class="queued-message-btn queued-message-edit"
                    node_ref=edit_button_ref
                    aria-label="Edit queued message"
                    hidden=move || !editable.get()
                    disabled=move || queued_edit.get().is_some()
                    on:click=on_edit
                >
                    "Edit"
                </button>
                <button
                    type="button"
                    class="queued-message-btn queued-message-send-now"
                    title="Send this message next"
                    aria-label="Send queued message next"
                    on:click=on_send_now
                >
                    "↑ Send next"
                </button>
                <button
                    type="button"
                    class="queued-message-btn queued-message-delete"
                    title="Delete this queued message"
                    aria-label="Delete queued message"
                    on:click=on_delete
                >
                    "× Delete"
                </button>
            </div>
            <div class="queued-message-editor" hidden=move || !is_editing.get()>
                    <textarea
                        node_ref=editor_ref
                        class="queued-message-textarea"
                        rows=1
                        aria-label="Edit queued message"
                        prop:value=move || queued_edit.with(|draft| {
                            let active = agent_ref.get_untracked();
                            draft.as_ref().filter(|draft| {
                                active.as_ref() == Some(&draft.owner) && draft.id == value_id
                            })
                                .map(|draft| draft.message.clone()).unwrap_or_default()
                        })
                        on:input=move |event| {
                            let textarea = event_target::<web_sys::HtmlTextAreaElement>(&event);
                            let value = textarea.value();
                            queued_edit.update(|draft| {
                                let active = agent_ref.get_untracked();
                                if let Some(draft) = draft
                                    && active.as_ref() == Some(&draft.owner)
                                    && draft.id == input_id
                                {
                                    draft.message = value;
                                    draft.error = None;
                                }
                            });
                            resize_queued_editor(&textarea);
                        }
                        on:keydown=on_keydown
                    />
                    {move || queued_edit.with(|draft| {
                        let active = agent_ref.get_untracked();
                        let Some(draft) = draft.as_ref().filter(|draft| {
                            active.as_ref() == Some(&draft.owner) && draft.id == notice_id
                        }) else {
                            return view! { <span></span> }.into_any();
                        };
                        if draft.missing {
                            view! {
                                <div class="queued-message-recovery" role="status">
                                    <span>"This message left the queue. Your edit is still here; copy it before closing."</span>
                                    <button
                                        type="button"
                                        class="queued-message-btn"
                                        on:click=move |_| {
                                            let text = queued_edit.with_untracked(|draft| {
                                                draft.as_ref().map(|draft| draft.message.clone()).unwrap_or_default()
                                            });
                                            copy_queued_draft(text, copy_status);
                                        }
                                    >
                                        {move || copy_status.get()}
                                    </button>
                                </div>
                            }.into_any()
                        } else if let Some(error) = &draft.error {
                            view! { <div class="queued-message-error" role="alert">{error.clone()}</div> }.into_any()
                        } else {
                            view! { <span></span> }.into_any()
                        }
                    })}
                    <div class="queued-message-edit-actions">
                        <button
                            type="button"
                            class="queued-message-btn queued-message-save"
                            disabled=move || queued_edit.with(|draft| draft.as_ref().is_none_or(|draft| draft.saving || draft.missing))
                            on:click=on_save
                        >
                            {move || if queued_edit.with(|draft| draft.as_ref().is_some_and(|draft| draft.saving)) { "Saving…" } else { "Save" }}
                        </button>
                        <button
                            type="button"
                            class="queued-message-btn"
                            on:click=move |_| close_queued_edit(queued_edit, focus_return)
                        >
                            "Cancel"
                        </button>
                    </div>
            </div>
        </div>
    }
}

// ── Shared live-row formatting helpers ──────────────────────────────────
// Moved here from `tool_card` together with the live rows themselves; the
// tray is now the only surface that renders live per-agent detail.

fn token_usage_has_content(tokens: &protocol::TokenUsage) -> bool {
    tokens.input_tokens > 0
        || tokens.output_tokens > 0
        || tokens.cached_prompt_tokens.unwrap_or(0) > 0
        || tokens.cache_creation_input_tokens.unwrap_or(0) > 0
        || tokens.reasoning_tokens.unwrap_or(0) > 0
}

enum AgentTokenUsageDisplay<'a> {
    Split(&'a protocol::TokenUsage),
    TotalOnly(u64),
}

fn agent_token_usage_display(stats: &AgentActivityStats) -> Option<AgentTokenUsageDisplay<'_>> {
    if let Some(total) = stats
        .token_usage_total_only
        .filter(|total| *total >= stats.token_usage.total_tokens)
    {
        Some(AgentTokenUsageDisplay::TotalOnly(total))
    } else if token_usage_has_content(&stats.token_usage) {
        Some(AgentTokenUsageDisplay::Split(&stats.token_usage))
    } else {
        None
    }
}

fn stats_has_content(stats: &AgentActivityStats) -> bool {
    stats.tool_calls > 0 || agent_token_usage_display(stats).is_some()
}

/// Render an agent row's server-owned stats line: the running tool-call count
/// and either split token usage or the provider's authoritative total-only
/// cumulative.
///
/// A tool-call-only agent shows just its tool-call count, never a fake
/// `↑0 · ↓0` badge.
fn agent_control_stats_line(stats: AgentActivityStats) -> AnyView {
    let tool_label = if stats.tool_calls == 1 {
        "1 tool call".to_owned()
    } else {
        format!("{} tool calls", stats.tool_calls)
    };
    let token_spans = match agent_token_usage_display(&stats) {
        Some(AgentTokenUsageDisplay::Split(tokens)) => {
            let (input_text, output_text, tooltip) = token_badge_data(tokens);
            Some(
                view! {
                    <span class="token-sep">"\u{00b7}"</span>
                    <span class="token-stat token-stat-input" title=tooltip>{input_text}</span>
                    <span class="token-sep">"\u{00b7}"</span>
                    <span class="token-stat token-stat-output">{output_text}</span>
                }
                .into_any(),
            )
        }
        Some(AgentTokenUsageDisplay::TotalOnly(total)) => Some(
            view! {
                <span class="token-sep">"\u{00b7}"</span>
                <span
                    class="token-stat token-stat-input token-stat-total"
                    title="Provider-reported cumulative total; input/output split unavailable"
                    aria-label=format!(
                        "{total} total tokens; input/output split unavailable"
                    )
                >
                    {format!("\u{03a3}{}", format_compact(total))}
                </span>
            }
            .into_any(),
        ),
        None => None,
    };
    view! {
        <div class="tool-live-agent-stats">
            <span class="tool-live-agent-stats-tools">{tool_label}</span>
            {token_spans}
        </div>
    }
    .into_any()
}

/// Render the server-owned activity summary/status for an enabled agent row.
/// Returns `Some` for every enabled state that has something to show — summary
/// text (`Fresh`, `Stale`, `Pending`/`Error` with a previous summary) or a
/// status placeholder (`Pending` → "summarizing…", `Error` → "summary
/// unavailable"). Only `Disabled` and `Empty` return `None`. Crucially, when
/// summaries are enabled the row shows this and *never* the output line, so a
/// no-text state must surface a status here rather than leaking the output.
/// The freshness/stale/error framing comes straight from the server enum; the
/// frontend only formats the timestamp for display.
fn agent_activity_summary_view(state: AgentActivitySummaryState) -> Option<AnyView> {
    match state {
        AgentActivitySummaryState::Disabled | AgentActivitySummaryState::Empty => None,
        AgentActivitySummaryState::Pending { previous, .. } => match previous {
            Some(summary) => Some(
                view! {
                    <div class="tool-live-agent-summary">
                        <span class="tool-live-agent-summary-text">{summary.text}</span>
                        <span class="tool-live-agent-summary-meta updating">"updating\u{2026}"</span>
                    </div>
                }
                .into_any(),
            ),
            None => Some(
                view! {
                    <div class="tool-live-agent-summary">
                        <span class="tool-live-agent-summary-meta pending">"summarizing\u{2026}"</span>
                    </div>
                }
                .into_any(),
            ),
        },
        AgentActivitySummaryState::Fresh { summary } => {
            let freshness = format_summary_age(&summary);
            Some(
                view! {
                    <div class="tool-live-agent-summary">
                        <span class="tool-live-agent-summary-text">{summary.text}</span>
                        <span class="tool-live-agent-summary-meta">{freshness}</span>
                    </div>
                }
                .into_any(),
            )
        }
        AgentActivitySummaryState::Stale { summary, reason } => {
            let hint = match reason {
                AgentActivitySummaryStaleReason::NewActivity => "stale \u{00b7} new activity",
                AgentActivitySummaryStaleReason::MaxAge => "stale",
            };
            Some(
                view! {
                    <div class="tool-live-agent-summary">
                        <span class="tool-live-agent-summary-text">{summary.text}</span>
                        <span class="tool-live-agent-summary-meta stale">{hint}</span>
                    </div>
                }
                .into_any(),
            )
        }
        AgentActivitySummaryState::Error { previous, .. } => Some(
            view! {
                <div class="tool-live-agent-summary">
                    {previous.map(|summary| {
                        view! {
                            <span class="tool-live-agent-summary-text">{summary.text}</span>
                        }
                    })}
                    <span class="tool-live-agent-summary-meta error">"summary unavailable"</span>
                </div>
            }
            .into_any(),
        ),
    }
}

/// Compact "updated Ns ago" freshness label derived from the summary's
/// `generated_at_ms`. Mirrors the relative-time scheme used elsewhere in chat.
fn format_summary_age(summary: &AgentActivitySummary) -> String {
    if summary.generated_at_ms == 0 {
        return "updated just now".to_owned();
    }
    let now_ms = js_sys::Date::now() as u64;
    let diff_secs = now_ms.saturating_sub(summary.generated_at_ms) / 1000;
    if diff_secs < 60 {
        "updated just now".to_owned()
    } else if diff_secs < 3600 {
        format!("updated {}m ago", diff_secs / 60)
    } else if diff_secs < 86400 {
        format!("updated {}h ago", diff_secs / 3600)
    } else {
        format!("updated {}d ago", diff_secs / 86400)
    }
}

fn count_label(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn streaming_preview(text: &str) -> Option<String> {
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        None
    } else {
        Some(truncate_inline(&compact, 140))
    }
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}\u{2026}")
    } else {
        truncated
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::components::tool_card::test_utils::{
        cancelled_completion, count, failed_completion, make_container, next_tick,
        succeeded_completion, text,
    };
    use crate::dispatch::{ChatEventSource, apply_chat_event, apply_chat_event_from};
    use crate::state::{AgentInfo, ToolCallId};
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentActivityStatsPayload, AgentControlProgressKind, AgentId, AgentOrigin, BackendKind,
        ChatEvent, Envelope, MessageOrigin, OperationCancelledData, QueuedMessageEntry, ReviewId,
        StreamPath, ToolProgressData,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    const PROD_STYLES: &str = include_str!("../../styles.css");

    fn ensure_styles_loaded() {
        let document = web_sys::window().unwrap().document().unwrap();
        if document
            .get_element_by_id("test-prod-styles-inflight-tray")
            .is_none()
        {
            let style = document.create_element("style").unwrap();
            style.set_id("test-prod-styles-inflight-tray");
            style.set_text_content(Some(PROD_STYLES));
            document.head().unwrap().append_child(&style).unwrap();
        }
    }

    fn is_perceivably_visible(element: &web_sys::Element) -> bool {
        let rect = element.get_bounding_client_rect();
        let display = web_sys::window()
            .unwrap()
            .get_computed_style(element)
            .unwrap()
            .unwrap()
            .get_property_value("display")
            .unwrap();
        display != "none" && rect.width() > 0.0 && rect.height() > 0.0
    }

    struct StalledAnimationFrames {
        original: wasm_bindgen::JsValue,
    }

    impl Drop for StalledAnimationFrames {
        fn drop(&mut self) {
            let window = web_sys::window().unwrap();
            js_sys::Reflect::set(
                window.as_ref(),
                &wasm_bindgen::JsValue::from_str("requestAnimationFrame"),
                &self.original,
            )
            .unwrap();
        }
    }

    fn stall_animation_frames() -> StalledAnimationFrames {
        let window = web_sys::window().unwrap();
        let property = wasm_bindgen::JsValue::from_str("requestAnimationFrame");
        let original = js_sys::Reflect::get(window.as_ref(), &property).unwrap();
        let stalled = js_sys::Function::new_with_args("_callback", "return 1;");
        js_sys::Reflect::set(window.as_ref(), &property, stalled.as_ref()).unwrap();
        StalledAnimationFrames { original }
    }

    fn reveal_editor_on_next_task(editor: &HtmlElement) {
        editor.style().set_property("display", "none").unwrap();
        let editor = editor.clone();
        let callback = Closure::once_into_js(move || {
            editor.style().remove_property("display").unwrap();
        });
        web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
            .unwrap();
    }

    fn set_editor_value(editor: &web_sys::HtmlTextAreaElement, value: &str) {
        editor.set_value(value);
        editor
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
    }

    fn install_send_stub() {
        js_sys::eval(
            r#"
            (function() {
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__queuedEditRequest = null;
                window.__TAURI__.core.invoke = function(cmd, args) {
                    if (cmd === "send_host_line") {
                        const frame = JSON.parse(args.line);
                        if (frame.kind === "edit_queued_message") {
                            window.__queuedEditRequest = frame.payload.request_id;
                        }
                    }
                    return Promise.resolve();
                };
            })();
            "#,
        )
        .expect("install send stub");
    }

    fn parent_ref() -> ActiveAgentRef {
        ActiveAgentRef {
            host_id: "host-1".to_owned(),
            agent_id: AgentId("agent-parent".to_owned()),
        }
    }

    fn child_agent(agent_id: &str, name: &str) -> AgentInfo {
        AgentInfo {
            owner: None,
            tyde_permissions: Default::default(),
            host_id: "host-1".to_owned(),
            agent_id: AgentId(agent_id.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::AgentControl,
            backend_kind: BackendKind::Codex,
            workspace_roots: vec!["/tmp/work".to_owned()],
            project_id: None,
            parent_agent_id: Some(parent_ref().agent_id),
            team_member_id: None,
            session_id: None,
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 1,
            instance_stream: StreamPath(format!("/agents/{agent_id}")),
            started: true,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: false,
        }
    }

    fn parent_agent() -> AgentInfo {
        AgentInfo {
            parent_agent_id: None,
            ..child_agent("agent-parent", "Parent")
        }
    }

    /// Mark a child as actively running. The tray is active-only (product
    /// decision 2026-07): idle/failed children render nothing, so fixtures
    /// that pin row *detail* (summaries, stats, backend/model) must keep
    /// their child active or the row — correctly — vanishes.
    fn set_turn_active(state: &AppState, agent_id: &str) {
        state.agent_turn_active.update(|map| {
            map.insert(AgentId(agent_id.to_owned()), true);
        });
    }

    fn mount_tray(setup: impl FnOnce(&AppState) + 'static) -> (HtmlElement, AppState) {
        // The tray persists its expanded state; clear it so one test's
        // expansion can't leak into the next.
        if let Some(storage) = local_storage() {
            let _ = storage.remove_item(STORAGE_INFLIGHT_TRAY_EXPANDED);
        }
        let state = AppState::new();
        setup(&state);
        let container = make_container();
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state);
            let agent_ref = Signal::derive(|| Some(parent_ref()));
            view! { <InflightTray agent_ref=agent_ref /> }
        });
        handle.forget();
        (container, state)
    }

    /// Ensure the tray body is visible. The tray starts expanded by
    /// default, so this is normally a no-op; it clicks the header only
    /// when something left the tray collapsed. (It used to click
    /// unconditionally back when collapsed was the default — an
    /// unconditional click would now toggle the tray shut instead.)
    async fn expand(container: &HtmlElement) {
        if container
            .query_selector(".inflight-tray-body")
            .unwrap()
            .is_some()
        {
            return;
        }
        let header = container
            .query_selector(".inflight-tray-header")
            .unwrap()
            .expect("tray header exists")
            .dyn_into::<HtmlElement>()
            .unwrap();
        header.click();
        next_tick().await;
    }

    /// The tray starts expanded: a fresh session (no persisted choice)
    /// must show the live rows with zero interaction — a collapsed
    /// one-liner hides what the surface exists to show. Collapsing is an
    /// explicit click and persists as the user's choice.
    #[wasm_bindgen_test]
    async fn tray_starts_expanded_and_collapse_persists() {
        let (container, _state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Builder")));
            state.agent_turn_active.update(|map| {
                map.insert(AgentId("agent-a".to_owned()), true);
            });
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray-body"),
            1,
            "tray body is visible without any interaction"
        );
        let body = text(&container);
        assert!(
            body.contains("Builder") && body.contains("Running"),
            "live rows render immediately on a fresh session: {body}"
        );

        let header = container
            .query_selector(".inflight-tray-header")
            .unwrap()
            .expect("tray header exists")
            .dyn_into::<HtmlElement>()
            .unwrap();
        header.click();
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray-body"),
            0,
            "clicking the header collapses the tray"
        );
        assert!(
            !load_expanded(),
            "the explicit collapse persists as the user's choice"
        );
    }

    /// The common case — nothing in flight — must cost zero chrome: no tray
    /// element at all, not an empty shell.
    #[wasm_bindgen_test]
    async fn tray_hidden_when_nothing_in_flight() {
        let (container, _state) = mount_tray(|_| {});
        next_tick().await;
        assert_eq!(count(&container, ".inflight-tray"), 0, "no tray when idle");
    }

    /// A running child agent produces the collapsed count line and, once
    /// expanded, exactly one live row naming the agent with its status.
    #[wasm_bindgen_test]
    async fn running_child_renders_one_live_row_and_count() {
        let (container, _state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Builder")));
            state.agent_turn_active.update(|map| {
                map.insert(AgentId("agent-a".to_owned()), true);
            });
        });
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 running"),
            "collapsed line reports the running count: {body}"
        );

        expand(&container).await;
        assert_eq!(
            count(&container, ".inflight-tray-row"),
            1,
            "exactly one live row for one child"
        );
        let body = text(&container);
        assert!(
            body.contains("Builder") && body.contains("Running"),
            "the row names the agent with live status: {body}"
        );
    }

    /// A queued message is in-flight state: it must appear in the tray with
    /// its preview and actions, and be counted in the collapsed line.
    #[wasm_bindgen_test]
    async fn queued_message_renders_with_actions() {
        let (container, _state) = mount_tray(|state| {
            state.agent_message_queue.update(|queue| {
                queue.insert(
                    parent_ref().agent_id,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: true,
                        id: QueuedMessageId("q-1".to_owned()),
                        message: "also fix the flaky test".to_owned(),
                        images: Vec::new(),
                        origin: None,
                    }],
                );
            });
        });
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 queued until project move completes"),
            "collapsed line reports the queued count: {body}"
        );

        expand(&container).await;
        let body = text(&container);
        assert!(
            body.contains("also fix the flaky test"),
            "the queued message preview is visible: {body}"
        );
        assert_eq!(
            count(&container, ".queued-message-send-now"),
            1,
            "send-next action present"
        );
        assert_eq!(
            count(&container, ".queued-message-delete"),
            1,
            "delete action present"
        );
        assert_eq!(count(&container, ".queued-message-edit"), 1);
        assert!(body.contains("Send next") && body.contains("Delete"));
    }

    #[wasm_bindgen_test]
    async fn queued_edit_is_inline_guarded_and_recovers_after_drain() {
        ensure_styles_loaded();
        install_send_stub();
        let (container, state) = mount_tray(|state| {
            state.agents.update(|agents| agents.push(parent_agent()));
            state.agent_message_queue.update(|queue| {
                queue.insert(
                    parent_ref().agent_id,
                    vec![
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-user".to_owned()),
                            message: "editable draft".to_owned(),
                            images: Vec::new(),
                            origin: Some(MessageOrigin::User),
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-supervisor".to_owned()),
                            message: "supervisor kick".to_owned(),
                            images: Vec::new(),
                            origin: Some(MessageOrigin::Supervisor),
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-review".to_owned()),
                            message: "review follow-up".to_owned(),
                            images: Vec::new(),
                            origin: Some(MessageOrigin::Review {
                                feedback: Some(Box::new(protocol::ReviewFeedback {
                                    project_id: protocol::ProjectId("garden".to_owned()),
                                    backend_kind: BackendKind::Codex,
                                    instructions: None,
                                    comments: vec![protocol::ReviewFeedbackComment {
                                        location: protocol::ReviewLocation {
                                            root: protocol::ProjectRootPath("/garden".to_owned()),
                                            relative_path: "main.css".to_owned(),
                                            target: protocol::ReviewTarget::UnstagedDiff,
                                            anchor: protocol::ReviewAnchor::File,
                                        },
                                        body: "Reuse the style.".to_owned(),
                                        excerpt: Vec::new(),
                                    }],
                                })),
                                review_id: ReviewId("review-1".to_owned()),
                            }),
                        },
                    ],
                );
            });
        });
        next_tick().await;

        let buttons = container
            .query_selector_all(".queued-message-edit")
            .unwrap();
        assert_eq!(buttons.length(), 3);
        let user_edit = buttons.item(0).unwrap().dyn_into::<HtmlElement>().unwrap();
        let supervisor_edit = buttons
            .item(1)
            .unwrap()
            .dyn_into::<web_sys::Element>()
            .unwrap();
        let review_edit = buttons
            .item(2)
            .unwrap()
            .dyn_into::<web_sys::Element>()
            .unwrap();
        assert!(supervisor_edit.has_attribute("hidden"));
        assert!(
            !is_perceivably_visible(&supervisor_edit),
            "the Supervisor edit control must occupy no visible geometry"
        );
        assert!(
            is_perceivably_visible(&review_edit),
            "Review-origin entries remain user-editable"
        );
        let preview = container.text_content().unwrap();
        assert!(preview.contains("Review · 1 comment") && !preview.contains("review follow-up"));
        user_edit.focus().unwrap();
        assert!(
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element()
                .unwrap()
                .is_same_node(Some(&user_edit)),
            "keyboard activation starts from the visible Edit button"
        );
        user_edit.click();
        next_tick().await;
        next_tick().await;

        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-textarea")
            .unwrap()
            .expect("edit expands inside the queued row")
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "editable draft");
        assert_eq!(editor.rows(), 1);
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("editing moves focus to the textarea");
        assert!(active.is_same_node(Some(&editor)));
        let row = editor.closest(".queued-message-item").unwrap().unwrap();
        assert!(
            !is_perceivably_visible(
                &row.query_selector(".queued-message-display")
                    .unwrap()
                    .unwrap()
            ),
            "the queued display occupies no geometry while its editor is open"
        );
        assert!(
            is_perceivably_visible(
                &row.query_selector(".queued-message-editor")
                    .unwrap()
                    .unwrap()
            ),
            "the inline editor is visibly expanded"
        );
        let one_line_height = editor.get_bounding_client_rect().height();
        assert!(
            editor.scroll_height() <= editor.client_height(),
            "a one-line value is not clipped"
        );

        set_editor_value(
            &editor,
            &format!(
                "wrapped content {}\nexplicit second line",
                "word ".repeat(45)
            ),
        );
        let grown_height = editor.get_bounding_client_rect().height();
        assert!(
            grown_height > one_line_height,
            "wrapping and explicit lines visibly grow the editor"
        );
        set_editor_value(
            &editor,
            &(1..=10)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let ten_line_height = editor.get_bounding_client_rect().height();
        assert!(ten_line_height > grown_height);
        set_editor_value(
            &editor,
            &(1..=14)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let overflow_height = editor.get_bounding_client_rect().height();
        assert!(
            (overflow_height - ten_line_height).abs() < 1.1,
            "the editor stops growing at ten visible lines"
        );
        assert!(editor.scroll_height() > editor.client_height());
        let overflow = web_sys::window()
            .unwrap()
            .get_computed_style(&editor)
            .unwrap()
            .unwrap()
            .get_property_value("overflow-y")
            .unwrap();
        assert_eq!(
            overflow, "auto",
            "content beyond ten lines scrolls internally"
        );

        let _stalled_animation_frames = stall_animation_frames();
        let escape = web_sys::KeyboardEventInit::new();
        escape.set_key("Escape");
        editor
            .dispatch_event(
                &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &escape)
                    .unwrap(),
            )
            .unwrap();
        next_tick().await;
        next_tick().await;
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("focus returns to Edit after Escape");
        assert!(active.is_same_node(Some(&user_edit)));
        let editor_shell: HtmlElement = row
            .query_selector(".queued-message-editor")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        reveal_editor_on_next_task(&editor_shell);
        user_edit.click();
        next_tick().await;
        next_tick().await;
        let reopened_editor: web_sys::HtmlTextAreaElement = row
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after Escape focuses the textarea");
        assert!(active.is_same_node(Some(&reopened_editor)));
        container
            .query_selector(".queued-message-edit-actions button:last-child")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        next_tick().await;
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("focus returns to Edit after Cancel");
        assert!(active.is_same_node(Some(&user_edit)));
        reveal_editor_on_next_task(&editor_shell);
        user_edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = row
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after Cancel focuses the textarea");
        assert!(active.is_same_node(Some(&editor)));
        assert!(
            editor
                .get_attribute("style")
                .unwrap_or_default()
                .contains("height:")
        );

        set_editor_value(&editor, "");
        container
            .query_selector(".queued-message-save")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(text(&container).contains("Add text or keep at least one image"));

        set_editor_value(&editor, "dirty\nedit\nkept");
        let plain_enter = web_sys::KeyboardEventInit::new();
        plain_enter.set_key("Enter");
        plain_enter.set_cancelable(true);
        assert!(
            editor
                .dispatch_event(
                    &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict(
                        "keydown",
                        &plain_enter,
                    )
                    .unwrap(),
                )
                .unwrap(),
            "plain Enter must remain a textarea newline"
        );
        let save_chord = web_sys::KeyboardEventInit::new();
        save_chord.set_key("Enter");
        save_chord.set_ctrl_key(true);
        save_chord.set_cancelable(true);
        assert!(
            !editor
                .dispatch_event(
                    &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict(
                        "keydown",
                        &save_chord,
                    )
                    .unwrap(),
                )
                .unwrap(),
            "Ctrl+Enter must be consumed by Save"
        );
        state.agent_message_queue.update(|queue| {
            queue
                .get_mut(&parent_ref().agent_id)
                .unwrap()
                .retain(|entry| entry.id.0 != "q-user");
        });
        next_tick().await;

        let recovered: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-editor:not([hidden]) .queued-message-textarea")
            .unwrap()
            .expect("a drained row retains its dirty inline editor")
            .dyn_into()
            .unwrap();
        assert_eq!(recovered.value(), "dirty\nedit\nkept");
        assert!(text(&container).contains("This message left the queue"));
        assert!(text(&container).contains("Copy draft"));

        state.agent_message_queue.update(|queue| {
            queue.get_mut(&parent_ref().agent_id).unwrap().insert(
                0,
                QueuedMessageEntry {
                    queued_for_project_move: false,
                    id: QueuedMessageId("q-user".to_owned()),
                    message: "server row returned".to_owned(),
                    images: Vec::new(),
                    origin: Some(MessageOrigin::User),
                },
            );
        });
        next_tick().await;
        assert_eq!(recovered.value(), "dirty\nedit\nkept");
        assert!(text(&container).contains("returned to the queue"));
        assert!(
            !text(&container).contains("This message left the queue"),
            "a reappearing matching row clears the missing state"
        );

        let init = web_sys::KeyboardEventInit::new();
        init.set_key("Escape");
        recovered
            .dispatch_event(
                &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &init)
                    .unwrap(),
            )
            .unwrap();
        next_tick().await;
        let closed_editor = container
            .query_selector(".queued-message-editor")
            .unwrap()
            .unwrap();
        assert!(closed_editor.has_attribute("hidden"));
        assert!(
            !is_perceivably_visible(&closed_editor),
            "Escape hides the editor without leaving flex geometry behind"
        );
    }

    #[wasm_bindgen_test]
    async fn queued_save_confirmation_preserves_newer_typing_and_restores_focus() {
        ensure_styles_loaded();
        install_send_stub();
        let (container, state) = mount_tray(|state| {
            state.agents.update(|agents| agents.push(parent_agent()));
            state.agent_message_queue.update(|queue| {
                queue.insert(
                    parent_ref().agent_id,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-race".to_owned()),
                        message: "original".to_owned(),
                        images: Vec::new(),
                        origin: Some(MessageOrigin::User),
                    }],
                );
            });
        });
        next_tick().await;

        let edit: HtmlElement = container
            .query_selector(".queued-message-edit")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        edit.focus().unwrap();
        edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let save = || {
            container
                .query_selector(".queued-message-save")
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
        };
        set_editor_value(&editor, "too large");
        save().click();
        next_tick().await;
        let request_id = js_sys::eval("window.__queuedEditRequest")
            .unwrap()
            .as_string()
            .unwrap();
        let refusal = Envelope::from_payload(
            StreamPath("/host/queue-edit".to_owned()),
            FrameKind::CommandError,
            0,
            &protocol::CommandErrorPayload {
                workbench_reason: None,
                context: None,
                request_id: Some(request_id),
                stream: parent_agent().instance_stream,
                request_kind: FrameKind::EditQueuedMessage,
                operation: "edit_queued_message".to_owned(),
                code: protocol::CommandErrorCode::Conflict,
                message: "Queue size exceeded".to_owned(),
                fatal: false,
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, "host-1", refusal);
        next_tick().await;
        assert!(text(&container).contains("Queue size exceeded"));
        assert_eq!(editor.value(), "too large");
        assert!(!save().has_attribute("disabled"));
        set_editor_value(&editor, "submitted version");
        save().click();
        set_editor_value(&editor, "newer typing survives");
        next_tick().await;

        state.agent_message_queue.update(|queue| {
            queue.get_mut(&parent_ref().agent_id).unwrap()[0].message =
                "submitted version".to_owned();
        });
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "newer typing survives");
        assert!(text(&container).contains("newer edits are still here"));
        assert_eq!(
            container
                .query_selector(".queued-message-save")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Save",
            "confirmation of the submitted snapshot must not leave Saving wedged"
        );

        container
            .query_selector(".queued-message-save")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        state.agent_message_queue.update(|queue| {
            queue.get_mut(&parent_ref().agent_id).unwrap()[0].message =
                "external concurrent version".to_owned();
        });
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "newer typing survives");
        assert!(text(&container).contains("changed before this save was confirmed"));
        assert_eq!(
            container
                .query_selector(".queued-message-save")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Save"
        );

        container
            .query_selector(".queued-message-save")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        state.agent_message_queue.update(|queue| {
            queue.get_mut(&parent_ref().agent_id).unwrap()[0].message =
                "newer typing survives".to_owned();
        });
        let _stalled_animation_frames = stall_animation_frames();
        next_tick().await;
        next_tick().await;
        let display = container
            .query_selector(".queued-message-display")
            .unwrap()
            .unwrap();
        assert!(is_perceivably_visible(&display));
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("successful save returns focus to Edit");
        assert!(active.is_same_node(Some(&edit)));
        let editor_shell: HtmlElement = container
            .query_selector(".queued-message-editor")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        reveal_editor_on_next_task(&editor_shell);
        edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector(".queued-message-textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after confirmed save focuses the textarea");
        assert!(active.is_same_node(Some(&editor)));
    }

    /// Product decision (2026-07): the tray is active-only, so a failed
    /// child renders nothing here — not a pinned row, not a count. The
    /// failure's record lives in the transcript (agent error output and
    /// tool cards), which is where the old pinned-until-dismissed row
    /// pointed anyway.
    #[wasm_bindgen_test]
    async fn failed_child_is_not_shown() {
        let (container, _state) = mount_tray(|state| {
            let mut agent = child_agent("agent-b", "Broken Worker");
            agent.fatal_error = Some("backend crashed".to_owned());
            state.agents.update(|agents| agents.push(agent));
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "a failed child renders no tray at all"
        );
    }

    #[wasm_bindgen_test]
    async fn fatal_parent_hides_all_retained_inflight_state() {
        let (container, _state) = mount_tray(|state| {
            let mut parent = child_agent("agent-parent", "Terminated Parent");
            parent.parent_agent_id = None;
            parent.fatal_error = Some("backend crashed".to_owned());
            state.agents.update(|agents| {
                agents.push(parent);
                agents.push(child_agent("agent-child", "Running Child"));
            });
            set_turn_active(state, "agent-child");
            state.agent_message_queue.update(|queue| {
                queue.insert(
                    parent_ref().agent_id,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-fatal".to_owned()),
                        message: "do not send to the dead actor".to_owned(),
                        images: Vec::new(),
                        origin: None,
                    }],
                );
            });
            state.tool_progress.update(|map| {
                map.insert(
                    (parent_ref().agent_id, ToolCallId("call-fatal".to_owned())),
                    ArcRwSignal::new(ToolProgressData {
                        tool_call_id: "call-fatal".to_owned(),
                        execution_mode: ToolExecutionMode::Foreground,
                        cancellable: false,
                        update: ToolProgressUpdate::Workflow(WorkflowRunState {
                            workflow_name: "stale-workflow".to_owned(),
                            description: None,
                            script: None,
                            status: WorkflowRunStatus::Running,
                            summary: None,
                            total_tokens: 0,
                            tool_uses: 0,
                            duration_ms: 0,
                            agents: Vec::new(),
                        }),
                    }),
                );
            });
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "a fatal parent has no actionable work in flight"
        );
        assert_eq!(count(&container, ".queued-message-send-now"), 0);
        assert_eq!(count(&container, ".queued-message-delete"), 0);
    }

    /// A running workflow surfaces as a live row with its name and status,
    /// sourced from the same tool-progress store the workflow card reads.
    #[wasm_bindgen_test]
    async fn running_workflow_renders_named_row() {
        let (container, _state) = mount_tray(|state| {
            let run = WorkflowRunState {
                workflow_name: "review-changes".to_owned(),
                description: None,
                script: None,
                status: WorkflowRunStatus::Running,
                summary: None,
                total_tokens: 0,
                tool_uses: 0,
                duration_ms: 0,
                agents: Vec::new(),
            };
            state.tool_progress.update(|map| {
                map.insert(
                    (parent_ref().agent_id, ToolCallId("call-1".to_owned())),
                    ArcRwSignal::new(ToolProgressData {
                        tool_call_id: "call-1".to_owned(),
                        execution_mode: ToolExecutionMode::Foreground,
                        cancellable: false,
                        update: ToolProgressUpdate::Workflow(run),
                    }),
                );
            });
        });
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 running"),
            "collapsed line counts the workflow: {body}"
        );

        expand(&container).await;
        let body = text(&container);
        assert!(
            body.contains("review-changes"),
            "the workflow row is named: {body}"
        );
    }

    fn background_command_progress() -> ToolProgressData {
        ToolProgressData {
            tool_call_id: "toolu_bg_bash".to_owned(),
            execution_mode: ToolExecutionMode::Background,
            cancellable: false,
            update: ToolProgressUpdate::Other {
                payload: serde_json::json!({
                    "task_id": "task-bg",
                    "description": "./dev.sh check --locked",
                }),
            },
        }
    }

    fn command_request() -> ChatEvent {
        ChatEvent::ToolRequest(ToolRequest {
            tool_call_id: "toolu_bg_bash".to_owned(),
            tool_name: "run_command".to_owned(),
            tool_type: ToolRequestType::RunCommand {
                command: "./dev.sh check --locked".to_owned(),
                working_directory: "/tmp/work".to_owned(),
            },
        })
    }

    fn command_completion(result: ToolExecutionResult) -> ChatEvent {
        ChatEvent::ToolExecutionCompleted(succeeded_completion("toolu_bg_bash", result))
    }

    fn seed_command_declaration(state: &AppState) {
        apply_live(
            state,
            ChatEvent::StreamStart(protocol::StreamStartData {
                agent: "claude".to_owned(),
                model: None,
            }),
        );
        apply_live(
            state,
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: None,
                    timestamp: 1,
                    sender: protocol::MessageSender::Assistant {
                        agent: "claude".to_owned(),
                    },
                    content: "running command".to_owned(),
                    reasoning: None,
                    tool_calls: vec![protocol::ToolUseData {
                        tool_call_id: "toolu_bg_bash".to_owned(),
                        name: "run_command".to_owned(),
                        arguments: serde_json::json!({}),
                        content_offset: None,
                    }],
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                },
            }),
        );
    }

    fn seed_command_response(state: &AppState) {
        seed_command_declaration(state);
        apply_live(state, command_request());
    }

    fn apply_live(state: &AppState, event: ChatEvent) {
        apply_chat_event(state, "host-1", &parent_ref().agent_id, event);
    }

    #[wasm_bindgen_test]
    async fn pending_await_stays_visible_after_response_ends() {
        let (container, state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Awaited Worker")));
            set_turn_active(state, "agent-a");
        });
        let progress = |status| {
            ChatEvent::ToolProgress(ToolProgressData {
                tool_call_id: "await-held".to_owned(),
                execution_mode: ToolExecutionMode::Foreground,
                cancellable: false,
                update: ToolProgressUpdate::AgentControl(protocol::AgentControlProgress {
                    progress_kind: AgentControlProgressKind::Await,
                    agents: vec![protocol::AgentControlAgentRef {
                        agent_id: AgentId("agent-a".to_owned()),
                        name: None,
                    }],
                    status,
                }),
            })
        };
        // Bootstrap supplies active progress independently of paged history.
        apply_replay(
            &state,
            progress(protocol::AgentControlProgressStatus::Running),
        );
        next_tick().await;
        assert!(
            text(&container).contains("waiting on Awaited Worker"),
            "server-owned active wait must render without transcript entries"
        );
        let start = ChatEvent::StreamStart(protocol::StreamStartData {
            agent: "codex".to_owned(),
            model: None,
        });
        let request = ToolRequest {
            tool_call_id: "await-held".to_owned(),
            tool_name: "tyde_await_agents".to_owned(),
            tool_type: ToolRequestType::TydeAwaitAgents {
                agent_ids: vec![AgentId("agent-a".to_owned())],
            },
        };
        apply_live(&state, start.clone());
        apply_live(&state, ChatEvent::ToolRequest(request.clone()));
        next_tick().await;
        assert!(text(&container).contains("waiting on Awaited Worker"));

        // The real Codex exec yield ended its response 31 seconds into a
        // three-minute await; only the response ended, not the tool.
        apply_live(
            &state,
            ChatEvent::StreamEnd(protocol::StreamEndData {
                message: protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: None,
                    timestamp: 1,
                    sender: protocol::MessageSender::Assistant {
                        agent: "codex".to_owned(),
                    },
                    content: "Waiting for the QA child.".to_owned(),
                    reasoning: None,
                    tool_calls: vec![protocol::ToolUseData {
                        tool_call_id: request.tool_call_id.clone(),
                        name: request.tool_name.clone(),
                        arguments: json!({"agent_ids": ["agent-a"]}),
                        content_offset: None,
                    }],
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                },
            }),
        );
        next_tick().await;
        assert!(
            text(&container).contains("waiting on Awaited Worker"),
            "ending the response must not hide the still-running await"
        );
        apply_live(&state, start);
        next_tick().await;
        assert!(
            text(&container).contains("waiting on Awaited Worker"),
            "the next response must not displace the outstanding wait"
        );

        for status in [
            protocol::AgentControlProgressStatus::Completed,
            protocol::AgentControlProgressStatus::Failed,
            protocol::AgentControlProgressStatus::Stopped,
            protocol::AgentControlProgressStatus::Unknown,
        ] {
            apply_live(&state, progress(status));
            next_tick().await;
            assert!(
                !text(&container).contains("waiting on"),
                "a request without a result must not override server wait status"
            );
            apply_live(
                &state,
                progress(protocol::AgentControlProgressStatus::Running),
            );
            next_tick().await;
            assert!(text(&container).contains("waiting on Awaited Worker"));
        }

        apply_live(
            &state,
            ChatEvent::ToolExecutionCompleted(succeeded_completion(
                &request.tool_call_id,
                ToolExecutionResult::TydeAwaitAgents {
                    ready: vec![protocol::TydeAgentWaitStatus {
                        agent_id: AgentId("agent-a".to_owned()),
                        status: protocol::AgentControlStatus::Idle,
                    }],
                    still_thinking: vec![],
                },
            )),
        );
        next_tick().await;
        assert!(!text(&container).contains("waiting on"));
        assert!(text(&container).contains("1 running"));
    }

    fn apply_replay(state: &AppState, event: ChatEvent) {
        apply_chat_event_from(
            state,
            "host-1",
            &parent_ref().agent_id,
            event,
            ChatEventSource::Bootstrap,
        );
    }

    /// Deliver a "load earlier messages" page, exactly as the server answers a
    /// `FetchSessionHistory`: correlated against the request this client is
    /// waiting for, carrying older turns only.
    fn apply_history_page(state: &AppState, events: Vec<ChatEvent>) {
        let agent_id = parent_ref().agent_id;
        let request_id = protocol::HistoryPageRequestId("tray-page".to_owned());
        state.session_history.update(|map| {
            map.insert(
                agent_id.clone(),
                crate::state::SessionHistoryState {
                    message_count: 1,
                    oldest_seq: Some(20),
                    has_more_before: true,
                    pending_request: Some(crate::state::PendingHistoryRequest {
                        request_id: request_id.clone(),
                        before_seq: Some(20),
                    }),
                },
            );
        });
        let envelope = Envelope::from_payload(
            StreamPath("/agent/agent-parent/instance-1".to_owned()),
            protocol::FrameKind::SessionHistory,
            0,
            &protocol::SessionHistoryPayload {
                agent_id,
                request_id,
                request_before_seq: Some(20),
                events,
                has_more_before: false,
                oldest_seq: Some(1),
            },
        )
        .expect("session history envelope");
        crate::dispatch::dispatch_envelope(state, "host-1", envelope);
    }

    /// Scrolling back must not restart a command that already finished.
    ///
    /// A page is strictly older turns, so it carries the request and the
    /// progress snapshot that opened a background card but not the completion
    /// that closed it — that landed in a newer turn than the page covers.
    /// Replaying the snapshot as live state put the command back in the tray as
    /// "Running" with no event left that could ever remove it: the row stayed
    /// for the rest of the session, and its stop button had nothing to stop.
    #[wasm_bindgen_test]
    async fn history_page_does_not_resurrect_a_finished_background_command() {
        let (container, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray"),
            1,
            "the running background command is in the tray to begin with"
        );

        apply_live(
            &state,
            command_completion(ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "done".to_owned(),
                stderr: String::new(),
            }),
        );
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "the finished command leaves the tray"
        );

        apply_history_page(
            &state,
            vec![
                ChatEvent::StreamEnd(protocol::StreamEndData {
                    message: protocol::ChatMessage {
                        inline_images: Vec::new(),
                        origin: None,
                        message_id: None,
                        timestamp: 1,
                        sender: protocol::MessageSender::Assistant {
                            agent: "claude".to_owned(),
                        },
                        content: "running command".to_owned(),
                        reasoning: None,
                        tool_calls: vec![protocol::ToolUseData {
                            tool_call_id: "toolu_bg_bash".to_owned(),
                            name: "run_command".to_owned(),
                            arguments: serde_json::json!({}),
                            content_offset: None,
                        }],
                        model_info: None,
                        token_usage: None,
                        context_breakdown: None,
                        images: None,
                    },
                }),
                command_request(),
                ChatEvent::ToolProgress(background_command_progress()),
            ],
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "an older page must not put a finished background command back in the tray"
        );
        assert!(
            state.tool_progress.with_untracked(|map| map.is_empty()),
            "an older page must not seed live progress state"
        );
    }

    #[wasm_bindgen_test]
    async fn foreground_command_never_creates_tray_held_or_after_replay() {
        let (container, state) = mount_tray(seed_command_response);
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "a held foreground ToolRequest has no normalized background row"
        );

        apply_live(
            &state,
            command_completion(ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "done".to_owned(),
                stderr: String::new(),
            }),
        );
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "foreground completion must remain tray-free"
        );

        let (replayed_container, _replayed_state) = mount_tray(|state| {
            seed_command_response(state);
            apply_replay(
                state,
                command_completion(ToolExecutionResult::RunCommand {
                    exit_code: 0,
                    stdout: "done".to_owned(),
                    stderr: String::new(),
                }),
            );
        });
        next_tick().await;
        assert_eq!(
            count(&replayed_container, ".inflight-tray"),
            0,
            "terminal foreground replay must not synthesize a tray row"
        );
    }

    #[wasm_bindgen_test]
    async fn genuine_background_command_renders_once_then_stays_gone_after_replay() {
        let (container, state) = mount_tray(seed_command_declaration);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        // Progress is allowed to precede its card. Force the derived snapshot
        // to observe that state before the request arrives: a same-tick request
        // hides the missing reactive dependency this flow guards.
        next_tick().await;
        apply_live(&state, command_request());
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray-row"),
            1,
            "one Running update renders exactly one command row"
        );
        let running_body = text(&container);
        let named = running_body.matches("./dev.sh check --locked").count() == 1;

        apply_live(
            &state,
            command_completion(ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "done".to_owned(),
                stderr: String::new(),
            }),
        );
        next_tick().await;
        let remaining = count(&container, ".inflight-tray");
        let completed_body = text(&container);

        let (replayed_container, _replayed_state) = mount_tray(|state| {
            seed_command_response(state);
            apply_replay(
                state,
                ChatEvent::ToolProgress(background_command_progress()),
            );
            apply_replay(
                state,
                command_completion(ToolExecutionResult::RunCommand {
                    exit_code: 0,
                    stdout: "done".to_owned(),
                    stderr: String::new(),
                }),
            );
        });
        next_tick().await;
        assert!(
            named && remaining == 0,
            "a progress-before-request command must acquire its real title and leave on \
             completion; named={named}, remaining trays={remaining}, running={running_body:?}, \
             completed={completed_body:?}"
        );
        assert_eq!(
            count(&replayed_container, ".inflight-tray"),
            0,
            "terminal transcript replay must not resurrect the command row"
        );
    }

    #[wasm_bindgen_test]
    async fn terminal_completion_clears_command_when_its_card_is_unavailable() {
        let (container, state) = mount_tray(|_| {});
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray-row"),
            1,
            "background progress renders a running command"
        );

        apply_live(
            &state,
            command_completion(ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "done".to_owned(),
                stderr: String::new(),
            }),
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "an authoritative terminal event must clear live work even when its historical card is unavailable"
        );
    }

    /// The stop affordance follows the backend's own claim about the card, not
    /// the mere fact that a command is running. Offering it on a card nothing
    /// can address gives the user a button that silently does nothing.
    #[wasm_bindgen_test]
    async fn stop_button_appears_only_on_a_cancellable_command() {
        const STOP: &str = "button[aria-label='Stop this background command']";

        let (plain, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;
        assert_eq!(
            count(&plain, ".inflight-tray-row"),
            1,
            "the non-cancellable command still renders its row"
        );
        assert_eq!(
            count(&plain, STOP),
            0,
            "a command the backend cannot stop offers no stop button"
        );

        let (cancellable, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(ToolProgressData {
                cancellable: true,
                ..background_command_progress()
            }),
        );
        next_tick().await;
        assert_eq!(
            count(&cancellable, ".inflight-tray-row"),
            1,
            "marking the command cancellable does not duplicate its row"
        );
        assert_eq!(
            count(&cancellable, STOP),
            1,
            "a cancellable command offers exactly one stop button"
        );
        let body = text(&cancellable);
        assert!(
            body.contains("./dev.sh check --locked"),
            "the stop button does not displace the command it stops: {body}"
        );
    }

    /// Cancelling a turn leaves its sub-agents and workflows running, so each
    /// of their rows needs its own stop, naming exactly the call it stops.
    #[wasm_bindgen_test]
    async fn stop_button_stops_one_sub_agent_or_workflow() {
        js_sys::eval(
            r#"
            window.__TAURI__ = window.__TAURI__ || {};
            window.__TAURI__.core = window.__TAURI__.core || {};
            window.__stopped = [];
            window.__TAURI__.core.invoke = function(cmd, args) {
                if (cmd === "send_host_line") {
                    const frame = JSON.parse(args.line);
                    if (frame.kind === "cancel_background_task") {
                        window.__stopped.push(frame.payload.tool_call_id);
                    }
                }
                return Promise.resolve();
            };
            "#,
        )
        .expect("install send stub");
        let child = |call: &str, agent: &str, cancellable| ToolProgressData {
            tool_call_id: call.to_owned(),
            execution_mode: ToolExecutionMode::Background,
            cancellable,
            update: ToolProgressUpdate::SubAgent(SubAgentProgress {
                backend_kind: None,
                agent_id: AgentId(agent.to_owned()),
                agent_name: agent.to_owned(),
                last_tool_name: None,
                tool_calls: 0,
                completed: false,
                status: protocol::SubAgentProgressStatus::Running,
            }),
        };
        let (container, _state) = mount_tray(move |state| {
            state.agents.update(|agents| {
                agents.push(parent_agent());
                agents.push(child_agent("agent-a", "Builder"));
                agents.push(child_agent("agent-b", "Reviewer"));
            });
            set_turn_active(state, "agent-a");
            set_turn_active(state, "agent-b");
            seed_progress(state, child("call-a", "agent-a", true));
            seed_progress(state, child("call-b", "agent-b", false));
            seed_progress(
                state,
                ToolProgressData {
                    tool_call_id: "call-w".to_owned(),
                    execution_mode: ToolExecutionMode::Background,
                    cancellable: true,
                    update: ToolProgressUpdate::Workflow(WorkflowRunState {
                        workflow_name: "review-changes".to_owned(),
                        description: None,
                        script: None,
                        status: WorkflowRunStatus::Running,
                        summary: None,
                        total_tokens: 0,
                        tool_uses: 0,
                        duration_ms: 0,
                        agents: Vec::new(),
                    }),
                },
            );
        });
        next_tick().await;
        expand(&container).await;

        assert_eq!(count(&container, ".inflight-tray-row"), 3);
        const STOP_AGENT: &str = "button[aria-label='Stop this agent']";
        const STOP_WORKFLOW: &str = "button[aria-label='Stop this workflow']";
        assert_eq!(
            count(&container, STOP_AGENT),
            1,
            "only the sub-agent its backend can stop offers it"
        );
        for selector in [STOP_AGENT, STOP_WORKFLOW] {
            container
                .query_selector(selector)
                .expect("query stop button")
                .expect("stop button is offered")
                .dyn_into::<HtmlElement>()
                .expect("stop button is an element")
                .click();
            next_tick().await;
        }
        let stopped = js_sys::eval("window.__stopped.join()")
            .expect("read stopped calls")
            .as_string();
        assert_eq!(stopped.as_deref(), Some("call-a,call-w"));
    }

    #[wasm_bindgen_test]
    async fn cancelled_command_without_late_running_update_stays_tray_free() {
        let (container, state) = mount_tray(seed_command_response);
        next_tick().await;
        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "a command is not background work before a Running update"
        );

        apply_live(
            &state,
            ChatEvent::ToolExecutionCompleted(cancelled_completion("toolu_bg_bash", "Interrupted")),
        );
        apply_live(
            &state,
            ChatEvent::OperationCancelled(OperationCancelledData {
                message: "Interrupted".to_owned(),
            }),
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "terminal cancellation with no late Running update stays tray-free"
        );
        assert!(
            state.tool_progress.with_untracked(|map| map.is_empty()),
            "the normalized cancellation sequence contains no hidden background state"
        );
    }

    /// A backgrounded shell command is in-flight work: it must count as
    /// running and render a row naming it — the exact class of state that
    /// used to be invisible because the server dropped bash task frames.
    #[wasm_bindgen_test]
    async fn running_background_command_renders_named_row() {
        let (container, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 running"),
            "collapsed line counts the background command: {body}"
        );

        expand(&container).await;
        let body = text(&container);
        assert!(
            body.contains("./dev.sh check --locked") && body.contains("Running"),
            "the command row shows the actual command and live status: {body}"
        );
    }

    /// A command that stops running leaves the tray the moment its terminal
    /// status lands — active-only means no finished rows and no "Clear
    /// finished" ceremony. Its exit-code summary lives on the tool card.
    #[wasm_bindgen_test]
    async fn completed_background_command_leaves_the_tray() {
        let (container, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 running"),
            "the running command is visible first: {body}"
        );

        apply_live(
            &state,
            command_completion(ToolExecutionResult::RunCommand {
                exit_code: 0,
                stdout: "done".to_owned(),
                stderr: String::new(),
            }),
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "the command leaves the tray the moment it completes"
        );
    }

    /// Owner loss is terminal too: Stopped must remove the row rather than
    /// leaving the backend's teardown correction visible as active work.
    #[wasm_bindgen_test]
    async fn stopped_background_command_leaves_the_tray() {
        let (container, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolProgress(background_command_progress()),
        );
        next_tick().await;
        assert_eq!(count(&container, ".inflight-tray-row"), 1);

        apply_live(
            &state,
            ChatEvent::ToolExecutionCompleted(cancelled_completion(
                "toolu_bg_bash",
                "Background command owner exited",
            )),
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "Stopped exits the active-only tray"
        );
    }

    /// Product decision (2026-07): failed commands are not shown either —
    /// the failure's record is the tool card, not the activity hub.
    #[wasm_bindgen_test]
    async fn failed_background_command_is_not_shown() {
        let (container, state) = mount_tray(seed_command_response);
        apply_live(
            &state,
            ChatEvent::ToolExecutionCompleted(failed_completion(
                "toolu_bg_bash",
                "command failed",
                None,
                None,
            )),
        );
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "a failed command renders no tray at all"
        );
    }

    /// An idle child is not in-flight work: it never appears. (The old
    /// design counted it as "finished" behind a Clear button; active-only
    /// removed that state entirely.)
    #[wasm_bindgen_test]
    async fn idle_child_is_not_shown() {
        let (container, _state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-c", "Done Worker")));
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "an idle child renders no tray at all"
        );
    }

    // ── Contracts ported from `tool_card::live_card_wasm_tests` ─────────
    //
    // The spawn/await cards' live rows moved here wholesale; these tests
    // moved with them. Each preserves the behavioral contract its
    // predecessor pinned on the card rows — server-owned summaries and
    // stats rendered verbatim, host scoping, and streaming previews — now
    // asserted on the tray, the single surface that renders live
    // per-agent detail.

    use crate::components::tool_card::ToolCardView;
    use crate::state::{StreamingState, ToolRequestEntry};
    use protocol::{AgentControlAgentRef, AgentControlProgress, ToolExecutionResult, ToolRequest};
    use serde_json::json;

    fn streaming_state(text: &str) -> StreamingState {
        StreamingState {
            agent_name: "codex".to_owned(),
            model: None,
            text: ArcRwSignal::new(text.to_owned()),
            reasoning: ArcRwSignal::new(String::new()),
            tool_requests: ArcRwSignal::new(Vec::new()),
            ..StreamingState::new("codex".to_owned(), None)
        }
    }

    fn activity_stats(
        last_output_line: Option<&str>,
        tool_calls: u64,
        token_usage: protocol::TokenUsage,
    ) -> protocol::AgentActivityStats {
        protocol::AgentActivityStats {
            usage_limit_pause: None,
            last_output_line: last_output_line.map(|s| s.to_owned()),
            tool_calls,
            token_usage,
            token_usage_total_only: None,
            current_context_usage: None,
            estimated_context_breakdown: None,
            source_through_seq: None,
        }
    }

    fn activity_stats_with_total_only(
        tool_calls: u64,
        token_usage: protocol::TokenUsage,
        total_only: u64,
    ) -> protocol::AgentActivityStats {
        protocol::AgentActivityStats {
            token_usage_total_only: Some(total_only),
            ..activity_stats(None, tool_calls, token_usage)
        }
    }

    fn token_usage(input: u64, cached: u64, output: u64, reasoning: u64) -> protocol::TokenUsage {
        protocol::TokenUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            cached_prompt_tokens: (cached > 0).then_some(cached),
            cache_creation_input_tokens: None,
            reasoning_tokens: (reasoning > 0).then_some(reasoning),
        }
    }

    fn seed_stats_on_host(
        state: &AppState,
        host_id: &str,
        agent_id: &str,
        stats: protocol::AgentActivityStats,
    ) {
        state.agent_activity_stats.update(|map| {
            map.insert(
                ActiveAgentRef {
                    host_id: host_id.to_owned(),
                    agent_id: AgentId(agent_id.to_owned()),
                },
                stats,
            );
        });
    }

    fn seed_stats(state: &AppState, agent_id: &str, stats: protocol::AgentActivityStats) {
        // Child agents in these fixtures live on the parent chat's host.
        seed_stats_on_host(state, "host-1", agent_id, stats);
    }

    fn dispatch_stats(
        state: &AppState,
        agent_id: &str,
        seq: u64,
        stats: protocol::AgentActivityStats,
    ) {
        let envelope = Envelope::from_payload(
            StreamPath(format!("/agent/{agent_id}/activity-regression")),
            FrameKind::AgentActivityStats,
            seq,
            &AgentActivityStatsPayload {
                agent_id: AgentId(agent_id.to_owned()),
                stats,
            },
        )
        .expect("serialize activity stats envelope");
        crate::dispatch::dispatch_envelope(state, "host-1", envelope);
    }

    fn stats_line_text(container: &HtmlElement) -> String {
        container
            .query_selector(".tool-live-agent-stats")
            .expect("query stats")
            .expect("stats line present")
            .text_content()
            .unwrap_or_default()
    }

    fn fresh_summary(text: &str) -> AgentActivitySummaryState {
        AgentActivitySummaryState::Fresh {
            summary: AgentActivitySummary {
                text: text.to_owned(),
                generated_at_ms: js_sys::Date::now() as u64,
                source_from_seq: Some(1),
                source_through_seq: Some(9),
            },
        }
    }

    fn spawn_progress_for(agent_id: &str, name: &str) -> ToolProgressData {
        ToolProgressData {
            tool_call_id: "toolu_agent_control".to_owned(),
            execution_mode: ToolExecutionMode::Foreground,
            cancellable: false,
            update: ToolProgressUpdate::AgentControl(AgentControlProgress {
                progress_kind: AgentControlProgressKind::Spawn,
                agents: vec![AgentControlAgentRef {
                    agent_id: AgentId(agent_id.to_owned()),
                    name: Some(name.to_owned()),
                }],
                status: protocol::AgentControlProgressStatus::Running,
            }),
        }
    }

    fn seed_progress(state: &AppState, progress: ToolProgressData) {
        state.tool_progress.update(|map| {
            map.insert(
                (
                    parent_ref().agent_id,
                    ToolCallId(progress.tool_call_id.clone()),
                ),
                ArcRwSignal::new(progress),
            );
        });
    }

    /// Ported from `agent_control_spawn_card_tracks_live_agent_state`: a
    /// running child renders its live AppState name, Running status, the
    /// streaming preview, and an open action; when its stream and turn end
    /// the row leaves the tray — active-only, no finished state.
    #[wasm_bindgen_test]
    async fn running_child_shows_streaming_preview_then_leaves_when_idle() {
        let (container, state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Worker Real")));
            state.agent_turn_active.update(|map| {
                map.insert(AgentId("agent-a".to_owned()), true);
            });
            state.streaming_text.update(|map| {
                map.insert(
                    AgentId("agent-a".to_owned()),
                    streaming_state("Implementing live tool cards"),
                );
            });
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(body.contains("Worker Real"), "AppState name wins: {body}");
        assert!(body.contains("Running"), "agent status visible: {body}");
        assert!(
            body.contains("Implementing live tool cards"),
            "streaming preview visible: {body}"
        );
        assert!(body.contains("Open agent"), "open-agent affordance: {body}");

        state.agent_turn_active.update(|map| {
            map.remove(&AgentId("agent-a".to_owned()));
        });
        state.streaming_text.update(|map| {
            map.remove(&AgentId("agent-a".to_owned()));
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "the row leaves the tray the moment the child goes idle"
        );
    }

    /// Spawn producers register and fan out the child before emitting this
    /// receipt: `spawn_progress_data_for_tool_result` in
    /// `server/src/backend/agent_control_progress.rs` derives progress from
    /// the completed result; `HostHandle::spawn_agent_with_origin_config_and_team`
    /// in `server/src/host.rs` registers then synchronously fans out
    /// `NewAgent`; and `register_codex_subagent_activity_if_needed` in
    /// `server/src/backend/codex.rs` registers the native child stream before
    /// synthetic Spawn progress. An absent authoritative registry agent is
    /// therefore historical, including after bootstrap replay. Preserve the
    /// receipt without claiming that absent work is active.
    #[wasm_bindgen_test]
    async fn spawn_receipt_without_registry_agent_is_not_active() {
        let (container, state) = mount_tray(|state| {
            seed_progress(state, spawn_progress_for("agent-unknown", "Worker"));
        });
        next_tick().await;

        let body = text(&container);
        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "an authoritative registry miss must not synthesize a tray"
        );
        assert!(
            !body.contains("Starting"),
            "an absent registry agent must not render Starting: {body}"
        );
        assert_eq!(
            compute_snapshot(&state, &parent_ref()).counts.running,
            0,
            "a historical spawn receipt is not running work"
        );
        assert!(
            state.tool_progress.with_untracked(|map| map.contains_key(&(
                parent_ref().agent_id,
                ToolCallId("toolu_agent_control".to_owned()),
            ))),
            "the AppState spawn receipt remains available to transcript history"
        );
    }

    /// A registered child remains registry-derived live work, but removing
    /// that authoritative row must not reinterpret its retained spawn receipt
    /// as a new Starting lifecycle.
    #[wasm_bindgen_test]
    async fn removed_spawned_child_does_not_resurrect_as_starting() {
        let (container, state) = mount_tray(|state| {
            seed_progress(state, spawn_progress_for("agent-a", "Worker"));
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Worker")));
            set_turn_active(state, "agent-a");
        });
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("1 running") && body.contains("Worker") && body.contains("Running"),
            "the registered running child remains visible exactly once: {body}"
        );
        assert!(
            !body.contains("Starting"),
            "the retained receipt does not duplicate the registered child: {body}"
        );

        state
            .agents
            .update(|agents| agents.retain(|agent| agent.agent_id.0 != "agent-a"));
        next_tick().await;

        let body = text(&container);
        assert_eq!(
            count(&container, ".inflight-tray"),
            0,
            "deregistering the child removes its only live row"
        );
        assert!(
            !body.contains("Starting"),
            "the retained receipt must not resurrect the removed child: {body}"
        );
        assert_eq!(
            compute_snapshot(&state, &parent_ref()).counts.running,
            0,
            "the removed child no longer contributes to the running count"
        );
        assert!(
            state.tool_progress.with_untracked(|map| map.contains_key(&(
                parent_ref().agent_id,
                ToolCallId("toolu_agent_control".to_owned()),
            ))),
            "deregistration keeps the parent-owned spawn receipt intact"
        );

        // `frontend/src/dispatch.rs::apply_agent_bootstrap` clears the
        // parent's progress before replay reducers rebuild it. Reconstruct
        // that output in a fresh AppState and mount a fresh tray: the
        // authoritative registry has no child while history restores the
        // parent-owned Spawn receipt.
        let (replayed_container, replayed_state) = mount_tray(|state| {
            seed_progress(state, spawn_progress_for("agent-a", "Worker"));
        });
        next_tick().await;

        assert_eq!(
            count(&replayed_container, ".inflight-tray"),
            0,
            "a freshly mounted bootstrap reconstruction has no absent child row"
        );
        assert_eq!(
            compute_snapshot(&replayed_state, &parent_ref())
                .counts
                .running,
            0,
            "replayed history remains a receipt rather than running work"
        );
        assert!(
            replayed_state
                .tool_progress
                .with_untracked(|map| map.contains_key(&(
                    parent_ref().agent_id,
                    ToolCallId("toolu_agent_control".to_owned()),
                ))),
            "the replayed receipt remains in AppState"
        );
    }

    /// Ported from `agent_control_await_card_renders_server_activity_summary`:
    /// the summary states follow the server enum verbatim. Fresh shows the
    /// text with a freshness label; Pending-without-previous shows a
    /// "summarizing…" placeholder and never the output line; Disabled shows
    /// the server output line. The frontend infers none of it.
    #[wasm_bindgen_test]
    async fn summary_states_follow_server_enum() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = fresh_summary("Refactoring the auth module and adding tests");
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            body.contains("Refactoring the auth module and adding tests"),
            "fresh summary text visible: {body}"
        );
        assert!(
            body.contains("updated"),
            "fresh summary shows a freshness label: {body}"
        );

        seed_stats(
            &state,
            "agent-a",
            activity_stats(Some("Running cargo test"), 0, token_usage(0, 0, 0, 0)),
        );
        state.agents.update(|agents| {
            if let Some(agent) = agents
                .iter_mut()
                .find(|agent| agent.agent_id == AgentId("agent-a".to_owned()))
            {
                agent.activity_summary = AgentActivitySummaryState::Pending {
                    requested_at_ms: js_sys::Date::now() as u64,
                    previous: None,
                };
            }
        });
        next_tick().await;
        let body = text(&container);
        assert!(
            body.contains("summarizing"),
            "pending-without-text shows a summarizing status: {body}"
        );
        assert!(
            !body.contains("Running cargo test"),
            "enabled summaries must not show the output line: {body}"
        );
        assert!(
            !body.contains("Refactoring the auth module"),
            "no stale summary text once pending with no previous: {body}"
        );

        state.agents.update(|agents| {
            if let Some(agent) = agents
                .iter_mut()
                .find(|agent| agent.agent_id == AgentId("agent-a".to_owned()))
            {
                agent.activity_summary = AgentActivitySummaryState::Disabled;
            }
        });
        next_tick().await;
        let body = text(&container);
        assert!(
            !body.contains("updated") && !body.contains("Refactoring"),
            "disabled renders no summary line: {body}"
        );
        assert!(
            body.contains("Running cargo test"),
            "disabled summaries show the server output line: {body}"
        );
    }

    /// Ported from `await_summary_hides_output_line`: summary XOR output —
    /// when an enabled summary has renderable text, the row shows the summary
    /// and NOT the server output line.
    #[wasm_bindgen_test]
    async fn summary_hides_output_line() {
        let (container, _state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = fresh_summary("Writing the migration");
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(
                    Some("output line that must hide"),
                    3,
                    token_usage(0, 0, 0, 0),
                ),
            );
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            body.contains("Writing the migration"),
            "summary text shows: {body}"
        );
        assert!(
            !body.contains("output line that must hide"),
            "output line must be hidden while a summary has text: {body}"
        );
    }

    /// Ported from `await_disabled_summary_shows_server_output_not_streaming`,
    /// adapted to the merged row. The output line (`.tool-live-agent-output`)
    /// is server-owned: with summaries disabled and no live stream it renders
    /// the stats line verbatim. While the child streams, the row shows the
    /// live *preview* element instead — the deliberate merge of the spawn
    /// row's preview with the await row's server detail — and no output-line
    /// element is fabricated from streaming text.
    #[wasm_bindgen_test]
    async fn disabled_summary_shows_server_output_not_streaming() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(Some("Compiling crate"), 1, token_usage(0, 0, 0, 0)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            body.contains("Compiling crate"),
            "disabled summary shows server output line: {body}"
        );

        state.streaming_text.update(|map| {
            map.insert(
                AgentId("agent-a".to_owned()),
                streaming_state("live stream preview"),
            );
        });
        next_tick().await;

        assert_eq!(
            count(&container, ".tool-live-agent-output"),
            0,
            "no output-line element while the live preview shows"
        );
        let preview = container
            .query_selector(".tool-live-agent-preview")
            .expect("query preview")
            .expect("preview element present while streaming")
            .text_content()
            .unwrap_or_default();
        assert!(
            preview.contains("live stream preview"),
            "the preview element carries the stream: {preview}"
        );
    }

    /// Ported from `await_enabled_empty_summary_hides_output`: an enabled
    /// (Empty) summary state must not fall back to the output line.
    #[wasm_bindgen_test]
    async fn enabled_empty_summary_hides_output() {
        let (container, _state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Empty;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(Some("Reading files"), 2, token_usage(0, 0, 0, 0)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            !body.contains("Reading files"),
            "enabled (Empty) summary must not show the output line: {body}"
        );
    }

    /// Ported from `await_stats_line_renders_tool_calls_and_tokens`: the
    /// stats line renders the running tool-call count and token usage with
    /// the shared token badge format, independent of the summary choice.
    #[wasm_bindgen_test]
    async fn stats_line_renders_tool_calls_and_tokens() {
        let (container, _state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = fresh_summary("Doing work");
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(None, 5, token_usage(1200, 300, 800, 64)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("5 tool calls"),
            "stats line shows running tool-call count: {stats_line}"
        );
        assert!(
            stats_line.contains("cached"),
            "stats line shows cached-token detail like the chat token badge: {stats_line}"
        );
        assert!(
            stats_line.contains("reasoning"),
            "stats line shows reasoning-token detail like the chat token badge: {stats_line}"
        );
    }

    /// Ported from `await_stats_line_shows_server_cumulative_verbatim`: the
    /// server-authoritative cumulative renders exactly as reported, with no
    /// client-side summing or inference.
    #[wasm_bindgen_test]
    async fn stats_line_shows_server_cumulative_verbatim() {
        let (container, _state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(None, 12, token_usage(900_000, 0, 30_000, 0)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("900.0K"),
            "stats line shows the server cumulative input verbatim: {stats_line}"
        );
        assert!(
            stats_line.contains("30.0K"),
            "stats line shows the server cumulative output verbatim: {stats_line}"
        );
    }

    /// Ported from `await_stats_line_tool_calls_only_shows_no_token_badge`: a
    /// tool-call-only agent (every token counter zero, or only `total_tokens`
    /// set) shows its count with NO token badge — a fake `↑0 · ↓0` would
    /// misrepresent a non-reporting backend as reporting zero usage.
    #[wasm_bindgen_test]
    async fn stats_line_tool_calls_only_shows_no_token_badge() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(None, 12, token_usage(0, 0, 0, 0)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("12 tool calls"),
            "tool-call count is still shown: {stats_line}"
        );
        assert!(
            !stats_line.contains('\u{2191}') && !stats_line.contains('\u{2193}'),
            "no token arrows when every counter is zero: {stats_line}"
        );
        assert!(
            container
                .query_selector(".token-stat-input")
                .expect("query input span")
                .is_none()
                && container
                    .query_selector(".token-stat-output")
                    .expect("query output span")
                    .is_none(),
            "no token span elements for an all-zero usage"
        );

        // Total-only edge case: the badge displays input/output (+cache/
        // reasoning), never `total_tokens`, so a total-only usage must also
        // render no badge.
        let total_only = protocol::TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 123,
            cached_prompt_tokens: None,
            cache_creation_input_tokens: None,
            reasoning_tokens: None,
        };
        seed_stats(&state, "agent-a", activity_stats(None, 5, total_only));
        next_tick().await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("5 tool calls"),
            "total-only: tool-call count is still shown: {stats_line}"
        );
        assert!(
            !stats_line.contains('\u{2191}') && !stats_line.contains('\u{2193}'),
            "total-only usage must render no token arrows: {stats_line}"
        );
    }

    #[wasm_bindgen_test]
    async fn stats_envelope_renders_total_only_replacement_and_split_precedence() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-total-only", "Claude Worker");
            info.backend_kind = BackendKind::Claude;
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-total-only");
        });
        next_tick().await;
        expand(&container).await;

        dispatch_stats(
            &state,
            "agent-total-only",
            0,
            activity_stats_with_total_only(3, token_usage(0, 0, 0, 0), 47),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("\u{03a3}47"),
            "the dispatched total-only cumulative renders with the compact total convention: {stats_line}"
        );
        assert!(
            !stats_line.contains('\u{2191}') && !stats_line.contains('\u{2193}'),
            "a total-only value never invents split arrows: {stats_line}"
        );
        let total_badge = container
            .query_selector(".token-stat-total")
            .expect("query total-only badge")
            .expect("total-only badge");
        assert!(
            total_badge
                .get_attribute("class")
                .is_some_and(|classes| classes.contains("token-stat-input")),
            "the total-only badge reuses the established token emphasis"
        );
        assert_eq!(
            total_badge.get_attribute("aria-label").as_deref(),
            Some("47 total tokens; input/output split unavailable")
        );

        dispatch_stats(
            &state,
            "agent-total-only",
            1,
            activity_stats_with_total_only(3, token_usage(0, 0, 0, 0), 53),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("\u{03a3}53") && !stats_line.contains("\u{03a3}47"),
            "a later cumulative frame replaces rather than adds to the first: {stats_line}"
        );
        assert!(
            !stats_line.contains('\u{2191}') && !stats_line.contains('\u{2193}'),
            "replacement remains total-only: {stats_line}"
        );

        let split = token_usage(30, 0, 17, 0);
        dispatch_stats(
            &state,
            "agent-total-only",
            2,
            activity_stats_with_total_only(3, split.clone(), 46),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains('\u{2191}')
                && stats_line.contains('\u{2193}')
                && !stats_line.contains('\u{03a3}'),
            "split usage wins when its total is larger: {stats_line}"
        );

        dispatch_stats(
            &state,
            "agent-total-only",
            3,
            activity_stats_with_total_only(3, split.clone(), 47),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("\u{03a3}47")
                && !stats_line.contains('\u{2191}')
                && !stats_line.contains('\u{2193}'),
            "total-only wins the authoritative equality tie: {stats_line}"
        );

        dispatch_stats(
            &state,
            "agent-total-only",
            4,
            activity_stats_with_total_only(3, split, 53),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("\u{03a3}53")
                && !stats_line.contains('\u{2191}')
                && !stats_line.contains('\u{2193}'),
            "total-only wins when it is larger: {stats_line}"
        );

        dispatch_stats(
            &state,
            "agent-total-only",
            5,
            activity_stats_with_total_only(3, token_usage(0, 0, 0, 0), 0),
        );
        next_tick().await;
        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("\u{03a3}0")
                && !stats_line.contains('\u{2191}')
                && !stats_line.contains('\u{2193}'),
            "a reported zero follows the server's authoritative equality rule: {stats_line}"
        );
    }

    /// Ported from `await_stats_line_replaces_cumulative_on_new_frame`: a
    /// later stats frame re-renders the mounted row in place, replacing the
    /// cumulative — never accumulating.
    #[wasm_bindgen_test]
    async fn stats_line_replaces_cumulative_on_new_frame() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats(
                state,
                "agent-a",
                activity_stats(None, 3, token_usage(100_000, 0, 5_000, 0)),
            );
        });
        next_tick().await;
        expand(&container).await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("100.0K"),
            "initial cumulative input renders: {stats_line}"
        );

        seed_stats(
            &state,
            "agent-a",
            activity_stats(None, 7, token_usage(250_000, 0, 9_000, 0)),
        );
        next_tick().await;

        let stats_line = stats_line_text(&container);
        assert!(
            stats_line.contains("250.0K"),
            "cumulative updates live to the new total: {stats_line}"
        );
        assert!(
            stats_line.contains("7 tool calls"),
            "tool-call count updates live: {stats_line}"
        );
        assert!(
            !stats_line.contains("100.0K"),
            "old cumulative is replaced, not appended: {stats_line}"
        );
    }

    /// Ported from `await_stats_are_scoped_to_owning_host`: stats are keyed
    /// by (host_id, agent_id) — a frame for the same agent id on a different
    /// host must not leak into this chat's tray.
    #[wasm_bindgen_test]
    async fn stats_are_scoped_to_owning_host() {
        let (container, state) = mount_tray(|state| {
            let mut info = child_agent("agent-a", "Awaited Worker");
            info.activity_summary = AgentActivitySummaryState::Disabled;
            state.agents.update(|agents| agents.push(info));
            set_turn_active(state, "agent-a");
            seed_stats_on_host(
                state,
                "other-host",
                "agent-a",
                activity_stats(
                    Some("stats from another host"),
                    9,
                    token_usage(50, 0, 50, 0),
                ),
            );
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            !body.contains("stats from another host") && !body.contains("9 tool calls"),
            "stats for the same agent id on another host must not leak: {body}"
        );

        seed_stats_on_host(
            &state,
            "host-1",
            "agent-a",
            activity_stats(Some("stats from this host"), 4, token_usage(10, 0, 10, 0)),
        );
        next_tick().await;
        let body = text(&container);
        assert!(
            body.contains("stats from this host") && body.contains("4 tool calls"),
            "owning-host stats render: {body}"
        );
    }

    /// Ported from `task_card_shows_live_subagent_status_and_open_link` (the
    /// live-detail half): a registry-less native sub-agent's last tool and
    /// tool-call count render here — the card now defers to this tray.
    #[wasm_bindgen_test]
    async fn subagent_row_shows_last_tool_and_count() {
        let (container, _state) = mount_tray(|state| {
            seed_progress(
                state,
                ToolProgressData {
                    tool_call_id: "toolu_task".to_owned(),
                    execution_mode: ToolExecutionMode::Foreground,
                    cancellable: false,
                    update: ToolProgressUpdate::SubAgent(SubAgentProgress {
                        backend_kind: None,
                        agent_id: AgentId("agent-sub".to_owned()),
                        agent_name: "Explore".to_owned(),
                        last_tool_name: Some("Read".to_owned()),
                        tool_calls: 12,
                        completed: false,
                        status: protocol::SubAgentProgressStatus::Running,
                    }),
                },
            );
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(body.contains("Explore running"), "live status: {body}");
        assert!(body.contains("last tool: Read"), "last tool: {body}");
        assert!(body.contains("12 tool calls"), "tool count: {body}");
    }

    /// Each child row carries its backend + model provenance. The backend
    /// comes from the registry record and always renders; the model prefers
    /// the live stream's announcement (what is actually serving the turn)
    /// over the session-settings value, and is omitted — backend alone —
    /// when neither source knows it. Never a guessed model.
    #[wasm_bindgen_test]
    async fn child_row_shows_backend_and_model() {
        let (container, state) = mount_tray(|state| {
            state
                .agents
                .update(|agents| agents.push(child_agent("agent-a", "Worker")));
            set_turn_active(state, "agent-a");
        });
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert!(
            body.contains("Codex"),
            "the backend renders even before any model is known: {body}"
        );

        state.agent_session_settings.update(|map| {
            let mut values = protocol::SessionSettingsValues::default();
            values.0.insert(
                "model".to_owned(),
                protocol::SessionSettingValue::String("gpt-5.3-codex".to_owned()),
            );
            map.insert(AgentId("agent-a".to_owned()), values);
        });
        next_tick().await;
        let body = text(&container);
        assert!(
            body.contains("Codex \u{b7} gpt-5.3-codex"),
            "the session-settings model renders with the backend: {body}"
        );

        let mut stream = streaming_state("working on it");
        stream.model = Some("gpt-5.3-spark".to_owned());
        state.streaming_text.update(|map| {
            map.insert(AgentId("agent-a".to_owned()), stream);
        });
        next_tick().await;
        let body = text(&container);
        assert!(
            body.contains("Codex \u{b7} gpt-5.3-spark"),
            "the live stream's model wins over session settings: {body}"
        );
        assert!(
            !body.contains("gpt-5.3-codex"),
            "the settings model is replaced, not shown alongside: {body}"
        );
    }

    /// The open action on a child row opens that agent's chat — same
    /// contract the card rows carried (`native_codex_wait_card_opens_awaited_agent`).
    #[wasm_bindgen_test]
    async fn open_action_opens_child_agent_chat() {
        let (container, state) = mount_tray(|state| {
            let mut child = child_agent("native-child", "Sleeper");
            child.origin = AgentOrigin::BackendNative;
            state.agents.update(|agents| agents.push(child));
            state.agent_turn_active.update(|map| {
                map.insert(AgentId("native-child".to_owned()), true);
            });
        });
        next_tick().await;
        expand(&container).await;

        let button = container
            .query_selector(".inflight-tray-row .tool-live-link")
            .expect("query open-agent button")
            .expect("open-agent button is rendered")
            .dyn_into::<HtmlElement>()
            .expect("open-agent button is an HTML element");
        button.click();
        next_tick().await;

        let opened = state
            .active_agent
            .get_untracked()
            .expect("clicking the rendered action opens the child");
        assert_eq!(opened.agent_id, AgentId("native-child".to_owned()));
        assert_eq!(opened.host_id, "host-1");
    }

    /// Strengthened successor of `activity_summary_renders_in_await_card_not_spawn_card`.
    /// That test pinned "the same agent's summary appears exactly once across
    /// spawn + await cards"; with the cards demoted to receipts the invariant
    /// tightens: across the spawn card, the await card, AND the tray, the
    /// summary renders exactly once — in the tray.
    #[wasm_bindgen_test]
    async fn summary_appears_exactly_once_across_cards_and_tray() {
        const SUMMARY: &str = "Refactoring the auth module and adding tests";

        fn card_entry(tool_name: &str) -> ToolRequestEntry {
            ToolRequestEntry {
                presentation: Default::default(),
                tool_name: tool_name.to_owned(),
                request: ToolRequest {
                    tool_call_id: format!("toolu_{tool_name}"),
                    tool_name: tool_name.to_owned(),
                    tool_type: ToolRequestType::Other { args: json!({}) },
                },
                result: Some(succeeded_completion(
                    &format!("toolu_{tool_name}"),
                    ToolExecutionResult::Other { result: json!({}) },
                )),
            }
        }

        fn control_progress(
            tool_name: &str,
            progress_kind: AgentControlProgressKind,
        ) -> ToolProgressData {
            ToolProgressData {
                tool_call_id: format!("toolu_{tool_name}"),
                execution_mode: ToolExecutionMode::Foreground,
                cancellable: false,
                update: ToolProgressUpdate::AgentControl(AgentControlProgress {
                    progress_kind,
                    agents: vec![AgentControlAgentRef {
                        agent_id: AgentId("agent-a".to_owned()),
                        name: Some("Worker".to_owned()),
                    }],
                    status: protocol::AgentControlProgressStatus::Running,
                }),
            }
        }

        if let Some(storage) = local_storage() {
            let _ = storage.remove_item(STORAGE_INFLIGHT_TRAY_EXPANDED);
        }
        let state = AppState::new();
        let mut info = child_agent("agent-a", "Worker");
        info.activity_summary = fresh_summary(SUMMARY);
        state.agents.update(|agents| agents.push(info));
        set_turn_active(&state, "agent-a");
        seed_progress(
            &state,
            control_progress("tyde_spawn_agent", AgentControlProgressKind::Spawn),
        );
        seed_progress(
            &state,
            control_progress("tyde_await_agents", AgentControlProgressKind::Await),
        );

        let container = make_container();
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state);
            let agent_ref = Signal::derive(|| Some(parent_ref()));
            view! {
                <ToolCardView agent_ref=agent_ref entry=card_entry("tyde_spawn_agent") />
                <ToolCardView agent_ref=agent_ref entry=card_entry("tyde_await_agents") />
                <InflightTray agent_ref=agent_ref />
            }
        });
        handle.forget();
        next_tick().await;
        expand(&container).await;

        let body = text(&container);
        assert_eq!(
            body.matches(SUMMARY).count(),
            1,
            "the agent's summary renders exactly once across both cards and the tray: {body}"
        );
        assert_eq!(
            count(&container, ".tool-live-agent-summary"),
            1,
            "exactly one summary element on screen"
        );
        assert_eq!(
            count(&container, ".tool-live-agent-status"),
            1,
            "exactly one live status badge on screen — the tray's"
        );
    }

    fn assert_question_action_visible(container: &HtmlElement) {
        js_sys::Function::new_with_args("root", r#"
            const pane = root.querySelector('.pinned-question-body');
            const button = pane.querySelector('.ask-question-submit');
            const p = pane.getBoundingClientRect(), b = button.getBoundingClientRect();
            if (b.top < p.top || b.bottom > p.bottom || b.width === 0 || b.height === 0)
                throw new Error('Question action is clipped: '+JSON.stringify({pane:p.toJSON(),button:b.toJSON()}));
            button.scrollIntoView({block: 'nearest'});
            const r = button.getBoundingClientRect();
            if (!button.contains(document.elementFromPoint(r.x+r.width/2, r.y+r.height/2)))
                throw new Error('Question action is not a visible hit target');
        "#).call1(&wasm_bindgen::JsValue::NULL, container)
            .expect("the existing answer action stays visible above activity");
    }

    async fn settle_question_drawer(container: &HtmlElement) {
        next_tick().await;
        let geometry = js_sys::Function::new_with_args("root", r#"
            root.getBoundingClientRect();
            for (const animation of root.getAnimations({subtree: true})) {
                if (Number.isFinite(animation.effect.getComputedTiming().endTime)) animation.finish();
            }
            const drawer = root.querySelector('.ink-activity-drawer');
            const reveal = root.querySelector('.ink-activity-reveal');
            return JSON.stringify({height: drawer?.getBoundingClientRect().height,
                expanded: drawer?.classList.contains('expanded'),
                reveal: reveal?.getBoundingClientRect().height});
        "#).call1(&wasm_bindgen::JsValue::NULL, container).unwrap();
        wasm_bindgen_test::console_log!(
            "Pinned drawer settled geometry: {:?}",
            geometry.as_string()
        );
    }

    #[wasm_bindgen_test]
    async fn pinned_questions_three_heights_multi_queue_draft_preservation_and_inline_sync() {
        ensure_styles_loaded();
        install_send_stub();
        js_sys::eval(
            r#"
            window.__pinnedAnswerSends = 0;
            window.__pinnedAnswerFrames = [];
            window.__pinnedAnswerResolvers = [];
            window.__TAURI__.core.invoke = (command, args) => {
                if (command === 'send_host_line' && JSON.parse(args.line).kind === 'human_input') {
                    window.__pinnedAnswerSends++;
                    window.__pinnedAnswerFrames.push(JSON.parse(args.line));
                    return new Promise(resolve => window.__pinnedAnswerResolvers.push(resolve));
                }
                return Promise.resolve();
            };
        "#,
        )
        .unwrap();
        if let Some(storage) = local_storage() {
            let _ = storage.remove_item(STORAGE_INFLIGHT_TRAY_EXPANDED);
        }

        fn make_question_request(
            call_id: &str,
            prompt: &str,
            opt_a: &str,
            opt_b: &str,
        ) -> ToolRequest {
            ToolRequest {
                tool_call_id: call_id.to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: ToolRequestType::AskUserQuestion {
                    mode: protocol::UserQuestionMode::NonBlocking,
                    questions: vec![protocol::AskUserQuestion {
                        id: None,
                        question: prompt.to_owned(),
                        header: Some("Decision".to_owned()),
                        options: vec![
                            protocol::AskUserQuestionOption {
                                label: opt_a.to_owned(),
                                description: None,
                            },
                            protocol::AskUserQuestionOption {
                                label: opt_b.to_owned(),
                                description: None,
                            },
                        ],
                        answer_schema: None,
                        multi_select: false,
                    }],
                },
            }
        }

        let state = AppState::new();
        state
            .chat_appearance
            .set(crate::appearance::ChatAppearance::Ink);
        state.agents.update(|agents| {
            agents.push(parent_agent());
            agents.push(child_agent("agent-a", "Builder"));
        });
        set_turn_active(&state, "agent-a");
        seed_progress(
            &state,
            ToolProgressData {
                tool_call_id: "cmd-1".to_owned(),
                execution_mode: ToolExecutionMode::Background,
                cancellable: true,
                update: ToolProgressUpdate::Other {
                    payload: serde_json::json!({ "description": "cargo test" }),
                },
            },
        );

        let parent_id = parent_ref().agent_id;
        let q1 = make_question_request(
            "q-1",
            "Which region should we deploy to?",
            "us-west",
            "eu-central",
        );
        let q2 = make_question_request("q-2", "Which rollout strategy?", "canary", "blue-green");

        apply_chat_event_from(
            &state,
            "host-1",
            &parent_id,
            ChatEvent::MessageAdded(protocol::ChatMessage {
                inline_images: Vec::new(),
                origin: None,
                message_id: None,
                timestamp: 1,
                sender: protocol::MessageSender::Assistant {
                    agent: "claude".to_owned(),
                },
                content: "Asking two non-blocking questions while work continues.".to_owned(),
                reasoning: None,
                tool_calls: Vec::new(),
                model_info: None,
                token_usage: None,
                context_breakdown: None,
                images: None,
            }),
            ChatEventSource::Live,
        );
        apply_chat_event_from(
            &state,
            "host-1",
            &parent_id,
            ChatEvent::ToolRequest(q1.clone()),
            ChatEventSource::Live,
        );
        apply_chat_event_from(
            &state,
            "host-1",
            &parent_id,
            ChatEvent::ToolRequest(q2.clone()),
            ChatEventSource::Live,
        );
        // Agent continues chatting after asking non-blocking questions.
        for idx in 0..5 {
            apply_chat_event_from(
                &state,
                "host-1",
                &parent_id,
                ChatEvent::MessageAdded(protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: None,
                    timestamp: 10 + idx,
                    sender: protocol::MessageSender::Assistant {
                        agent: "claude".to_owned(),
                    },
                    content: format!("Continued agent output message {idx}"),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                }),
                ChatEventSource::Live,
            );
        }

        let inline_q1_entry = state
            .chat_row_for_tool_untracked(&parent_ref().agent_id, "q-1")
            .and_then(|row| row.message_entry().cloned())
            .expect("inline message entry for q-1");

        let container =
            crate::wasm_test_support::ScopedRoot::new(make_container(), "pinned-questions");
        container.style().set_property("width", "720px").unwrap();
        container.style().set_property("height", "720px").unwrap();
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            let center_zone = mount_state.center_zone;
            provide_context(mount_state);
            let agent_ref = Signal::derive(move || {
                center_zone.track();
                Some(parent_ref())
            });
            let q1_tool = Signal::derive(move || {
                inline_q1_entry.with(|entry| entry.tool_requests[0].clone())
            });
            view! {
                <crate::components::chat_presentation::ChatPresentation>
                    <div class="inline-q1-host">
                        {move || view! { <ToolCardView agent_ref=agent_ref entry=q1_tool.get() /> }}
                    </div>
                    <InflightTray agent_ref=agent_ref />
                </crate::components::chat_presentation::ChatPresentation>
            }
        });
        let _handle = handle;
        settle_question_drawer(&container).await;

        let drawer = container
            .query_selector(".ink-activity-drawer")
            .unwrap()
            .expect("ink activity drawer mounted")
            .dyn_into::<HtmlElement>()
            .unwrap();

        // State 2 (question-only intermediate height): question open at top, activity collapsed below.
        assert_eq!(
            count(&container, "[data-testid='pinned-question-section']"),
            1
        );
        let pinned_text = container
            .query_selector("[data-testid='pinned-question-section']")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap();
        assert!(
            pinned_text.contains("2 questions"),
            "question count: {pinned_text}"
        );
        assert!(
            pinned_text.contains("1 of 2"),
            "pager position: {pinned_text}"
        );
        assert!(pinned_text.contains("Which region should we deploy to?"));
        let tab = container
            .query_selector(".ink-activity-tab")
            .unwrap()
            .expect("activity tab below pinned question")
            .dyn_into::<HtmlElement>()
            .unwrap();
        let tab_label = tab.text_content().unwrap();
        assert_eq!(
            tab_label, "1 agent \u{b7} 1 command",
            "State 2 keeps the activity bar collapsed below the question without duplicating the question count"
        );
        assert_question_action_visible(&container);
        let height_state_2 = drawer.get_bounding_client_rect().height();
        // Browser hit testing, rather than .click() on a span, exercises the
        // label, whitespace and caret through the same native button.
        for point in ["label", "space", "caret"] {
            let hit = js_sys::Function::new_with_args(
                "root, point",
                r#"
                const bar = root.querySelector('.pinned-question-bar');
                bar.scrollIntoView({block: 'center'});
                const toggle = bar.querySelector('button[aria-label="Collapse question"]');
                const target = point === 'label' ? bar.querySelector('.pinned-question-title')
                    : point === 'caret' ? bar.querySelector('svg') : bar;
                const r = target.getBoundingClientRect();
                const x = r.left + r.width / 2;
                const hit = document.elementFromPoint(x, r.top + r.height / 2);
                if (hit?.closest('button') !== toggle) return false;
                toggle.focus();
                if (document.activeElement !== toggle) return false;
                hit.dispatchEvent(new MouseEvent('click', {bubbles: true}));
                return true;
            "#,
            )
            .call2(&wasm_bindgen::JsValue::NULL, &container, &point.into())
            .unwrap();
            assert_eq!(
                hit.as_bool(),
                Some(true),
                "the entire header is one keyboard-focusable toggle: {point}"
            );
            settle_question_drawer(&container).await;
            assert_eq!(count(&container, ".pinned-question-section"), 0);
            tab.click();
            settle_question_drawer(&container).await;
            assert_eq!(count(&container, ".pinned-question-section"), 1);
        }

        // State 3 (fully expanded): click activity tab to expand unchanged agents/commands beneath question.
        tab.click();
        settle_question_drawer(&container).await;
        assert!(drawer.class_list().contains("expanded"));
        assert_eq!(
            count(&container, "[data-testid='pinned-question-section']"),
            1
        );
        let pinned_rect = container
            .query_selector("[data-testid='pinned-question-section']")
            .unwrap()
            .unwrap()
            .get_bounding_client_rect();
        let tab_rect = tab.get_bounding_client_rect();
        assert!(
            pinned_rect.bottom() <= tab_rect.top() + 1.5,
            "pinned question stays at the top of the drawer above the activity section"
        );
        let list_text = container
            .query_selector(".ink-activity-list")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap();
        assert!(
            list_text.contains("Builder") && list_text.contains("Running"),
            "existing agent row is unchanged beneath the question: {list_text}"
        );
        assert_question_action_visible(&container);
        let height_state_3 = drawer.get_bounding_client_rect().height();
        assert!(
            height_state_3 > height_state_2,
            "State 3 height ({height_state_3}) must exceed State 2 height ({height_state_2})"
        );

        // State 1 (collapsed): click question collapse toggle -> single bar with question + activity counts.
        let collapse_btn = container
            .query_selector("[data-testid='pinned-question-toggle']")
            .unwrap()
            .expect("collapse button")
            .dyn_into::<HtmlElement>()
            .unwrap();
        collapse_btn.click();
        settle_question_drawer(&container).await;
        assert_eq!(
            count(&container, "[data-testid='pinned-question-section']"),
            0
        );
        let collapsed_label = tab.text_content().unwrap();
        assert_eq!(
            collapsed_label, "2 questions \u{b7} 1 agent \u{b7} 1 command",
            "State 1 collapsed bar shows pending question count + activity counts"
        );
        let height_state_1 = drawer.get_bounding_client_rect().height();
        assert!(
            height_state_1 < height_state_2,
            "State 1 height ({height_state_1}) must be smaller than State 2 height ({height_state_2})"
        );

        // Clicking collapsed bar returns to State 2 (question open, activity collapsed).
        tab.click();
        settle_question_drawer(&container).await;
        assert_eq!(
            count(&container, "[data-testid='pinned-question-section']"),
            1
        );
        assert!(!drawer.class_list().contains("expanded"));

        // Select option 0 ("us-west") in pinned question 1 and verify inline card syncs immediately.
        let pinned_opt_0 = container
            .query_selector("[data-testid='pinned-question-body'] .ask-question-option")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        pinned_opt_0.click();
        settle_question_drawer(&container).await;
        let inline_opt_0 = container
            .query_selector(".inline-q1-host .ask-question-option")
            .unwrap()
            .unwrap();
        assert_eq!(
            inline_opt_0.get_attribute("aria-pressed").as_deref(),
            Some("true"),
            "selecting an option in the pinned drawer updates the shared inline transcript card"
        );

        // Navigate to question 2 ("2 of 2"), pick option 1 ("blue-green"), then navigate back to 1.
        let next_btn = container
            .query_selector("[data-testid='pinned-question-next']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        next_btn.click();
        settle_question_drawer(&container).await;
        let body_q2 = container
            .query_selector("[data-testid='pinned-question-section']")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap();
        assert!(body_q2.contains("2 of 2") && body_q2.contains("Which rollout strategy?"));
        let q2_options = container
            .query_selector_all("[data-testid='pinned-question-body'] .ask-question-option")
            .unwrap();
        q2_options
            .item(1)
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        settle_question_drawer(&container).await;

        let prev_btn = container
            .query_selector("[data-testid='pinned-question-prev']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        prev_btn.click();
        settle_question_drawer(&container).await;
        let q1_first_opt = container
            .query_selector("[data-testid='pinned-question-body'] .ask-question-option")
            .unwrap()
            .unwrap();
        assert_eq!(
            q1_first_opt.get_attribute("aria-pressed").as_deref(),
            Some("true"),
            "question 1 draft selection is preserved across < 1 of N > navigation"
        );

        // Submit question 1 from the pinned drawer; verify both pinned and inline cards lock.
        let submit_btn = container
            .query_selector("[data-testid='pinned-question-body'] .ask-question-submit")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlButtonElement>()
            .unwrap();
        let text_hit_target = submit_btn.first_child().expect("submit label hit target");
        state.center_zone.update(|_| {});
        state.agents.update(|_| {});
        state.pending_user_questions.update(|_| {});
        settle_question_drawer(&container).await;
        assert!(
            submit_btn
                .first_child()
                .unwrap()
                .is_same_node(Some(&text_hit_target)),
            "pane focus and unrelated updates must preserve the native click hit target"
        );
        submit_btn.click();
        settle_question_drawer(&container).await;
        assert!(
            submit_btn.disabled(),
            "pinned submit locks while awaiting server completion"
        );
        let inline_submit = container
            .query_selector(".inline-q1-host .ask-question-submit")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlButtonElement>()
            .unwrap();
        assert!(
            inline_submit.disabled(),
            "inline submit also locks so no duplicate answer can be sent"
        );

        inline_submit.click();
        submit_btn.click();
        settle_question_drawer(&container).await;
        assert_eq!(
            js_sys::eval("window.__pinnedAnswerSends").unwrap().as_f64(),
            Some(1.0),
            "pinned and inline controls emit exactly one answer together"
        );

        let first: protocol::HumanInputPayload = serde_json::from_str(
            &js_sys::eval("JSON.stringify(window.__pinnedAnswerFrames[0].payload)")
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first.input.message, "Decision: us-west");
        let stream = parent_agent().instance_stream;
        crate::dispatch::clear_stream_seq_for_tests("host-1", &stream);
        let verdict = |seq, id, status| {
            crate::dispatch::dispatch_envelope(
                &state,
                "host-1",
                Envelope::from_payload(
                    stream.clone(),
                    FrameKind::HumanInputStatus,
                    seq,
                    &protocol::HumanInputStatusPayload {
                        agent_id: parent_id.clone(),
                        id,
                        status,
                    },
                )
                .unwrap(),
            );
        };
        verdict(
            0,
            first.id.clone(),
            protocol::HumanInputStatus::Refused {
                reason: "Fixture answer refused".to_owned(),
            },
        );
        settle_question_drawer(&container).await;
        assert!(!submit_btn.disabled() && !inline_submit.disabled());
        assert!(text(&container).contains("Fixture answer refused"));
        assert_eq!(
            q1_first_opt.get_attribute("aria-pressed").as_deref(),
            Some("true")
        );
        js_sys::eval("window.__pinnedAnswerResolvers[0]()").unwrap();
        settle_question_drawer(&container).await;
        assert!(
            !submit_btn.disabled(),
            "late IPC success cannot erase refusal or relock the draft"
        );
        inline_submit.click();
        settle_question_drawer(&container).await;
        assert_eq!(
            js_sys::eval("window.__pinnedAnswerSends").unwrap().as_f64(),
            Some(2.0)
        );
        let second: protocol::HumanInputPayload = serde_json::from_str(
            &js_sys::eval("JSON.stringify(window.__pinnedAnswerFrames[1].payload)")
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        assert_ne!(first.id, second.id);
        verdict(
            1,
            first.id,
            protocol::HumanInputStatus::Accepted { warning: None },
        );
        settle_question_drawer(&container).await;
        assert!(
            submit_btn.disabled(),
            "an old verdict cannot settle the new submission"
        );
        verdict(
            2,
            second.id,
            protocol::HumanInputStatus::Accepted { warning: None },
        );
        js_sys::eval("window.__pinnedAnswerResolvers[1]()").unwrap();
        settle_question_drawer(&container).await;
        assert!(submit_btn.disabled() && inline_submit.disabled());
        assert!(!text(&container).contains("Fixture answer refused"));

        // Server completes q-1 -> pinned drawer retires q-1 and advances to q-2 with its draft intact.
        apply_chat_event_from(
            &state,
            "host-1",
            &parent_id,
            ChatEvent::ToolExecutionCompleted(succeeded_completion(
                "q-1",
                ToolExecutionResult::Other {
                    result: serde_json::json!({}),
                },
            )),
            ChatEventSource::Live,
        );
        settle_question_drawer(&container).await;
        let remaining_text = container
            .query_selector("[data-testid='pinned-question-section']")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap();
        assert!(
            remaining_text.contains("1 question")
                && remaining_text.contains("Which rollout strategy?"),
            "completing q-1 advances the pinned drawer to q-2: {remaining_text}"
        );
        let q2_second_opt = container
            .query_selector_all("[data-testid='pinned-question-body'] .ask-question-option")
            .unwrap()
            .item(1)
            .unwrap()
            .dyn_into::<web_sys::Element>()
            .unwrap();
        assert_eq!(
            q2_second_opt.get_attribute("aria-pressed").as_deref(),
            Some("true"),
            "q-2 draft selection remains intact after q-1 resolves"
        );
        let custom = container
            .query_selector(".pinned-question-body input")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlInputElement>()
            .unwrap();
        custom.set_value("Fixture free text");
        custom
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        settle_question_drawer(&container).await;
        state.center_zone.update(|_| {});
        state.pending_user_questions.update(|_| {});
        settle_question_drawer(&container).await;
        assert_eq!(custom.value(), "Fixture free text");
        let submit = container
            .query_selector(".pinned-question-body .ask-question-submit")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlButtonElement>()
            .unwrap();
        submit.click();
        settle_question_drawer(&container).await;
        assert_eq!(
            js_sys::eval("window.__pinnedAnswerSends").unwrap().as_f64(),
            Some(3.0)
        );
        let third: protocol::HumanInputPayload = serde_json::from_str(
            &js_sys::eval("JSON.stringify(window.__pinnedAnswerFrames[2].payload)")
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            third.input.message,
            "Decision: blue-green, Fixture free text"
        );
        // Unmount the originating copy before its IPC settles.
        container
            .query_selector(".pinned-question-toggle")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        settle_question_drawer(&container).await;
        js_sys::eval("window.__pinnedAnswerResolvers[2]()").unwrap();
        settle_question_drawer(&container).await;
        tab.click();
        settle_question_drawer(&container).await;
        assert!(
            container
                .query_selector(".pinned-question-body .ask-question-submit")
                .unwrap()
                .unwrap()
                .dyn_into::<web_sys::HtmlButtonElement>()
                .unwrap()
                .disabled()
        );

        let inline_q1_text = container
            .query_selector(".inline-q1-host")
            .unwrap()
            .unwrap()
            .text_content()
            .unwrap();
        assert!(
            inline_q1_text.contains("Answer sent"),
            "inline q-1 card settles to completed state: {inline_q1_text}"
        );
        let historical =
            make_question_request("old-question", "Previously answered question?", "Yes", "No");
        let history_stream = StreamPath("/agent/agent-parent/instance-1".to_owned());
        crate::dispatch::clear_stream_seq_for_tests("host-1", &history_stream);
        apply_history_page(
            &state,
            vec![ChatEvent::ToolExecutionCompleted(succeeded_completion(
                "old-question",
                ToolExecutionResult::Other {
                    result: serde_json::json!({}),
                },
            ))],
        );
        crate::dispatch::clear_stream_seq_for_tests("host-1", &history_stream);
        apply_history_page(
            &state,
            vec![
                ChatEvent::MessageAdded(protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: None,
                    timestamp: 0,
                    sender: protocol::MessageSender::Assistant {
                        agent: "claude".to_owned(),
                    },
                    content: "Earlier question".to_owned(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                }),
                ChatEvent::ToolRequest(historical),
            ],
        );
        let old_tool = state
            .chat_row_for_tool_untracked(&parent_id, "old-question")
            .unwrap()
            .message_entry()
            .unwrap()
            .with_untracked(|entry| entry.tool_requests[0].clone());
        let history_root = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("div")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        container.append_child(&history_root).unwrap();
        let history_state = state.clone();
        let _history_handle = mount_to(history_root.clone(), move || {
            provide_context(history_state);
            view! { <ToolCardView agent_ref=Signal::derive(|| Some(parent_ref())) entry=old_tool /> }
        });
        settle_question_drawer(&container).await;
        let historical_submit = history_root
            .query_selector(".ask-question-submit")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlButtonElement>()
            .unwrap();
        assert!(
            historical_submit.disabled(),
            "newest-first history pages must not reopen an answered question"
        );
        assert!(history_root.text_content().unwrap().contains("Answer sent"));
        assert_eq!(
            state
                .pending_user_questions
                .with_untracked(|map| map[&parent_id].len()),
            1,
            "paging history cannot populate the live question inbox"
        );
        state
            .chat_appearance
            .set(crate::appearance::ChatAppearance::Current);
        next_tick().await;
        let activity_header = container
            .query_selector(".inflight-tray-header")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        assert_eq!(count(&container, ".pinned-question-section"), 1);
        assert_eq!(count(&container, ".inflight-tray-body"), 0);
        assert_eq!(
            activity_header.get_attribute("aria-expanded").as_deref(),
            Some("false"),
            "an open question must not announce collapsed activity as expanded"
        );
        activity_header.click();
        next_tick().await;
        assert_eq!(count(&container, ".inflight-tray-body"), 1);
        assert_eq!(
            activity_header.get_attribute("aria-expanded").as_deref(),
            Some("true")
        );
        activity_header.click();
        next_tick().await;
        assert_eq!(count(&container, ".inflight-tray-body"), 0);
        assert_eq!(
            activity_header.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
    }
}
