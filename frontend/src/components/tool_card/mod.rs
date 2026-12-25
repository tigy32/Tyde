//! Tool-call rendering.
//!
//! `ToolCardView` is the per-tool card mounted by the chat row. Body rendering
//! is dispatched by an exhaustive `match` on `ToolRequestType`, with one module
//! per variant. The `ToolOutputMode` signal (`Summary` / `Compact` / `Full`) is
//! a frontend-only viewing preference; it controls how much of the tool's
//! output the body shows. Each renderer decides what `Summary` means for its
//! variant (usually empty), what `Compact` shows under per-tool caps, and what
//! `Full` lays out without truncation.
//!
//! Failures retain their status regardless of request kind. Typed native
//! content is rendered alongside its failure; other failures use `error_result`.

use std::sync::Arc;

use leptos::prelude::*;
use protocol::{
    AgentControlProgress, AgentControlProgressKind, SubAgentProgress, ToolExecutionCompletedData,
    ToolExecutionNormalizationFailure, ToolExecutionOutcome, ToolExecutionResult, ToolProgressData,
    ToolProgressUpdate, ToolRequestType, WorkflowRunState, WorkflowRunStatus,
};
use wasm_bindgen::JsCast;

use crate::components::workflow_view::{WorkflowRunPanel, run_status_label};
use crate::state::{
    ActiveAgentRef, AgentInfo, AppState, StreamingToolRequest, TabContent, ToolCallId,
    ToolOutputMode, ToolRequestEntry,
};

pub(crate) mod ask_user_question;
mod error_result;
mod exit_plan_mode;
mod get_type_docs;
mod modify_file;
mod other;
mod read_files;
mod run_command;
mod search_types;
mod tyde_await_agents;
mod tyde_send_agent_message;

const TOOL_LIST_INLINE_LIMIT: usize = 80;
const TOOL_LIST_HEAD_COUNT: usize = 8;
const TOOL_LIST_TAIL_COUNT: usize = 32;
const SANITIZE_MAX_DEPTH: usize = 8;
const EMBEDDED_JSON_WRAPPER_KEYS: &[&str] = &[
    "arguments",
    "args",
    "input",
    "input_data",
    "inputData",
    "tool_input",
    "toolInput",
    "parameters",
    "params",
];

fn malformed_request_payload<'a>(
    request: &'a ToolRequestType,
    completion: Option<&ToolExecutionCompletedData>,
) -> Option<&'a serde_json::Value> {
    let ToolRequestType::Other { args } = request else {
        return None;
    };
    request_normalization_failed(completion?).then_some(args)
}

fn request_normalization_failed(completion: &ToolExecutionCompletedData) -> bool {
    matches!(
        &completion.outcome,
        ToolExecutionOutcome::Failed {
            normalization_failure: Some(
                ToolExecutionNormalizationFailure::CanonicalRequest
                    | ToolExecutionNormalizationFailure::CanonicalRequestAndResult
            ),
            ..
        }
    )
}

fn normalization_failure(
    completion: &ToolExecutionCompletedData,
) -> Option<ToolExecutionNormalizationFailure> {
    match &completion.outcome {
        ToolExecutionOutcome::Failed {
            normalization_failure,
            ..
        } => *normalization_failure,
        ToolExecutionOutcome::Succeeded { .. } | ToolExecutionOutcome::Cancelled { .. } => None,
    }
}

fn sanitized_request_payload_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(&sanitize_request_payload(value, 0))
        .unwrap_or_else(|_| "\"[SANITIZATION FAILED]\"".to_owned())
}

fn sanitize_request_payload(value: &serde_json::Value, depth: usize) -> serde_json::Value {
    if depth > SANITIZE_MAX_DEPTH {
        return serde_json::Value::String("[REDACTED: MAX DEPTH]".to_owned());
    }
    match value {
        serde_json::Value::Object(fields) => serde_json::Value::Object(
            fields
                .iter()
                .map(|(key, value)| {
                    let sanitized = if is_secret_key(key) {
                        serde_json::Value::String("[REDACTED]".to_owned())
                    } else if is_embedded_json_wrapper(key) {
                        sanitize_embedded_json(value, depth + 1)
                    } else {
                        sanitize_request_payload(value, depth + 1)
                    };
                    (key.clone(), sanitized)
                })
                .collect(),
        ),
        serde_json::Value::Array(values) => serde_json::Value::Array(
            values
                .iter()
                .map(|value| sanitize_request_payload(value, depth + 1))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn sanitize_embedded_json(value: &serde_json::Value, depth: usize) -> serde_json::Value {
    let serde_json::Value::String(text) = value else {
        return sanitize_request_payload(value, depth);
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text) else {
        return value.clone();
    };
    serde_json::Value::String(
        serde_json::to_string(&sanitize_request_payload(&parsed, depth))
            .unwrap_or_else(|_| "[SANITIZATION FAILED]".to_owned()),
    )
}

fn is_embedded_json_wrapper(key: &str) -> bool {
    EMBEDDED_JSON_WRAPPER_KEYS.contains(&key)
}

fn is_secret_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    normalized == "auth"
        || normalized.contains("authorization")
        || normalized.contains("bearer")
        || normalized.contains("cookie")
        || normalized.contains("apikey")
        || normalized.contains("token")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("secret")
        || normalized.contains("privatekey")
        || normalized.contains("credential")
        || normalized.contains("psk")
}

#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) mod test_utils;

fn completed_file_change(entry: &ToolRequestEntry) -> Option<(&str, u64, u64)> {
    match (
        &entry.request.tool_type,
        entry.result.as_ref().map(|result| &result.outcome),
    ) {
        (
            ToolRequestType::ModifyFile { file_path, .. },
            Some(ToolExecutionOutcome::Succeeded {
                result:
                    ToolExecutionResult::ModifyFile {
                        lines_added,
                        lines_removed,
                    },
            }),
        ) => Some((file_path, *lines_added, *lines_removed)),
        _ => None,
    }
}

#[derive(Clone)]
struct ToolDisplayGroup<T> {
    file_requests: bool,
    id: String,
    ids: Vec<String>,
    entries: Vec<T>,
}

// Layout tracks identity and membership; entry signals own live outcomes.
impl<T> PartialEq for ToolDisplayGroup<T> {
    fn eq(&self, other: &Self) -> bool {
        self.file_requests == other.file_requests && self.id == other.id && self.ids == other.ids
    }
}

fn group_tool_rows<T>(
    entries: Vec<T>,
    id: impl Fn(&T) -> String,
    is_file_request: impl Fn(&T) -> bool,
    visible_ids: &std::collections::HashSet<String>,
) -> Vec<ToolDisplayGroup<T>> {
    let mut groups: Vec<ToolDisplayGroup<T>> = Vec::new();
    for entry in entries {
        let file_requests = is_file_request(&entry);
        let tool_id = id(&entry);
        if file_requests && let Some(group) = groups.last_mut().filter(|group| group.file_requests)
        {
            group.entries.push(entry);
        } else {
            groups.push(ToolDisplayGroup {
                file_requests,
                id: tool_id,
                ids: Vec::new(),
                entries: vec![entry],
            });
        }
    }
    groups
        .into_iter()
        .filter_map(|mut group| {
            group.ids = group
                .entries
                .iter()
                .map(&id)
                .filter(|id| visible_ids.contains(id))
                .collect();
            (!group.ids.is_empty()).then_some(group)
        })
        .collect()
}

#[component]
fn FileChangeGroup(
    entries: Signal<Vec<ToolRequestEntry>>,
    expanded: RwSignal<bool>,
    children: Children,
) -> impl IntoView {
    Effect::new(move |_| {
        let choice = expanded.get();
        entries.with(|entries| {
            for entry in entries {
                let member = &entry.presentation.change_group_expanded;
                if member.get_untracked() != choice {
                    member.set(choice);
                }
            }
        });
    });
    let has_changes = move || {
        entries.with(|entries| {
            entries
                .iter()
                .any(|entry| completed_file_change(entry).is_some())
        })
    };
    let label = move || {
        let entries = entries.get();
        let count = entries
            .iter()
            .filter_map(completed_file_change)
            .map(|(path, _, _)| path)
            .collect::<std::collections::HashSet<_>>()
            .len();
        format!(
            "{count} {} changed",
            if count == 1 { "file" } else { "files" }
        )
    };
    view! {
        <div class="file-change-group" class:has-file-changes=has_changes class:file-change-collapsed=move || !expanded.get()>
            <button type="button" class="file-change-heading" aria-expanded=move || expanded.get().to_string() on:click=move |_| {
                let next = !expanded.get_untracked();
                entries.with_untracked(|entries| {
                    for entry in entries {
                        entry.presentation.change_group_expanded.set(next);
                    }
                });
            }>
                <span class="file-change-chevron" aria-hidden="true">{move || if expanded.get() { "⌄" } else { "›" }}</span>
                <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><path d="M6 3h8l4 4v14H6zM14 3v5h4M9 12h6M9 16h6" /></svg>
                <span>{label}</span>
            </button>
            <div class="file-change-entries">{children()}</div>
        </div>
    }
}

#[component]
pub fn ToolCardListView(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    entries: Vec<ToolRequestEntry>,
) -> impl IntoView {
    let appearance = expect_context::<AppState>().chat_appearance;
    let entries = Arc::new(entries);
    let expanded = RwSignal::new(false);
    let total = entries.len();
    let group_entries = entries.clone();
    let groups = Memo::new(move |_| {
        let visible_ids = visible_tool_indexes(
            group_entries.len(),
            expanded.get() || appearance.get() == crate::appearance::ChatAppearance::Ink,
            |index| is_important_tool(&group_entries[index]),
        )
        .into_iter()
        .map(|index| group_entries[index].request.tool_call_id.clone())
        .collect();
        group_tool_rows(
            group_entries.as_ref().clone(),
            |entry: &ToolRequestEntry| entry.request.tool_call_id.clone(),
            |entry| matches!(entry.request.tool_type, ToolRequestType::ModifyFile { .. }),
            &visible_ids,
        )
    });

    view! {
        <div class="chat-card-tools">
            <For
                each=move || groups.get()
                key=|group| group.id.clone()
                let:group
            >
                {if group.file_requests {
                    let expanded = RwSignal::from(group.entries[0].presentation.change_group_expanded.clone());
                    let id = group.id;
                    let visible_id = id.clone();
                    let members = Signal::derive(move || groups.with(|groups| groups.iter()
                        .filter(|group| group.id == id).flat_map(|group| group.entries.iter().cloned()).collect::<Vec<_>>()));
                    let visible_members = Signal::derive(move || groups.with(|groups| groups.iter()
                        .filter(|group| group.id == visible_id).flat_map(|group| group.entries.iter()
                            .filter(|entry| group.ids.contains(&entry.request.tool_call_id)).cloned()).collect::<Vec<_>>()));
                    view! {
                        <FileChangeGroup entries=members expanded=expanded>
                            <For each=move || visible_members.get() key=|entry| entry.request.tool_call_id.clone() let:entry>
                                {let row_class = if completed_file_change(&entry).is_some() { "file-tool-row file-change-row" } else { "file-tool-row file-activity-row" };
                                view! {
                                    <div class=row_class>
                                        <ToolCardView agent_ref=agent_ref entry=entry />
                                    </div>
                                }}
                            </For>
                        </FileChangeGroup>
                    }.into_any()
                } else {
                    group.entries.into_iter().map(|entry| {
                        view! { <ToolCardView agent_ref=agent_ref entry=entry /> }
                    }).collect::<Vec<_>>().into_any()
                }}
            </For>
            <ToolListSummary
                total=move || total
                hidden_count={
                    let entries = entries.clone();
                    move || {
                        let visible = visible_tool_indexes(entries.len(), expanded.get(), |idx| {
                            is_important_tool(&entries[idx])
                        })
                        .len();
                        entries.len().saturating_sub(visible)
                    }
                }
                expanded=expanded
            />
        </div>
    }
}

#[component]
pub fn StreamingToolCardListView(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    entries: ArcRwSignal<Vec<StreamingToolRequest>>,
) -> impl IntoView {
    let appearance = expect_context::<AppState>().chat_appearance;
    let expanded = RwSignal::new(false);
    let group_entries = entries.clone();
    let groups = Memo::new(move |_| {
        group_entries.with(|tools| {
            let visible_ids = visible_tool_indexes(
                tools.len(),
                expanded.get() || appearance.get() == crate::appearance::ChatAppearance::Ink,
                |index| tools[index].entry.with_untracked(is_important_tool),
            )
            .into_iter()
            .map(|index| tools[index].tool_call_id.clone())
            .collect();
            group_tool_rows(
                tools.clone(),
                |tool: &StreamingToolRequest| tool.tool_call_id.clone(),
                |tool| {
                    tool.entry.with_untracked(|entry| {
                        matches!(entry.request.tool_type, ToolRequestType::ModifyFile { .. })
                    })
                },
                &visible_ids,
            )
        })
    });

    view! {
        <div class="chat-card-tools">
            <For
                each=move || groups.get()
                key=|group| group.id.clone()
                let:group
            >
                {if group.file_requests {
                    let expanded = RwSignal::from(group.entries[0].entry.with_untracked(|entry| entry.presentation.change_group_expanded.clone()));
                    let id = group.id;
                    let visible_id = id.clone();
                    let members = Signal::derive(move || groups.with(|groups| groups.iter()
                        .filter(|group| group.id == id).flat_map(|group| group.entries.iter().cloned()).collect::<Vec<_>>()));
                    let visible_members = Signal::derive(move || groups.with(|groups| groups.iter()
                        .filter(|group| group.id == visible_id).flat_map(|group| group.entries.iter()
                            .filter(|entry| group.ids.contains(&entry.tool_call_id)).cloned()).collect::<Vec<_>>()));
                    view! {
                        <FileChangeGroup entries=Signal::derive(move || members.get().iter().map(|tool| tool.entry.get()).collect()) expanded=expanded>
                            <For each=move || visible_members.get() key=|tool| tool.tool_call_id.clone() let:tool>
                                {let class_entry = tool.entry.clone();
                                view! {
                                    <div class=move || if class_entry.with(|entry| completed_file_change(entry).is_some()) { "file-tool-row file-change-row" } else { "file-tool-row file-activity-row" }>
                                        <StreamingToolCardView agent_ref=agent_ref entry=tool.entry />
                                    </div>
                                }}
                            </For>
                        </FileChangeGroup>
                    }.into_any()
                } else {
                    group.entries.into_iter().map(|tool| {
                        view! { <StreamingToolCardView agent_ref=agent_ref entry=tool.entry /> }
                    }).collect::<Vec<_>>().into_any()
                }}
            </For>
            <ToolListSummary
                total={
                    let entries = entries.clone();
                    move || entries.with(|tools| tools.len())
                }
                hidden_count={
                    let entries = entries.clone();
                    move || {
                        entries.with(|tools| {
                            let visible = visible_tool_indexes(tools.len(), expanded.get(), |idx| {
                                tools[idx].entry.with_untracked(is_important_tool)
                            })
                            .len();
                            tools.len().saturating_sub(visible)
                        })
                    }
                }
                expanded=expanded
            />
        </div>
    }
}

#[component]
fn StreamingToolCardView(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    entry: ArcRwSignal<ToolRequestEntry>,
) -> impl IntoView {
    view! {
        {move || view! { <ToolCardView agent_ref=agent_ref entry=entry.get() /> }}
    }
}

#[component]
fn ToolListSummary(
    total: impl Fn() -> usize + Send + Sync + 'static,
    hidden_count: impl Fn() -> usize + Send + Sync + 'static,
    expanded: RwSignal<bool>,
) -> impl IntoView {
    let appearance = expect_context::<AppState>().chat_appearance;
    view! {
        {move || {
            let total = total();
            if total <= TOOL_LIST_INLINE_LIMIT || appearance.get() == crate::appearance::ChatAppearance::Ink {
                None
            } else {
                let is_expanded = expanded.get();
                let label = if is_expanded {
                    format!("{total} tools")
                } else {
                    format!("{} tools hidden", hidden_count())
                };
                let button_label = if is_expanded { "Show fewer" } else { "Show all" };
                Some(view! {
                    <div class="tool-list-summary">
                        <span class="tool-list-hidden-count">{label}</span>
                        <button
                            type="button"
                            class="tool-list-expand"
                            on:click=move |_| expanded.update(|value| *value = !*value)
                        >
                            {button_label}
                        </button>
                    </div>
                })
            }
        }}
    }
}

fn visible_tool_indexes<F>(len: usize, expanded: bool, mut is_important: F) -> Vec<usize>
where
    F: FnMut(usize) -> bool,
{
    if expanded || len <= TOOL_LIST_INLINE_LIMIT {
        return (0..len).collect();
    }

    let mut visible = vec![false; len];
    for keep in visible.iter_mut().take(TOOL_LIST_HEAD_COUNT) {
        *keep = true;
    }
    for keep in visible
        .iter_mut()
        .skip(len.saturating_sub(TOOL_LIST_TAIL_COUNT))
    {
        *keep = true;
    }
    for (idx, keep) in visible.iter_mut().enumerate() {
        if is_important(idx) {
            *keep = true;
        }
    }

    visible
        .into_iter()
        .enumerate()
        .filter_map(|(idx, keep)| keep.then_some(idx))
        .collect()
}

fn is_important_tool(entry: &ToolRequestEntry) -> bool {
    // Approval-gated tools (questions, plan approval) stay visible even in
    // collapsed long lists so a successful decision remains discoverable.
    matches!(
        &entry.request.tool_type,
        ToolRequestType::AskUserQuestion { .. } | ToolRequestType::ExitPlanMode { .. }
    ) || entry
        .result
        .as_ref()
        .is_none_or(|result| !matches!(&result.outcome, ToolExecutionOutcome::Succeeded { .. }))
        || entry
            .result
            .as_ref()
            .is_some_and(|result| normalization_failure(result).is_some())
}

#[component]
pub fn ToolCardView(
    /// The chat's agent, plumbed explicitly from the owning view (`None`
    /// only for draft tabs whose agent hasn't spawned yet — no tool
    /// cards exist there). Never inferred from the active tab.
    agent_ref: Signal<Option<ActiveAgentRef>>,
    entry: ToolRequestEntry,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let tool_output_mode = state.tool_output_mode;

    let disclosure = RwSignal::from(entry.presentation.disclosure.clone());
    let chat_appearance = state.chat_appearance;
    // Current retains its component-local lifecycle; only Ink restores choices
    // across reconstruction. Read untracked inside the streaming row's owner.
    if chat_appearance.get_untracked() == crate::appearance::ChatAppearance::Current
        && disclosure.get_untracked() != (None, None)
    {
        disclosure.set((None, None));
    }
    Effect::new(move |previous: Option<ToolOutputMode>| {
        let mode = tool_output_mode.get();
        if previous.is_some()
            && chat_appearance.get_untracked() == crate::appearance::ChatAppearance::Current
        {
            disclosure.set((None, None));
        }
        mode
    });
    let file_change = completed_file_change(&entry)
        .map(|(path, added, removed)| (path.to_owned(), added, removed));
    let tool_name = entry.tool_name;
    let tool_call_id = entry.request.tool_call_id.clone();
    let tool_type = entry.request.tool_type;
    let result = entry.result;
    let malformed_payload = malformed_request_payload(&tool_type, result.as_ref()).cloned();
    let normalization_failure = result.as_ref().and_then(normalization_failure);
    let normalization_failed = normalization_failure.is_some();

    // Live progress is read reactively from the central store — never
    // from the entry — so the card keeps updating inside keyed `<For>`
    // rows and after the turn ends, without remounting (a remount would
    // also discard the user's collapse state on every snapshot).
    let progress: Signal<Option<ToolProgressData>> = Signal::derive({
        let state = state.clone();
        let tool_call_id = tool_call_id.clone();
        move || {
            let agent_id = agent_ref.get()?.agent_id;
            let key = (agent_id, ToolCallId(tool_call_id.clone()));
            state
                .tool_progress
                .with(|map| map.get(&key).cloned())
                .map(|signal| signal.get())
        }
    });
    let workflow_run: Signal<Option<WorkflowRunState>> =
        Signal::derive(move || match progress.get().map(|data| data.update) {
            Some(ToolProgressUpdate::Workflow(run)) => Some(run),
            _ => None,
        });
    let subagent_progress: Signal<Option<SubAgentProgress>> =
        Signal::derive(move || match progress.get().map(|data| data.update) {
            Some(ToolProgressUpdate::SubAgent(progress)) => Some(progress),
            _ => None,
        });
    let agent_control_progress: Signal<Option<AgentControlProgress>> =
        Signal::derive(move || match progress.get().map(|data| data.update) {
            Some(ToolProgressUpdate::AgentControl(progress)) => Some(progress),
            _ => None,
        });
    // Background execution is a scheduling mode of the same tool call. The
    // call stays running until its one terminal completion arrives.
    let background_running = Signal::derive(move || {
        workflow_run
            .get()
            .is_some_and(|run| run.status == WorkflowRunStatus::Running)
            || subagent_progress
                .get()
                .is_some_and(|progress| !progress.completed)
    });
    // The body shape (workflow panel vs regular renderer) flips at most
    // once, when the first snapshot arrives — memoized so per-snapshot
    // updates don't recreate the body, only its inner reactive text.
    let is_workflow = Memo::new(move |_| workflow_run.with(|run| run.is_some()));

    let has_result = result.is_some();
    let result_success = result.as_ref().is_some_and(|completion| {
        matches!(&completion.outcome, ToolExecutionOutcome::Succeeded { .. })
    }) && !normalization_failed;
    let result_cancelled = result
        .as_ref()
        .is_some_and(|result| matches!(&result.outcome, ToolExecutionOutcome::Cancelled { .. }));
    let result_failed = has_result && !result_success;

    let is_exit_plan_mode = matches!(tool_type, ToolRequestType::ExitPlanMode { .. });
    let plan_decision = match result.as_ref().map(|completion| &completion.outcome) {
        Some(ToolExecutionOutcome::Succeeded {
            result: ToolExecutionResult::ExitPlanMode { decision, .. },
        }) => Some(*decision),
        _ => None,
    };

    let status_class = move || {
        if !has_result || (background_running.get() && !result_failed) {
            "tool-status-text pending"
        } else if result_cancelled {
            "tool-status-text cancelled"
        } else if plan_decision == Some(protocol::ExitPlanModeDecision::Reject) {
            "tool-status-text rejected"
        } else if result_success && is_exit_plan_mode && plan_decision.is_none() {
            "tool-status-text failure"
        } else if result_success {
            "tool-status-text success"
        } else {
            "tool-status-text failure"
        }
    };

    let is_ask_user_question = matches!(tool_type, ToolRequestType::AskUserQuestion { .. });
    let card_ref = NodeRef::<leptos::html::Details>::new();
    if is_ask_user_question && !has_result {
        ask_user_question::observe_inline_question(ask_user_question::InlineQuestion {
            card: card_ref,
            agent_ref,
            tool_call_id: ToolCallId(tool_call_id.clone()),
        });
    }
    let status_label = move || {
        if !has_result && is_ask_user_question {
            "Awaiting answer".to_owned()
        } else if !has_result && is_exit_plan_mode {
            "Awaiting approval".to_owned()
        } else if !has_result || (background_running.get() && !result_failed) {
            "Running\u{2026}".to_owned()
        } else if result_cancelled {
            "Cancelled".to_owned()
        } else if result_success && is_exit_plan_mode {
            match plan_decision {
                Some(decision) => exit_plan_mode::decision_label(decision).to_owned(),
                None => "Decision unavailable".to_owned(),
            }
        } else if result_success {
            "Done".to_owned()
        } else {
            "Failed".to_owned()
        }
    };

    let action = Arc::new(ToolAction::of(&tool_name, &tool_type));
    let action_label = move || {
        if !has_result && (is_ask_user_question || is_exit_plan_mode) {
            action.done.clone()
        } else if !has_result || (background_running.get() && !result_failed) {
            action.running.clone()
        } else if result_success {
            action.done.clone()
        } else {
            action.base.clone()
        }
    };

    let (icon, header_detail) = tool_icon_and_detail(&tool_name, &tool_type);

    // A send-message card names its recipient in the header, so "who was
    // messaged" is answerable while the card is collapsed. The name has to be
    // resolved here rather than in `tool_icon_and_detail` because it comes from
    // server-owned agent state; the request alone carries only a uuid.
    let send_recipient_id = match &tool_type {
        ToolRequestType::TydeSendAgentMessage { agent_id, .. } => Some(agent_id.clone()),
        _ => None,
    };
    let recipient_handle = send_recipient_id
        .map(|agent_id| persistent_agent_resolution(&state, agent_ref, agent_id, None));
    let recipient_detail: Signal<Option<String>> =
        Signal::derive(move || recipient_handle.map(|handle| handle.display_name.get()));

    let header_detail = move || {
        workflow_run
            .get()
            .map(|run| run.workflow_name)
            .or_else(|| {
                agent_control_progress
                    .get()
                    .map(|progress| agent_control_header_detail(&progress))
            })
            .or_else(|| recipient_detail.get())
            .or_else(|| header_detail.clone())
    };

    let completion_summary = if let Some(failure) = normalization_failure {
        Some(match failure {
            ToolExecutionNormalizationFailure::CanonicalRequest => {
                "request normalization failed".to_owned()
            }
            ToolExecutionNormalizationFailure::CanonicalResult => {
                "result normalization failed".to_owned()
            }
            ToolExecutionNormalizationFailure::CanonicalRequestAndResult => {
                "request and result normalization failed".to_owned()
            }
        })
    } else {
        result
            .as_ref()
            .map(|completion| completion_outcome_summary(&tool_type, &completion.outcome))
    };

    let body_tool_type = tool_type.clone();
    let body_outcome = result.as_ref().map(|r| r.outcome.clone());
    let body_tool_type_slot = StoredValue::new_local(body_tool_type);
    let body_outcome_slot = StoredValue::new_local(body_outcome);
    let malformed_payload_slot = StoredValue::new_local(malformed_payload);
    let tool_call_id_slot = StoredValue::new_local(tool_call_id);
    // An approval-gated card *is* its own interaction surface: collapsed, a
    // question is unanswerable and a plan unapprovable, so those two ignore the
    // mode default. Malformed drift is separately pinned open in `on:toggle`.
    let always_open = is_ask_user_question || is_exit_plan_mode || normalization_failed;
    // `Full` opens; `Compact` and `Summary` start at the header line. Nothing
    // here reads live progress: the running/failed state used to feed this and
    // re-asserted the default on every progress tick, which reopened a card the
    // user had collapsed mid-run.
    let mode_default_open = move || always_open || tool_output_mode.get() == ToolOutputMode::Full;
    // `None` until the user works the disclosure themselves, after which their
    // choice outranks the default in the output mode where it was made.
    let card_open = move || {
        if normalization_failed {
            return true;
        }
        let (mode, choice) = disclosure.get();
        if mode == Some(tool_output_mode.get()) {
            choice.unwrap_or_else(mode_default_open)
        } else {
            mode_default_open()
        }
    };
    // A collapsed body still renders (and stays mounted across a toggle) so a
    // card keeps its "Show more" and draft-feedback state; `<details>` owns
    // the hiding. `Summary` has no body to render until it is opened.
    let render_body_when = move || tool_output_mode.get() != ToolOutputMode::Summary || card_open();

    // Only renderers with different Summary output depend on appearance;
    // rebuilding identical bodies would discard their disclosure/feedback state.
    let summary_request_has_output = match &tool_type {
        ToolRequestType::ModifyFile { .. }
        | ToolRequestType::RunCommand { .. }
        | ToolRequestType::ReadFiles { .. }
        | ToolRequestType::SearchTypes { .. }
        | ToolRequestType::GetTypeDocs { .. }
        | ToolRequestType::ViewImage { .. }
        | ToolRequestType::Other { .. } => true,
        ToolRequestType::TydeSendAgentMessage { .. }
        | ToolRequestType::TydeAwaitAgents { .. }
        | ToolRequestType::AskUserQuestion { .. }
        | ToolRequestType::ExitPlanMode { .. }
        | ToolRequestType::AgentSpawn { .. }
        | ToolRequestType::GenerateImage { .. }
        | ToolRequestType::WebSearch { .. }
        | ToolRequestType::Sleep { .. } => false,
    };
    let summary_hides_output = match result.as_ref().map(|result| &result.outcome) {
        Some(
            ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::NativeContent { .. },
            }
            | ToolExecutionOutcome::Failed {
                result: Some(ToolExecutionResult::NativeContent { .. }),
                ..
            },
        ) => false,
        Some(ToolExecutionOutcome::Cancelled { .. }) => false,
        Some(ToolExecutionOutcome::Failed { .. }) => true,
        Some(ToolExecutionOutcome::Succeeded { .. }) | None => summary_request_has_output,
    };
    let body_mode = Memo::new(move |_| {
        let mode = tool_output_mode.get();
        if summary_hides_output
            && mode == ToolOutputMode::Summary
            && chat_appearance.get().uses_ink_chrome()
        {
            ToolOutputMode::Compact
        } else {
            mode
        }
    });
    view! {
        <details
            node_ref=card_ref
            class=if normalization_failed { "tool-card tool-card-malformed" } else { "tool-card" }
            data-tool-kind=match tool_type {
                ToolRequestType::RunCommand { .. } => "command",
                ToolRequestType::AskUserQuestion { .. } | ToolRequestType::ExitPlanMode { .. } => "decision",
                _ => "tool",
            }
            aria-label={let tool_name = tool_name.clone(); move || {
                if normalization_failed {
                    Some("Tool failed: canonical data could not be normalized".to_owned())
                } else {
                    (chat_appearance.get() == crate::appearance::ChatAppearance::Ink)
                        .then(|| format!("{tool_name}: {}", status_label()))
                }
            }}
            prop:open=card_open
            on:toggle=move |ev: leptos::ev::Event| {
                if let Some(target) = ev.target()
                    && let Ok(el) = target.dyn_into::<web_sys::HtmlDetailsElement>()
                {
                    if normalization_failed && !el.open() {
                        el.set_open(true);
                    }
                    disclosure.set((Some(tool_output_mode.get_untracked()), Some(el.open())));
                }
            }
        >
            <summary class="tool-card-header">
                // Purely decorative: the tool name beside it is the accessible
                // label, so a screen reader announcing the emoji adds only noise.
                <span class="tool-card-icon" aria-hidden="true">{icon}</span>
                <Show when=move || chat_appearance.get().uses_ink_chrome()>
                    <span class="tool-card-action">{action_label.clone()}</span>
                </Show>
                <span class="tool-card-name" title={let title = tool_name.clone(); move || chat_appearance.get().uses_ink_chrome().then(|| title.clone())}>{tool_name.clone()}</span>
                <span class="ink-command-label">"Command"</span>
                {move || header_detail().map(|d| view! {
                    <span class="tool-card-detail" title={let title = d.clone(); move || chat_appearance.get().uses_ink_chrome().then(|| title.clone())}>{d.clone()}</span>
                })}
                {file_change.map(|(path, added, removed)| {
                    let short = short_path(&path);
                    let shown = {
                        let path = path.clone();
                        move || if chat_appearance.get() == crate::appearance::ChatAppearance::Notebook { short.clone() } else { path.clone() }
                    };
                    view! {
                    <svg class="ink-file-icon" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><path d="M6 3h8l4 4v14H6zM14 3v5h4M9 12h6M9 16h6" /></svg>
                    <span class="ink-file-path" title=path>{shown}</span>
                    <span class="ink-file-counts"><span class="ink-file-added">{format!("+{added}")}</span><span class="ink-file-removed">{format!("−{removed}")}</span></span>
                    }
                })}
                {completion_summary.map(|s| view! {
                    <span class="tool-completion-summary">{s}</span>
                })}
                <span class=status_class>{status_label}</span>
                // The native <details>/<summary> already announces its own
                // expanded state; the glyph is decoration on top of that.
                <span class="tool-chevron" aria-hidden="true">"\u{25b6}"</span>
            </summary>
            <Show when=render_body_when>
                <div class="tool-card-body">
                    {move || {
                        // A workflow card's body IS the live run view —
                        // the generic args/result JSON adds nothing.
                        if is_workflow.get() {
                            let tool_call_id = tool_call_id_slot.with_value(Clone::clone);
                            return workflow_card_body(agent_ref, workflow_run, tool_call_id)
                                .into_any();
                        }
                        view! {
                            <div>
                                {(normalization_failure == Some(
                                    ToolExecutionNormalizationFailure::CanonicalResult,
                                )).then(|| view! {
                                    <div class="tool-typed-mismatch" role="alert">
                                        "The canonical tool result could not be normalized."
                                    </div>
                                })}
                                {move || {
                                    agent_control_progress.get().map(|progress| {
                                        agent_control_receipt(agent_ref, progress)
                                    })
                                }}
                                {move || {
                                    subagent_progress.get().map(|progress| {
                                        subagent_status_line(agent_ref, progress)
                                    })
                                }}
                                {move || {
                                    let mode = body_mode.get();
                                    tool_call_id_slot.with_value(|tool_call_id| {
                                        body_tool_type_slot.with_value(|body_tool_type| {
                                            body_outcome_slot.with_value(|body_outcome| {
                                                malformed_payload_slot.with_value(|malformed_payload| {
                                                    render_body(
                                                        agent_ref,
                                                        tool_call_id,
                                                        body_tool_type,
                                                        body_outcome.as_ref(),
                                                        malformed_payload.as_ref(),
                                                        mode,
                                                        result_failed,
                                                    )
                                                })
                                            })
                                        })
                                    })
                                }}
                            </div>
                        }
                        .into_any()
                    }}
                </div>
            </Show>
        </details>
    }
}

/// Dispatch table from request kind → renderer module. The compiler enforces
/// exhaustiveness here: adding a new `ToolRequestType` variant fails the build
/// until a renderer is wired in.
///
/// Failures short-circuit the dispatch regardless of which request kind issued
/// them. Cancellation is likewise terminal, but is not presented as a failure.
fn render_body(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: &str,
    req: &ToolRequestType,
    outcome: Option<&ToolExecutionOutcome>,
    malformed_payload: Option<&serde_json::Value>,
    mode: ToolOutputMode,
    result_failed: bool,
) -> AnyView {
    let terminal_command_request = (matches!(
        outcome,
        Some(
            ToolExecutionOutcome::Failed { .. }
                | ToolExecutionOutcome::Cancelled { .. }
                | ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::NativeContent { .. }
                }
        )
    ) && matches!(req, ToolRequestType::RunCommand { .. })
        && expect_context::<AppState>().chat_appearance.get()
            == crate::appearance::ChatAppearance::Ink)
        .then(|| {
            // Summary reaches this body only through explicit disclosure.
            let request_mode = if mode == ToolOutputMode::Summary {
                ToolOutputMode::Compact
            } else {
                mode
            };
            run_command::render(req, None, request_mode)
        });
    let native_content = match outcome {
        Some(ToolExecutionOutcome::Succeeded {
            result: ToolExecutionResult::NativeContent { text, images },
        }) => Some(other::render_native_content(text, images, None)),
        Some(ToolExecutionOutcome::Failed {
            message,
            details,
            result: Some(ToolExecutionResult::NativeContent { text, images }),
            ..
        }) => Some(other::render_native_content(
            text,
            images,
            Some((message, details.as_deref())),
        )),
        _ => None,
    };
    if let Some(native_content) = native_content {
        let request = matches!(req, ToolRequestType::Other { .. })
            .then(|| other::render(req, None, malformed_payload, mode));
        return view! {
            {request}
            {terminal_command_request}
            {native_content}
        }
        .into_any();
    }
    if let Some(ToolExecutionOutcome::Cancelled { message }) = outcome {
        return view! {
            {terminal_command_request}
            <div class="tool-cancelled" role="status">{message.clone()}</div>
        }
        .into_any();
    }
    if let Some(ToolExecutionOutcome::Failed {
        message, details, ..
    }) = outcome
    {
        let error = error_result::render(message, details.as_deref(), malformed_payload, mode);
        return view! { {terminal_command_request} {error} }.into_any();
    }
    let result = match outcome {
        Some(ToolExecutionOutcome::Succeeded { result }) => Some(result),
        None => None,
        Some(ToolExecutionOutcome::Failed { .. } | ToolExecutionOutcome::Cancelled { .. }) => {
            unreachable!("terminal outcomes returned before typed result dispatch")
        }
    };

    match req {
        ToolRequestType::ModifyFile { .. } => modify_file::render(req, result, mode).into_any(),
        ToolRequestType::RunCommand { .. } => run_command::render(req, result, mode).into_any(),
        ToolRequestType::ReadFiles { .. } => read_files::render(
            req,
            result,
            mode,
            expect_context::<AppState>().chat_appearance.get()
                == crate::appearance::ChatAppearance::Ink,
        )
        .into_any(),
        ToolRequestType::SearchTypes { .. } => search_types::render(req, result, mode).into_any(),
        ToolRequestType::GetTypeDocs { .. } => get_type_docs::render(req, result, mode).into_any(),
        // The Tyde orchestration tools own their presentation end to end: a sent
        // message renders as Markdown, an await renders its agent list. Because
        // they are typed variants, they never reach `other::render`, so the raw
        // args/`Result JSON` panels that used to duplicate them are gone by
        // construction rather than suppressed by a flag.
        ToolRequestType::TydeSendAgentMessage { .. } => {
            tyde_send_agent_message::render(agent_ref, tool_call_id, req, result, mode)
        }
        ToolRequestType::TydeAwaitAgents { .. } => {
            tyde_await_agents::render(agent_ref, req, result, mode)
        }
        // A failed completion for a question is no longer answerable: render the
        // raw result instead of the interactive card, mirroring the mobile tool
        // card. Failed outcomes short-circuit above; this arm only covers a
        // typed result that the caller has independently classified as failed.
        ToolRequestType::AskUserQuestion { .. } if result_failed => {
            failed_result_body(result).into_any()
        }
        ToolRequestType::AskUserQuestion { .. } => {
            ask_user_question::render(agent_ref, tool_call_id, req, result, mode).into_any()
        }
        ToolRequestType::ExitPlanMode { .. } => {
            exit_plan_mode::render(agent_ref, tool_call_id, req, result, mode).into_any()
        }
        ToolRequestType::AgentSpawn { prompt, .. } => match prompt {
            Some(prompt) => view! {
                <div class="tool-agent-spawn-prompt">{prompt.clone()}</div>
            }
            .into_any(),
            None => view! {
                <div class="tool-agent-spawn-prompt-unavailable">
                    "Codex did not expose this native sub-agent's prompt."
                </div>
            }
            .into_any(),
        },
        ToolRequestType::GenerateImage { prompt } => view! {
            <div class="tool-image-generation-prompt">
                {prompt.clone().unwrap_or_else(|| "Generating image".to_owned())}
            </div>
        }
        .into_any(),
        ToolRequestType::WebSearch { query } => view! {
            <div class="tool-native-detail">{query.clone()}</div>
        }
        .into_any(),
        ToolRequestType::ViewImage { path } => render_view_image(path, result, mode),
        ToolRequestType::Sleep { duration_ms } => view! {
            <div class="tool-native-detail">{format!("Waiting {} ms", duration_ms)}</div>
        }
        .into_any(),
        ToolRequestType::Other { .. } => {
            other::render(req, result, malformed_payload, mode).into_any()
        }
    }
}

fn render_view_image(
    path: &str,
    result: Option<&ToolExecutionResult>,
    mode: ToolOutputMode,
) -> AnyView {
    let preview = if mode == ToolOutputMode::Summary {
        ().into_any()
    } else {
        match result {
            Some(ToolExecutionResult::ViewImage { image: Some(image), .. }) => view! {
                <ViewedImagePreview path=path.to_owned() image=image.clone() compact=mode == ToolOutputMode::Compact />
            }.into_any(),
            Some(ToolExecutionResult::ViewImage { preview_error, .. }) => view! {
                <div role="status">
                    {preview_error.clone().unwrap_or_else(|| "No image preview was saved for this tool call.".to_owned())}
                </div>
            }.into_any(),
            _ => view! { <div role="status">"Waiting for image preview…"</div> }.into_any(),
        }
    };
    view! {
        <div class="tool-native-detail">{path.to_owned()}</div>
        {preview}
    }
    .into_any()
}

#[component]
fn ViewedImagePreview(path: String, image: protocol::ImageData, compact: bool) -> impl IntoView {
    let source = crate::image_source::image_source(&image.data, &image.media_type);
    let current = RwSignal::new(None::<usize>);
    let preview = match source {
        Ok(source) => {
            let sources: Arc<[String]> = vec![source.clone()].into();
            let failed = RwSignal::new(false);
            view! {
                <Show when=move || !failed.get() fallback=|| view! {
                    <div role="alert">"Preview could not be decoded"</div>
                }>
                    <button
                        type="button"
                        class="chat-card-image-button"
                        aria-label="Open image full size"
                        on:click=move |_| current.set(Some(0))
                    >
                        <img
                            src=source.clone()
                            alt=format!("Preview of {path}")
                            loading="lazy"
                            on:error=move |_| failed.set(true)
                        />
                    </button>
                </Show>
                <Show when=move || current.get().is_some()>
                    <crate::components::image_lightbox::ImageLightbox sources=sources.clone() current=current />
                </Show>
            }
            .into_any()
        }
        Err(error) => view! { <div role="alert">{error}</div> }.into_any(),
    };
    view! {
        <div class="tool-view-image" class:tool-view-image-compact=compact>
            {preview}
        </div>
    }
}

/// Body for a Workflow tool card: the live run view (phase-grouped agent
/// rows + aggregate footer) and a link to the dedicated workflow tab.
fn workflow_card_body(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    run: Signal<Option<WorkflowRunState>>,
    tool_call_id: String,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let header = move || {
        run.get().map(|run| {
            format!(
                "{} \u{b7} {}",
                run.workflow_name,
                run_status_label(run.status)
            )
        })
    };

    let on_open = move |_: web_sys::MouseEvent| {
        let Some(agent_ref) = agent_ref.get_untracked() else {
            log::error!("Open workflow clicked on a card with no resolved agent");
            return;
        };
        let Some(run) = run.get_untracked() else {
            log::error!("Open workflow clicked before any run snapshot");
            return;
        };
        state.open_tab(
            TabContent::Workflow {
                agent_ref,
                tool_call_id: ToolCallId(tool_call_id.clone()),
            },
            format!("Workflow: {}", run.workflow_name),
            true,
        );
    };

    view! {
        <div class="tool-live-workflow">
            <div class="tool-live-header">
                <span class="tool-live-title">{header}</span>
                <button class="tool-live-link" on:click=on_open>"Open workflow"</button>
            </div>
            <WorkflowRunPanel run=run />
        </div>
    }
}

fn agent_control_header_detail(progress: &AgentControlProgress) -> String {
    match (progress.progress_kind, progress.agents.len()) {
        (AgentControlProgressKind::Spawn, 1) => "Spawned agent".to_owned(),
        (AgentControlProgressKind::Spawn, count) => format!("Spawned {count} agents"),
        (AgentControlProgressKind::Await, 1) => "Awaiting agent".to_owned(),
        (AgentControlProgressKind::Await, count) => format!("Awaiting {count} agents"),
    }
}

/// Receipt list for a spawn/await card: one row per referenced agent — its
/// live name with an "Open agent" action — plus a pointer to the In-flight
/// tray. Deliberately **not** a live monitor — per-agent status, previews,
/// and stats render exactly once, in the tray. Rendering them here too is
/// the spawn/await duplication the tray was introduced to remove: both cards
/// derived identical live rows from the same global signals, so every child
/// agent appeared twice on screen.
fn agent_control_receipt(
    parent_ref: Signal<Option<ActiveAgentRef>>,
    progress: AgentControlProgress,
) -> impl IntoView {
    let agents = progress.agents;

    view! {
        <div class="tool-live-agent-control">
            <For
                each=move || agents.clone()
                key=|agent| agent.agent_id.0.clone()
                let:agent
            >
                {
                    let state = expect_context::<AppState>();
                    let agent_id = agent.agent_id.clone();
                    let handle = persistent_agent_resolution(
                        &state,
                        parent_ref,
                        agent_id,
                        agent.name.clone(),
                    );
                    view! {
                        <div class="tool-live-agent-receipt-row">
                            <span class="tool-live-agent-name">
                                {move || handle.display_name.get()}
                            </span>
                            {agent_open_action(
                                state,
                                handle.resolution,
                                "tool-live-link tool-live-agent-receipt-link",
                            )}
                        </div>
                    }
                }
            </For>
            <span class="tool-live-agent-receipt-hint">
                "live status in the In-flight tray"
            </span>
        </div>
    }
}

/// Result of resolving a persistent transcript reference against the current
/// server-owned registry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PersistentAgentResolution {
    Resolved(Box<AgentInfo>),
    NotFound,
    Ambiguous,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PersistentAgentAlias {
    team_member_id: Option<protocol::TeamMemberId>,
    name: Option<String>,
}

/// Resolve a transcript's durable agent reference against only the current
/// registry. Exact ids are global and decisive. Alias recovery is restricted
/// to current direct children of a parent that itself still exists.
pub(crate) fn resolve_persistent_agent(
    agents: &[AgentInfo],
    parent: Option<&ActiveAgentRef>,
    agent_id: &protocol::AgentId,
    team_member_id: Option<&protocol::TeamMemberId>,
    name: Option<&str>,
) -> PersistentAgentResolution {
    let exact = agents
        .iter()
        .filter(|agent| agent.agent_id == *agent_id)
        .collect::<Vec<_>>();
    if exact.len() == 1 {
        return PersistentAgentResolution::Resolved(Box::new(exact[0].clone()));
    }
    if exact.len() > 1 {
        let Some(parent) = parent else {
            return PersistentAgentResolution::Ambiguous;
        };
        let children = exact
            .into_iter()
            .filter(|agent| agent.parent_agent_id.as_ref() == Some(&parent.agent_id))
            .collect::<Vec<_>>();
        return match children.as_slice() {
            [agent] => PersistentAgentResolution::Resolved(Box::new((*agent).clone())),
            _ => PersistentAgentResolution::Ambiguous,
        };
    }

    let Some(parent) = parent else {
        return PersistentAgentResolution::Unavailable;
    };
    if !agents.iter().any(|agent| agent.agent_id == parent.agent_id) {
        return PersistentAgentResolution::Unavailable;
    }
    let children = agents
        .iter()
        .filter(|agent| agent.parent_agent_id.as_ref() == Some(&parent.agent_id))
        .collect::<Vec<_>>();

    if let Some(team_member_id) = team_member_id {
        let matches = children
            .iter()
            .filter(|agent| agent.team_member_id.as_ref() == Some(team_member_id))
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [agent] => return PersistentAgentResolution::Resolved(Box::new((**agent).clone())),
            [] => {}
            _ => return PersistentAgentResolution::Ambiguous,
        }
    }

    if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
        let matches = children
            .iter()
            .filter(|agent| agent.name == name)
            .collect::<Vec<_>>();
        return match matches.as_slice() {
            [agent] => PersistentAgentResolution::Resolved(Box::new((**agent).clone())),
            [] => PersistentAgentResolution::NotFound,
            _ => PersistentAgentResolution::Ambiguous,
        };
    }
    PersistentAgentResolution::NotFound
}

pub(crate) fn agent_display_name(
    state: &AppState,
    parent: Option<ActiveAgentRef>,
    agent_id: &protocol::AgentId,
    fallback_name: Option<&str>,
) -> String {
    match state.agents.with(|agents| {
        resolve_persistent_agent(agents, parent.as_ref(), agent_id, None, fallback_name)
    }) {
        PersistentAgentResolution::Resolved(agent) => agent.name,
        _ => fallback_name
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| agent_id.0.clone()),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PersistentAgentHandle {
    pub resolution: Memo<PersistentAgentResolution>,
    pub display_name: Memo<String>,
}

pub(crate) fn persistent_agent_resolution(
    state: &AppState,
    parent_ref: Signal<Option<ActiveAgentRef>>,
    agent_id: protocol::AgentId,
    explicit_name: Option<String>,
) -> PersistentAgentHandle {
    let alias = RwSignal::new(PersistentAgentAlias {
        team_member_id: None,
        name: explicit_name.filter(|name| !name.trim().is_empty()),
    });
    let resolution = Memo::new({
        let state = state.clone();
        let agent_id = agent_id.clone();
        move |_| {
            let parent = parent_ref.get();
            let alias = alias.get();
            state.agents.with(|agents| {
                resolve_persistent_agent(
                    agents,
                    parent.as_ref(),
                    &agent_id,
                    alias.team_member_id.as_ref(),
                    alias.name.as_deref(),
                )
            })
        }
    });
    Effect::new(move |_| {
        if let PersistentAgentResolution::Resolved(agent) = resolution.get() {
            let next = PersistentAgentAlias {
                team_member_id: agent.team_member_id,
                name: (!agent.name.trim().is_empty()).then_some(agent.name),
            };
            if alias.get_untracked() != next {
                alias.set(next);
            }
        }
    });
    let display_name = Memo::new(move |_| match resolution.get() {
        PersistentAgentResolution::Resolved(agent) => agent.name,
        _ => alias.get().name.unwrap_or_else(|| agent_id.0.clone()),
    });
    PersistentAgentHandle {
        resolution,
        display_name,
    }
}

pub(crate) fn agent_open_action(
    state: AppState,
    resolution: Memo<PersistentAgentResolution>,
    class: &'static str,
) -> impl IntoView {
    let attempted = RwSignal::new(false);
    Effect::new(move |_| {
        if matches!(resolution.get(), PersistentAgentResolution::Resolved(_)) {
            attempted.set(false);
        }
    });
    let open_state = state.clone();
    let on_open = move |_: web_sys::MouseEvent| match resolution.get_untracked() {
        PersistentAgentResolution::Resolved(agent) => {
            crate::components::agents_panel::open_agent_chat(&open_state, &agent)
        }
        _ => attempted.set(true),
    };
    view! {
        <button type="button" class=class on:click=on_open>"Open agent"</button>
        {move || {
            if !attempted.get() {
                return ().into_any();
            }
            match resolution.get() {
                PersistentAgentResolution::Resolved(_) => ().into_any(),
                PersistentAgentResolution::Unavailable => view! {
                    <div class="tool-agent-open-feedback" role="status">
                        "Agent unavailable while its parent reconnects. Try again."
                    </div>
                }.into_any(),
                PersistentAgentResolution::NotFound => view! {
                    <div class="tool-agent-open-feedback" role="alert">
                        "This agent is no longer in the current registry. Try again after it reconnects."
                    </div>
                }.into_any(),
                PersistentAgentResolution::Ambiguous => view! {
                    <div class="tool-agent-open-feedback" role="alert">
                        "Multiple current agents match this card, so Tyde cannot open one safely."
                    </div>
                }.into_any(),
            }
        }}
    }
}

/// Receipt line on a Task tool card for its sub-agent, with a link that opens
/// the sub-agent's own chat tab. While the sub-agent runs this names it and
/// defers to the In-flight tray — the live last-tool/tool-count detail renders
/// there, once. On completion it records the final outcome, which is the one
/// fact a live surface cannot keep: the tray's rows always show *now*.
fn subagent_status_line(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    progress: SubAgentProgress,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let agent_id = progress.agent_id.clone();
    let handle =
        persistent_agent_resolution(&state, agent_ref, agent_id, Some(progress.agent_name));
    let completed = progress.completed;
    let tool_calls = progress.tool_calls;
    let status_text = move || {
        let name = handle.display_name.get();
        if completed {
            format!("\u{2713} {name} finished \u{b7} {tool_calls} tool calls")
        } else {
            format!("\u{27f3} {name} running \u{b7} live status in the In-flight tray")
        }
    };

    view! {
        <div class="tool-live-subagent">
            <span class="tool-live-title">{status_text}</span>
            {agent_open_action(state, handle.resolution, "tool-live-link")}
        </div>
    }
}

/// Body for a tool whose request kind has an interactive renderer (currently
/// only `AskUserQuestion`) but whose completion failed, so the interactive UI
/// must not show. `Error` results are handled by the shell's short-circuit; this
/// renders any other non-success result as raw JSON.
fn failed_result_body(result: Option<&ToolExecutionResult>) -> AnyView {
    let Some(result) = result else {
        return ().into_any();
    };
    let pretty = serde_json::to_string_pretty(result).unwrap_or_else(|_| format!("{result:?}"));
    view! { <pre class="tool-raw-result">{pretty}</pre> }.into_any()
}

// ── Header bits ─────────────────────────────────────────────────────────

/// Notebook's plain-language name for a tool call, in each tense its canonical
/// status can take. Untyped tools are named by their own tool name, so the
/// label never claims more than the request says.
struct ToolAction {
    base: String,
    running: String,
    done: String,
}

impl ToolAction {
    fn of(name: &str, tool_type: &ToolRequestType) -> Self {
        let plural = |count: usize, one: &str, many: &str| {
            if count == 1 {
                one.to_owned()
            } else {
                many.to_owned()
            }
        };
        let (verb, running, done, object) = match tool_type {
            ToolRequestType::ModifyFile { .. } => ("Edit", "Editing", "Edited", "file".to_owned()),
            ToolRequestType::RunCommand { .. } => ("Run", "Running", "Ran", "command".to_owned()),
            ToolRequestType::ReadFiles { file_paths } => (
                "Read",
                "Reading",
                "Read",
                plural(file_paths.len(), "file", "files"),
            ),
            ToolRequestType::SearchTypes { .. } => {
                ("Search", "Searching", "Searched", "types".to_owned())
            }
            ToolRequestType::GetTypeDocs { .. } => {
                ("Read", "Reading", "Read", "type docs".to_owned())
            }
            ToolRequestType::AskUserQuestion { questions, .. } => (
                "Ask",
                "Asking",
                "Asked",
                plural(questions.len(), "question", "questions"),
            ),
            ToolRequestType::ExitPlanMode { .. } => {
                ("Propose", "Proposing", "Proposed", "plan".to_owned())
            }
            ToolRequestType::AgentSpawn { .. } => {
                ("Start", "Starting", "Started", "agent".to_owned())
            }
            ToolRequestType::GenerateImage { .. } => {
                ("Generate", "Generating", "Generated", "image".to_owned())
            }
            ToolRequestType::WebSearch { .. } => {
                ("Search", "Searching", "Searched", "the web".to_owned())
            }
            ToolRequestType::ViewImage { .. } => ("View", "Viewing", "Viewed", "image".to_owned()),
            ToolRequestType::Sleep { .. } => ("Wait", "Waiting", "Waited", String::new()),
            ToolRequestType::TydeSendAgentMessage { .. } => {
                ("Message", "Messaging", "Messaged", "agent".to_owned())
            }
            ToolRequestType::TydeAwaitAgents { agent_ids } => (
                "Wait for",
                "Waiting for",
                "Waited for",
                plural(agent_ids.len(), "agent", "agents"),
            ),
            ToolRequestType::Other { .. } => {
                let label = humanized_tool_name(name);
                return Self {
                    base: label.clone(),
                    running: label.clone(),
                    done: label,
                };
            }
        };
        let phrase = |verb: &str| {
            if object.is_empty() {
                verb.to_owned()
            } else {
                format!("{verb} {object}")
            }
        };
        Self {
            base: phrase(verb),
            running: phrase(running),
            done: phrase(done),
        }
    }
}

/// `mcp__tyde-agent-control__tyde_create_workbench` → "Tyde create workbench";
/// `WebFetch` → "Web fetch".
fn humanized_tool_name(name: &str) -> String {
    let local = name.rsplit_once("__").map_or(name, |(_, local)| local);
    let mut words = String::with_capacity(local.len() + 4);
    let mut previous: Option<char> = None;
    for ch in local.chars() {
        if ch == '_' || ch == '-' || ch.is_whitespace() {
            if !words.is_empty() && !words.ends_with(' ') {
                words.push(' ');
            }
        } else {
            if ch.is_uppercase() && previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit())
            {
                words.push(' ');
            }
            words.extend(ch.to_lowercase());
        }
        previous = Some(ch);
    }
    let words = words.trim();
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn tool_icon_and_detail(name: &str, tool_type: &ToolRequestType) -> (&'static str, Option<String>) {
    match tool_type {
        ToolRequestType::ModifyFile { file_path, .. } => ("\u{270f}", Some(short_path(file_path))),
        ToolRequestType::RunCommand { command, .. } => ("\u{25b6}", Some(command.clone())),
        ToolRequestType::ReadFiles { file_paths } => {
            let label = if file_paths.len() == 1 {
                short_path(&file_paths[0])
            } else {
                format!("{} files", file_paths.len())
            };
            ("\u{1f4c4}", Some(label))
        }
        ToolRequestType::SearchTypes { type_name, .. } => ("\u{1f50d}", Some(type_name.clone())),
        ToolRequestType::GetTypeDocs { type_path, .. } => ("\u{1f4d6}", Some(type_path.clone())),
        ToolRequestType::AskUserQuestion { questions, .. } => {
            let detail = match questions.len() {
                0 => None,
                1 => questions[0].header.clone(),
                n => Some(format!("{n} questions")),
            };
            ("\u{2753}", detail)
        }
        ToolRequestType::ExitPlanMode { plan_path, .. } => (
            "\u{1f4dd}",
            plan_path.clone().or_else(|| Some("Plan".to_owned())),
        ),
        ToolRequestType::AgentSpawn { name, .. } => (
            "\u{1f916}",
            name.clone().or_else(|| Some("Spawning agent".to_owned())),
        ),
        ToolRequestType::GenerateImage { prompt } => (
            "\u{1f5bc}",
            prompt
                .clone()
                .or_else(|| Some("Generating image".to_owned())),
        ),
        ToolRequestType::WebSearch { query } => ("\u{1f50d}", Some(query.clone())),
        ToolRequestType::ViewImage { path } => ("\u{1f5bc}", Some(short_path(path))),
        ToolRequestType::Sleep { duration_ms } => ("\u{23f1}", Some(format!("{} ms", duration_ms))),
        // The recipient's live name needs app state, so the shell resolves it
        // (see `recipient_detail`). The request alone carries only a uuid, which
        // would be a worse header than none.
        ToolRequestType::TydeSendAgentMessage { .. } => ("\u{1f4ac}", None),
        // Mirrors `agent_control_header_detail`, so the label reads the same
        // whether it comes from the typed request or from live progress.
        ToolRequestType::TydeAwaitAgents { agent_ids } => {
            let detail = if agent_ids.len() == 1 {
                "Awaiting agent".to_owned()
            } else {
                format!("Awaiting {} agents", agent_ids.len())
            };
            ("\u{1f916}", Some(detail))
        }
        ToolRequestType::Other { .. } => {
            let icon = match name {
                n if n.contains("spawn") || n.contains("agent") => "\u{1f916}",
                n if n.contains("ask") || n.contains("question") || n.contains("input") => {
                    "\u{2753}"
                }
                _ => "\u{2699}",
            };
            (icon, None)
        }
    }
}

/// Short header line attached next to the status — legacy parity with
/// `completionHeaderDetail` in tools.ts. Renderer modules don't use this; the
/// shell does.
fn completion_outcome_summary(req: &ToolRequestType, outcome: &ToolExecutionOutcome) -> String {
    match outcome {
        ToolExecutionOutcome::Succeeded { result } => completion_header_summary(req, result),
        ToolExecutionOutcome::Cancelled { .. } => "cancelled".to_owned(),
        ToolExecutionOutcome::Failed { message, .. } => {
            let trimmed = message.replace('\n', " ");
            if trimmed.len() > 90 {
                let end = trimmed.floor_char_boundary(87);
                if end != 87 {
                    log::debug!(
                        "adjusted tool failure header UTF-8 cutoff: bytes={} end={end}",
                        trimmed.len()
                    );
                }
                format!("error \u{b7} {}\u{2026}", &trimmed[..end])
            } else {
                format!("error \u{b7} {trimmed}")
            }
        }
    }
}

pub(crate) fn completion_header_summary(
    req: &ToolRequestType,
    result: &ToolExecutionResult,
) -> String {
    match result {
        ToolExecutionResult::AskUserQuestion { answers } => format!("{} answered", answers.len()),
        ToolExecutionResult::ModifyFile {
            lines_added,
            lines_removed,
        } => format!("+{lines_added} -{lines_removed}"),
        ToolExecutionResult::RunCommand {
            exit_code,
            stdout,
            stderr,
        } => {
            let mut parts = Vec::with_capacity(3);
            parts.push(format!("exit {exit_code}"));
            let stdout_lines = count_summary_lines(stdout);
            let stderr_lines = count_summary_lines(stderr);
            if stdout_lines > 0 {
                parts.push(format!("out {stdout_lines}L"));
            }
            if stderr_lines > 0 {
                parts.push(format!("err {stderr_lines}L"));
            }
            // Suppress request-side info — the request's command is already in
            // the header detail. Keep this concise.
            let _ = req;
            parts.join(" \u{b7} ")
        }
        ToolExecutionResult::ReadFiles { files } => {
            let total_bytes: Option<u64> = files.iter().map(|f| f.bytes).sum();
            match total_bytes {
                Some(bytes) if files.len() == 1 => format_bytes(bytes),
                Some(bytes) => format!("{} files \u{b7} {}", files.len(), format_bytes(bytes)),
                None => format!(
                    "{} {}",
                    files.len(),
                    if files.len() == 1 { "file" } else { "files" }
                ),
            }
        }
        ToolExecutionResult::SearchTypes { types } => {
            if types.is_empty() {
                "no matches".to_owned()
            } else {
                format!(
                    "{} matching {}",
                    types.len(),
                    if types.len() == 1 { "type" } else { "types" }
                )
            }
        }
        ToolExecutionResult::GetTypeDocs { documentation } => {
            let lines = count_summary_lines(documentation);
            if lines == 0 {
                "no documentation".to_owned()
            } else {
                format!("documentation \u{b7} {lines}L")
            }
        }
        // The send tool's result is a bare ack, so the header carries the whole
        // outcome: the message reached the agent.
        ToolExecutionResult::TydeSendAgentMessage => "delivered".to_owned(),
        ToolExecutionResult::TydeAwaitAgents {
            ready,
            still_thinking,
        } => {
            let mut parts = Vec::with_capacity(2);
            if !ready.is_empty() {
                parts.push(format!("{} ready", ready.len()));
            }
            if !still_thinking.is_empty() {
                parts.push(format!("{} still thinking", still_thinking.len()));
            }
            parts.join(" \u{b7} ")
        }
        ToolExecutionResult::GenerateImage { image_count, .. } => {
            format!(
                "{image_count} image{}",
                if *image_count == 1 { "" } else { "s" }
            )
        }
        ToolExecutionResult::WebSearch => "search complete".to_owned(),
        ToolExecutionResult::ViewImage { .. } => "image viewed".to_owned(),
        ToolExecutionResult::Sleep => "wait complete".to_owned(),
        ToolExecutionResult::ExitPlanMode { .. } => String::new(),
        ToolExecutionResult::NativeContent { .. } => String::new(),
        ToolExecutionResult::Other { .. } => String::new(),
    }
}

// ── Shared helpers ──────────────────────────────────────────────────────

pub(crate) fn short_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 2 {
        path.to_owned()
    } else {
        format!("\u{2026}/{}", parts[parts.len() - 2..].join("/"))
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// Line count for completion summaries. Empty/whitespace-only strings count
/// as 0 lines — matches legacy `countSummaryLines`.
pub(crate) fn count_summary_lines(text: &str) -> usize {
    if text.trim().is_empty() {
        0
    } else {
        text.split('\n').count()
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod live_card_wasm_tests {
    use super::*;
    use crate::components::tool_card::test_utils::*;
    use crate::state::{ActiveProjectRef, AgentInfo, AppState, StreamingState};
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentActivitySummary, AgentActivitySummaryState, AgentControlAgentRef,
        AgentControlProgress, AgentControlProgressKind, AgentId, AgentOrigin, BackendKind,
        FileInfo, ProjectId, StreamPath, TeamMemberId, ToolExecutionCompletedData,
        ToolExecutionMode, ToolProgressData, ToolRequest, WorkflowAgentState, WorkflowAgentStatus,
    };
    use serde_json::json;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn chat_agent_ref() -> ActiveAgentRef {
        ActiveAgentRef {
            host_id: "host-1".to_owned(),
            agent_id: AgentId("agent-1".to_owned()),
        }
    }

    /// Mount a card the way the app does: progress lives in
    /// `AppState::tool_progress`, never on the entry, and the chat's
    /// agent_ref is plumbed in explicitly. Returns the progress store so
    /// tests can update it after mount and assert the live re-render.
    fn mount_card(
        entry: ToolRequestEntry,
        progress: Option<ToolProgressData>,
    ) -> (HtmlElement, AppState) {
        let state = AppState::new();
        if let Some(progress) = progress {
            state.tool_progress.update(|map| {
                map.insert(
                    (
                        chat_agent_ref().agent_id,
                        ToolCallId(progress.tool_call_id.clone()),
                    ),
                    ArcRwSignal::new(progress),
                );
            });
        }
        let container = make_container();
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state);
            let agent_ref = Signal::derive(|| Some(chat_agent_ref()));
            view! { <ToolCardView agent_ref=agent_ref entry=entry /> }
        });
        handle.forget();
        (container, state)
    }

    fn completed_other_request(tool_call_id: &str, tool_name: &str) -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: tool_name.to_owned(),
            request: ToolRequest {
                tool_call_id: tool_call_id.to_owned(),
                tool_name: "probe_tool".to_owned(),
                tool_type: ToolRequestType::Other { args: json!({}) },
            },
            result: Some(succeeded_completion(
                tool_call_id,
                ToolExecutionResult::Other {
                    result: json!({"runId": "wf_123"}),
                },
            )),
        }
    }

    fn completed_read_request(
        tool_call_id: &str,
        file_paths: Vec<&str>,
        tool_result: ToolExecutionResult,
    ) -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "Read".to_owned(),
            request: ToolRequest {
                tool_call_id: tool_call_id.to_owned(),
                tool_name: "read_files".to_owned(),
                tool_type: ToolRequestType::ReadFiles {
                    file_paths: file_paths.into_iter().map(str::to_owned).collect(),
                },
            },
            result: Some(succeeded_completion(tool_call_id, tool_result)),
        }
    }

    fn selector_text(container: &HtmlElement, selector: &str) -> String {
        container
            .query_selector(selector)
            .expect("query selector")
            .unwrap_or_else(|| panic!("missing selector {selector}"))
            .text_content()
            .unwrap_or_default()
    }

    fn completion_summary(container: &HtmlElement) -> String {
        container
            .query_selector(".tool-completion-summary")
            .expect("query completion summary")
            .and_then(|element| element.text_content())
            .unwrap_or_default()
    }

    async fn assert_rendered_pixel(image: &web_sys::HtmlImageElement, expected: [u8; 4]) {
        wasm_bindgen_futures::JsFuture::from(image.decode())
            .await
            .expect("native image decodes in the mounted DOM");
        let canvas = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("canvas")
            .unwrap()
            .dyn_into::<web_sys::HtmlCanvasElement>()
            .unwrap();
        canvas.set_width(1);
        canvas.set_height(1);
        let context = canvas
            .get_context("2d")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::CanvasRenderingContext2d>()
            .unwrap();
        context
            .draw_image_with_html_image_element_and_dw_and_dh(image, 0.0, 0.0, 1.0, 1.0)
            .unwrap();
        assert_eq!(
            context.get_image_data(0.0, 0.0, 1.0, 1.0).unwrap().data().0,
            expected,
            "the displayed images retain their ordered pixels"
        );
    }

    #[wasm_bindgen_test]
    async fn viewed_image_is_visible_in_full_mode_and_opens_full_size() {
        let document = web_sys::window().unwrap().document().unwrap();
        let style = document.create_element("style").unwrap();
        style.set_text_content(Some(include_str!("../../../styles.css")));
        document.head().unwrap().append_child(&style).unwrap();
        let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='600'><rect width='1200' height='600' fill='red'/></svg>";
        let mut entry = completed_other_request("viewed-image", "view_image");
        entry.request.tool_type = ToolRequestType::ViewImage {
            path: "/tmp/remote-preview.png".to_owned(),
        };
        entry.result = Some(succeeded_completion(
            "viewed-image",
            ToolExecutionResult::ViewImage {
                image: Some(protocol::ImageData {
                    media_type: "image/svg+xml".to_owned(),
                    data: web_sys::window().unwrap().btoa(svg).unwrap(),
                }),
                preview_error: None,
            },
        ));
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;
        next_tick().await;
        let image = container
            .query_selector("img")
            .unwrap()
            .expect("Full mode must show the viewed image, not just its remote path")
            .dyn_into::<web_sys::HtmlImageElement>()
            .unwrap();
        assert!(
            image.src().starts_with("blob:"),
            "tool previews must not give hover hit-testing the embedded bytes"
        );
        wasm_bindgen_futures::JsFuture::from(image.decode())
            .await
            .expect("preview decodes");
        let rect = image.get_bounding_client_rect();
        assert!(
            rect.width() > 300.0 && rect.width() <= 800.0,
            "Full mode shows a readable preview within the card: {}",
            rect.width()
        );
        assert!(rect.height() > 0.0 && rect.height() <= 480.0);
        let button = container
            .query_selector("button[aria-label='Open image full size']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        button.click();
        next_tick().await;
        let viewer = document
            .query_selector("[role='dialog'][aria-label='Image viewer']")
            .unwrap()
            .expect("preview opens the image viewer");
        assert_eq!(
            viewer
                .query_selector("img")
                .unwrap()
                .unwrap()
                .get_attribute("src"),
            image.get_attribute("src")
        );
        viewer
            .query_selector("button[aria-label='Close image viewer']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            document
                .query_selector("[role='dialog'][aria-label='Image viewer']")
                .unwrap()
                .is_none()
        );
        state.tool_output_mode.set(ToolOutputMode::Compact);
        next_tick().await;
        next_tick().await;
        let details = container
            .query_selector("details")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlDetailsElement>()
            .unwrap();
        assert!(!details.open(), "Compact mode keeps the preview collapsed");
        let summary = container
            .query_selector("summary")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        summary.click();
        next_tick().await;
        assert!(details.open());
        let compact_image = container
            .query_selector("img")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlImageElement>()
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(compact_image.decode())
            .await
            .unwrap();
        assert!(
            compact_image.get_bounding_client_rect().height() > 0.0,
            "expanding a compact card reveals the image too"
        );
        compact_image
            .dispatch_event(&web_sys::Event::new("error").unwrap())
            .unwrap();
        next_tick().await;
        assert!(text(&container).contains("Preview could not be decoded"));
        container.remove();

        let native_text =
            "first line\n[Image #2: native annotation]\n{\"unchanged\":true}\nlast line";
        let failure_message = "Native call failed\nwith retained output";
        let failure_details = "Original failure detail";
        let images = [svg.to_owned(), svg.replace("fill='red'", "fill='blue'")]
            .into_iter()
            .map(|svg| protocol::ImageData {
                media_type: "image/svg+xml".to_owned(),
                data: web_sys::window().unwrap().btoa(&svg).unwrap(),
            })
            .collect::<Vec<_>>();
        let args = json!({
            "path": "/tmp/retained-invocation-context.png",
            "labels": ["first, label", "second, label"],
            "note": "line one\nline two",
        });
        for appearance in [
            crate::appearance::ChatAppearance::Current,
            crate::appearance::ChatAppearance::Ink,
        ] {
            for (request, failed) in [
                (
                    ToolRequestType::ViewImage {
                        path: "/tmp/native-preview.png".to_owned(),
                    },
                    false,
                ),
                (ToolRequestType::Other { args: args.clone() }, false),
                (ToolRequestType::Other { args: args.clone() }, true),
            ] {
                let expected_parameters = match &request {
                    ToolRequestType::Other { args } => Some(format!("{args:#}")),
                    _ => None,
                };
                for mode in [
                    ToolOutputMode::Full,
                    ToolOutputMode::Compact,
                    ToolOutputMode::Summary,
                ] {
                    let native_result = ToolExecutionResult::NativeContent {
                        text: native_text.to_owned(),
                        images: images.clone(),
                    };
                    let completion = ToolExecutionCompletedData {
                        tool_call_id: "native-content".to_owned(),
                        outcome: if failed {
                            ToolExecutionOutcome::Failed {
                                message: failure_message.to_owned(),
                                details: Some(failure_details.to_owned()),
                                normalization_failure: None,
                                result: Some(native_result),
                            }
                        } else {
                            ToolExecutionOutcome::Succeeded {
                                result: native_result,
                            }
                        },
                    };
                    let entry = ArcRwSignal::new(ToolRequestEntry {
                        presentation: Default::default(),
                        tool_name: "catalog_preview".to_owned(),
                        request: ToolRequest {
                            tool_call_id: "native-content".to_owned(),
                            tool_name: "catalog_preview".to_owned(),
                            tool_type: request.clone(),
                        },
                        result: None,
                    });
                    let state = AppState::new();
                    state.chat_appearance.set(appearance);
                    state.tool_output_mode.set(mode);
                    let container = make_container();
                    let mount_state = state.clone();
                    let mounted_entry = entry.clone();
                    let handle = mount_to(container.clone(), move || {
                        provide_context(mount_state);
                        let agent_ref = Signal::derive(|| Some(chat_agent_ref()));
                        view! { <StreamingToolCardView agent_ref=agent_ref entry=mounted_entry /> }
                    });
                    next_tick().await;
                    next_tick().await;
                    let pending = container
                        .query_selector("details")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<web_sys::HtmlDetailsElement>()
                        .unwrap();
                    if !pending.open() {
                        let toggled = js_sys::Function::new_with_args(
                        "details",
                        "return new Promise(resolve => details.addEventListener('toggle', resolve, {once: true}));",
                    ).call1(&wasm_bindgen::JsValue::NULL, &pending).unwrap();
                        pending
                            .query_selector("summary")
                            .unwrap()
                            .unwrap()
                            .dyn_into::<HtmlElement>()
                            .unwrap()
                            .click();
                        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(toggled))
                            .await
                            .unwrap();
                        next_tick().await;
                    }
                    assert!(
                        pending.open(),
                        "the pending disclosure is explicitly open before completion"
                    );
                    let assert_parameters = |pending: bool| {
                        let parameters = container.query_selector(".tool-raw-args").unwrap();
                        // Explicit Ink expansion reveals pending invocation output
                        // in Summary; native completion keeps its own Summary body.
                        let show_parameters = mode != ToolOutputMode::Summary
                            || (pending && appearance == crate::appearance::ChatAppearance::Ink);
                        match expected_parameters.as_ref().filter(|_| show_parameters) {
                            Some(expected) => {
                                let parameters =
                                    parameters.expect("invocation parameters remain visible");
                                assert_eq!(
                                    parameters.text_content().as_deref(),
                                    Some(expected.as_str())
                                );
                                assert!(parameters.get_bounding_client_rect().height() > 0.0);
                            }
                            None => assert!(
                                parameters.is_none(),
                                "no invocation parameters for appearance={appearance:?} mode={mode:?} pending={pending}"
                            ),
                        }
                    };
                    assert_eq!(tool_header_status(&container), "Running…");
                    assert_parameters(true);
                    entry.update(|entry| entry.result = Some(completion));
                    next_tick().await;
                    next_tick().await;
                    assert_eq!(
                        tool_header_status(&container),
                        if failed { "Failed" } else { "Done" }
                    );
                    assert_eq!(count(&container, ".tool-typed-mismatch"), 0);
                    let disclosure = container
                        .query_selector("details")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<web_sys::HtmlDetailsElement>()
                        .unwrap();
                    if appearance == crate::appearance::ChatAppearance::Current {
                        assert_eq!(disclosure.open(), mode == ToolOutputMode::Full);
                    } else {
                        assert!(disclosure.open(), "Ink retains the opened pending card");
                    }
                    if !disclosure.open() {
                        disclosure
                            .query_selector("summary")
                            .unwrap()
                            .unwrap()
                            .dyn_into::<HtmlElement>()
                            .unwrap()
                            .click();
                        next_tick().await;
                    }
                    assert!(disclosure.open());
                    assert_parameters(false);
                    let output = container
                        .query_selector(".tool-native-content")
                        .unwrap()
                        .expect("typed native output is not discarded by request dispatch");
                    assert_eq!(
                        output.text_content().unwrap(),
                        if failed {
                            format!("{failure_message}{failure_details}{native_text}")
                        } else {
                            native_text.to_owned()
                        }
                    );
                    let blocks = output.query_selector_all("pre").unwrap();
                    assert_eq!(blocks.length(), if failed { 3 } else { 1 });
                    let text_block = blocks
                        .item(blocks.length() - 1)
                        .unwrap()
                        .dyn_into::<web_sys::Element>()
                        .unwrap();
                    assert_eq!(text_block.text_content().unwrap(), native_text);
                    assert!(text_block.get_bounding_client_rect().height() > 0.0);
                    let previews = output.query_selector_all("img").unwrap();
                    assert_eq!(previews.length(), 2);
                    for (index, expected) in
                        [[255, 0, 0, 255], [0, 0, 255, 255]].into_iter().enumerate()
                    {
                        let image = previews
                            .item(index as u32)
                            .unwrap()
                            .dyn_into::<web_sys::HtmlImageElement>()
                            .unwrap();
                        assert_rendered_pixel(&image, expected).await;
                        let rect = image.get_bounding_client_rect();
                        assert!(rect.width() > 0.0 && rect.width() <= 200.0);
                        assert!(rect.height() > 0.0 && rect.height() <= 200.0);
                        assert!(text_block.get_bounding_client_rect().bottom() <= rect.top());
                    }
                    let buttons = output
                        .query_selector_all("button[aria-label='Open image full size']")
                        .unwrap();
                    buttons
                        .item(1)
                        .unwrap()
                        .dyn_into::<HtmlElement>()
                        .unwrap()
                        .click();
                    next_tick().await;
                    let viewer = document
                        .query_selector("[role='dialog'][aria-label='Image viewer']")
                        .unwrap()
                        .unwrap();
                    let image = viewer
                        .query_selector("img")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<web_sys::HtmlImageElement>()
                        .unwrap();
                    assert_rendered_pixel(&image, [0, 0, 255, 255]).await;
                    viewer
                        .query_selector("button[aria-label='Previous image']")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<HtmlElement>()
                        .unwrap()
                        .click();
                    next_tick().await;
                    let image = viewer
                        .query_selector("img")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<web_sys::HtmlImageElement>()
                        .unwrap();
                    assert_rendered_pixel(&image, [255, 0, 0, 255]).await;
                    viewer
                        .query_selector("button[aria-label='Close image viewer']")
                        .unwrap()
                        .unwrap()
                        .dyn_into::<HtmlElement>()
                        .unwrap()
                        .click();
                    next_tick().await;
                    assert!(
                        document
                            .query_selector("[role='dialog'][aria-label='Image viewer']")
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(
                        tool_header_status(&container),
                        if failed { "Failed" } else { "Done" }
                    );
                    drop(handle);
                    container.remove();
                }
            }
        }
        style.remove();
    }

    #[wasm_bindgen_test]
    async fn measured_live_kiro_read_card_shows_exact_file_and_bytes() {
        let path = "/workspace/acp-read-20260730T180905Z-24232.txt";
        let entry = completed_read_request(
            "T1",
            vec![path],
            ToolExecutionResult::ReadFiles {
                files: vec![FileInfo {
                    path: path.to_owned(),
                    bytes: Some(70),
                }],
            },
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert_eq!(completion_summary(&container), "70B");
        assert_eq!(count(&container, ".tool-result-file"), 1);
        assert_eq!(selector_text(&container, ".tool-result-file-size"), "70B");
        let body = text(&container);
        assert!(body.contains("acp-read-20260730T180905Z-24232.txt"));
        assert!(!body.contains("0 files"));
    }

    #[wasm_bindgen_test]
    async fn mismatched_kiro_read_card_keeps_all_paths_without_sizes() {
        let entry = completed_read_request(
            "T2",
            vec!["/workspace/a.txt", "/workspace/b.txt"],
            ToolExecutionResult::Other {
                result: json!({ "items": [{ "Text": "only one output" }] }),
            },
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert_eq!(count(&container, ".tool-read-file-row"), 2);
        assert_eq!(count(&container, ".tool-result-file"), 0);
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
        assert_eq!(completion_summary(&container), "");
        assert_eq!(count(&container, ".tool-typed-mismatch"), 0);
        let body = text(&container);
        assert!(body.contains("a.txt") && body.contains("b.txt"));
    }

    #[wasm_bindgen_test]
    async fn missing_kiro_read_text_keeps_path_without_false_zero() {
        let entry = completed_read_request(
            "T3",
            vec!["/workspace/missing-text.txt"],
            ToolExecutionResult::Other {
                result: json!({ "items": [] }),
            },
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert!(text(&container).contains("missing-text.txt"));
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
        assert_eq!(completion_summary(&container), "");
    }

    #[wasm_bindgen_test]
    async fn retained_read_without_file_size_is_not_an_empty_file() {
        let result = serde_json::from_value(serde_json::json!({
            "kind": "ReadFiles", "files": [{"path":"/workspace/deleted-history.txt","bytes":null}]
        }))
        .expect("decode the server's explicit unavailable read size");
        let entry = completed_read_request(
            "history-read",
            vec!["/workspace/deleted-history.txt"],
            result,
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;
        assert_eq!(tool_header_status(&container), "Done");
        assert!(text(&container).contains("deleted-history.txt"));
        // Retained native reads explicitly carry bytes:null, not a failed read
        // or a measured zero. Keep the successful file visible without a warning.
        assert_eq!(completion_summary(&container), "1 file");
        assert_eq!(count(&container, ".tool-result-file"), 1);
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
        assert_eq!(count(&container, ".tool-result-file-sep"), 0);
        assert_eq!(
            selector_text(&container, ".tool-result-file"),
            "\u{1f4c4}\u{2026}/workspace/deleted-history.txt"
        );
        assert!(!text(&container).contains("Size unavailable"));
        assert!(!text(&container).contains("0B"));

        for (bytes, expected_summary, expected_sizes) in [
            ([None, None], "2 files", [None, None]),
            ([None, Some(1024)], "2 files", [None, Some("1.0KB")]),
            (
                [Some(2048), Some(1024)],
                "2 files \u{b7} 3.0KB",
                [Some("2.0KB"), Some("1.0KB")],
            ),
        ] {
            let paths = ["/workspace/deleted-history.txt", "/workspace/measured.txt"];
            let entry = completed_read_request(
                "history-read-pair",
                paths.to_vec(),
                ToolExecutionResult::ReadFiles {
                    files: paths
                        .iter()
                        .zip(bytes)
                        .map(|(path, bytes)| FileInfo {
                            path: (*path).to_owned(),
                            bytes,
                        })
                        .collect(),
                },
            );
            let (container, state) = mount_card(entry, None);
            state.tool_output_mode.set(ToolOutputMode::Full);
            next_tick().await;

            assert_eq!(tool_header_status(&container), "Done");
            assert_eq!(completion_summary(&container), expected_summary);
            let body = text(&container);
            assert!(body.contains("deleted-history.txt") && body.contains("measured.txt"));
            assert!(!body.contains("Size unavailable"));
            assert!(!body.contains("0B"));
            let rows = container.query_selector_all(".tool-result-file").unwrap();
            assert_eq!(rows.length(), 2);
            for (i, (name, size)) in ["deleted-history.txt", "measured.txt"]
                .into_iter()
                .zip(expected_sizes)
                .enumerate()
            {
                let path_row = format!("\u{1f4c4}\u{2026}/workspace/{name}");
                let expected = match size {
                    Some(size) => format!("{path_row}\u{b7}{size}"),
                    None => path_row,
                };
                assert_eq!(
                    rows.get(i as u32).unwrap().text_content().unwrap(),
                    expected
                );
            }
        }
    }

    #[wasm_bindgen_test]
    async fn measured_empty_kiro_read_card_shows_one_legitimate_zero() {
        let entry = completed_read_request(
            "T4",
            vec!["/workspace/empty.txt"],
            ToolExecutionResult::ReadFiles {
                files: vec![FileInfo {
                    path: "/workspace/empty.txt".to_owned(),
                    bytes: Some(0),
                }],
            },
        );
        let (container, _state) = mount_card(entry, None);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert_eq!(completion_summary(&container), "0B");
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
    }

    #[wasm_bindgen_test]
    async fn native_kiro_replay_card_keeps_path_without_fabricated_bytes() {
        let entry = completed_read_request(
            "T5",
            vec!["/workspace/native-replay.txt"],
            ToolExecutionResult::Other { result: json!({}) },
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert!(text(&container).contains("native-replay.txt"));
        assert_eq!(count(&container, ".tool-read-file-row"), 1);
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
        assert_eq!(completion_summary(&container), "");
    }

    #[wasm_bindgen_test]
    async fn claude_multi_path_replay_card_keeps_paths_without_replicated_sizes() {
        let entry = completed_read_request(
            "T6",
            vec!["/workspace/claude-a.txt", "/workspace/claude-b.txt"],
            ToolExecutionResult::Other {
                result: json!("one undifferentiated result"),
            },
        );
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Done");
        assert_eq!(count(&container, ".tool-read-file-row"), 2);
        assert_eq!(count(&container, ".tool-result-file-size"), 0);
        assert_eq!(completion_summary(&container), "");
        let body = text(&container);
        assert!(body.contains("claude-a.txt") && body.contains("claude-b.txt"));
    }

    /// A running `RunCommand` card, which is what the disclosure default is
    /// most visible on: its body while running only re-prints the command the
    /// header already shows.
    fn running_command_entry() -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "Bash".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_run".to_owned(),
                tool_name: "run_command".to_owned(),
                tool_type: ToolRequestType::RunCommand {
                    command: "./dev.sh check".to_owned(),
                    working_directory: "/tmp".to_owned(),
                },
            },
            result: None,
        }
    }

    fn card_details(container: &HtmlElement) -> web_sys::HtmlDetailsElement {
        container
            .query_selector("details.tool-card")
            .expect("query card")
            .expect("tool card present")
            .dyn_into::<web_sys::HtmlDetailsElement>()
            .expect("details element")
    }

    /// Drive the disclosure the way a click does: set `open` and let the
    /// `toggle` handler record it as the user's own choice.
    fn set_card_open(container: &HtmlElement, open: bool) {
        let details = card_details(container);
        details.set_open(open);
        details
            .dispatch_event(&web_sys::Event::new("toggle").expect("toggle event"))
            .expect("dispatch toggle");
    }

    /// The output mode owns the disclosure default: `Compact` is a header line
    /// until asked otherwise, `Full` is open. Running is not an input — a card
    /// that is still working looks the same as one that finished.
    #[wasm_bindgen_test]
    async fn output_mode_owns_the_disclosure_default() {
        let (container, state) = mount_card(running_command_entry(), None);
        next_tick().await;
        assert!(
            !card_details(&container).open(),
            "a running card in Compact stays at its header line"
        );

        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;
        assert!(
            card_details(&container).open(),
            "Full opens the same running card"
        );

        state.tool_output_mode.set(ToolOutputMode::Compact);
        next_tick().await;
        assert!(
            !card_details(&container).open(),
            "switching back to Compact collapses it again"
        );
        for appearance in [
            crate::appearance::ChatAppearance::Current,
            crate::appearance::ChatAppearance::Ink,
        ] {
            state.chat_appearance.set(appearance);
            set_card_open(&container, true);
            next_tick().await;
            assert!(card_details(&container).open());
            state.tool_output_mode.set(ToolOutputMode::Full);
            next_tick().await;
            state.tool_output_mode.set(ToolOutputMode::Compact);
            next_tick().await;
            assert_eq!(
                card_details(&container).open(),
                appearance == crate::appearance::ChatAppearance::Ink,
                "only Ink restores the explicit Compact choice after mode changes"
            );
        }
    }

    /// Regression lock: the disclosure used to be re-asserted from live
    /// progress, so a card the user opened (or collapsed) mid-run snapped back
    /// to the default on the next progress snapshot. Progress must not move it.
    #[wasm_bindgen_test]
    async fn progress_ticks_never_override_the_user_disclosure() {
        let entry = completed_other_request("toolu_wf", "Workflow");
        let (container, state) =
            mount_card(entry, Some(workflow_progress(WorkflowRunStatus::Running)));
        next_tick().await;

        set_card_open(&container, true);
        next_tick().await;
        assert!(card_details(&container).open(), "the user opened the card");

        let key = (chat_agent_ref().agent_id, ToolCallId("toolu_wf".to_owned()));
        let signal = state
            .tool_progress
            .with_untracked(|map| map.get(&key).cloned())
            .expect("progress signal");
        for _ in 0..3 {
            signal.set(workflow_progress(WorkflowRunStatus::Running));
            next_tick().await;
        }
        assert!(
            card_details(&container).open(),
            "progress snapshots leave the opened card open"
        );

        set_card_open(&container, false);
        next_tick().await;
        for _ in 0..3 {
            signal.set(workflow_progress(WorkflowRunStatus::Running));
            next_tick().await;
        }
        assert!(
            !card_details(&container).open(),
            "and a card the user collapsed mid-run stays collapsed"
        );

        // The run ending is still not a reason to reopen it.
        signal.set(workflow_progress(WorkflowRunStatus::Completed));
        next_tick().await;
        assert!(
            !card_details(&container).open(),
            "completion does not reopen it either"
        );
        assert_eq!(tool_header_status(&container), "Done");
    }

    /// Approval-gated cards are the exception, in every mode: collapsed, the
    /// question has no answer buttons and the plan has no approve button.
    #[wasm_bindgen_test]
    async fn approval_cards_open_regardless_of_mode() {
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_ask".to_owned(),
                tool_name: "ask_user_question".to_owned(),
                tool_type: ToolRequestType::AskUserQuestion {
                    mode: protocol::UserQuestionMode::Blocking,
                    questions: vec![protocol::AskUserQuestion {
                        id: None,
                        question: "Which language?".to_owned(),
                        header: Some("Lang".to_owned()),
                        answer_schema: None,
                        multi_select: false,
                        options: vec![protocol::AskUserQuestionOption {
                            label: "Rust".to_owned(),
                            description: Some("systems".to_owned()),
                        }],
                    }],
                },
            },
            result: None,
        };
        let (container, state) = mount_card(entry, None);
        for mode in [
            ToolOutputMode::Summary,
            ToolOutputMode::Compact,
            ToolOutputMode::Full,
        ] {
            state.tool_output_mode.set(mode);
            next_tick().await;
            assert!(
                card_details(&container).open(),
                "an unanswered question is reachable in {mode:?}"
            );
            assert!(
                text(&container).contains("Which language?"),
                "and its question renders in {mode:?}"
            );
            assert_eq!(
                tool_header_status(&container),
                "Awaiting answer",
                "an unanswered question waits on the user, not a running tool"
            );
        }
    }

    #[wasm_bindgen_test]
    async fn background_command_header_uses_actual_command_not_summary() {
        let tool_call_id = "tool-background";
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "Bash".to_owned(),
            request: ToolRequest {
                tool_call_id: tool_call_id.to_owned(),
                tool_name: "run_command".to_owned(),
                tool_type: ToolRequestType::RunCommand {
                    command: "sleep 60".to_owned(),
                    working_directory: "/tmp".to_owned(),
                },
            },
            result: None,
        };
        let progress = ToolProgressData {
            tool_call_id: tool_call_id.to_owned(),
            execution_mode: ToolExecutionMode::Background,
            cancellable: false,
            update: ToolProgressUpdate::Other {
                payload: json!({
                    "task_id": "task-background",
                    "description": "sleep 60",
                }),
            },
        };

        let (container, _state) = mount_card(entry, Some(progress));
        next_tick().await;

        let header = container
            .query_selector(".tool-card-detail")
            .expect("query header detail")
            .expect("background command detail")
            .text_content()
            .unwrap_or_default();
        assert_eq!(header, "sleep 60");
    }

    fn workflow_progress(status: WorkflowRunStatus) -> ToolProgressData {
        ToolProgressData {
            tool_call_id: "toolu_wf".to_owned(),
            execution_mode: ToolExecutionMode::Foreground,
            cancellable: false,
            update: ToolProgressUpdate::Workflow(workflow_state(status)),
        }
    }

    fn subagent_progress_data(tool_calls: u64, completed: bool) -> ToolProgressData {
        ToolProgressData {
            tool_call_id: "toolu_task".to_owned(),
            execution_mode: ToolExecutionMode::Background,
            cancellable: false,
            update: ToolProgressUpdate::SubAgent(SubAgentProgress {
                backend_kind: None,
                agent_id: AgentId("agent-sub".to_owned()),
                agent_name: "Explore".to_owned(),
                last_tool_name: Some("Read".to_owned()),
                tool_calls,
                completed,
                status: if completed {
                    protocol::SubAgentProgressStatus::Completed
                } else {
                    protocol::SubAgentProgressStatus::Running
                },
            }),
        }
    }

    fn agent_control_progress_data(progress_kind: AgentControlProgressKind) -> ToolProgressData {
        ToolProgressData {
            tool_call_id: "toolu_agent_control".to_owned(),
            execution_mode: ToolExecutionMode::Foreground,
            cancellable: false,
            update: ToolProgressUpdate::AgentControl(AgentControlProgress {
                progress_kind,
                agents: vec![AgentControlAgentRef {
                    agent_id: AgentId("agent-sub".to_owned()),
                    name: Some("Worker".to_owned()),
                }],
                status: protocol::AgentControlProgressStatus::Running,
            }),
        }
    }

    fn agent_info(id: &str, name: &str, started: bool) -> AgentInfo {
        AgentInfo {
            owner: None,
            tyde_permissions: Default::default(),
            host_id: "host-1".to_owned(),
            agent_id: AgentId(id.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::AgentControl,
            backend_kind: BackendKind::Codex,
            workspace_roots: vec!["/tmp/work".to_owned()],
            project_id: None,
            parent_agent_id: Some(chat_agent_ref().agent_id),
            team_member_id: None,
            session_id: None,
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 1,
            instance_stream: StreamPath(format!("/agents/{id}")),
            started,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: false,
        }
    }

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

    fn tool_header_status(container: &HtmlElement) -> String {
        container
            .query_selector(".tool-status-text")
            .expect("query status")
            .expect("status element")
            .text_content()
            .unwrap_or_default()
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

    fn seed_stats(state: &AppState, agent_id: &str, stats: protocol::AgentActivityStats) {
        // Child agents in these fixtures live on the parent chat's host.
        seed_stats_on_host(state, "host-1", agent_id, stats);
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

    fn workflow_state(status: WorkflowRunStatus) -> WorkflowRunState {
        WorkflowRunState {
            workflow_name: "wfprobe".to_owned(),
            description: None,
            script: None,
            status,
            summary: None,
            total_tokens: 13078,
            tool_uses: 0,
            duration_ms: 3000,
            agents: vec![WorkflowAgentState {
                index: 1,
                label: "probe-1".to_owned(),
                phase_title: Some("Probe".to_owned()),
                model: None,
                state: WorkflowAgentStatus::Running,
                tokens: 100,
                tool_calls: 0,
                duration_ms: 0,
                attempt: 1,
                prompt_preview: None,
                result_preview: None,
            }],
        }
    }

    #[wasm_bindgen_test]
    async fn completed_workflow_tool_with_running_run_shows_running_status() {
        let entry = completed_other_request("toolu_wf", "Workflow");
        let (container, state) =
            mount_card(entry, Some(workflow_progress(WorkflowRunStatus::Running)));
        next_tick().await;

        let body = text(&container);
        // The tool call itself succeeded, but the run is still going —
        // the user must see it as running, not done.
        assert!(
            body.contains("Running\u{2026}"),
            "status is running: {body}"
        );
        assert!(!body.contains("Done"), "no Done while run active: {body}");
        assert!(body.contains("probe-1"), "live agent row visible: {body}");
        assert!(
            body.contains("Open workflow"),
            "open-workflow link present: {body}"
        );

        // A later snapshot in the store must re-render the mounted card
        // in place — this is the post-turn update path.
        let key = (chat_agent_ref().agent_id, ToolCallId("toolu_wf".to_owned()));
        let signal = state
            .tool_progress
            .with_untracked(|map| map.get(&key).cloned())
            .expect("progress signal");
        signal.set(workflow_progress(WorkflowRunStatus::Completed));
        next_tick().await;

        let body = text(&container);
        assert!(body.contains("Done"), "card flips to Done live: {body}");
        assert!(body.contains("Completed"), "header updates live: {body}");
    }

    #[wasm_bindgen_test]
    async fn completed_workflow_run_shows_done_status() {
        let entry = completed_other_request("toolu_wf", "Workflow");
        let (container, _state) =
            mount_card(entry, Some(workflow_progress(WorkflowRunStatus::Completed)));
        next_tick().await;

        let body = text(&container);
        assert!(body.contains("Done"), "completed run shows Done: {body}");
    }

    /// The Task card is a receipt while its sub-agent runs: it names the
    /// agent, keeps the open action, and defers live detail (last tool,
    /// tool-call count) to the In-flight tray — that half of the old
    /// `task_card_shows_live_subagent_status_and_open_link` contract is
    /// asserted in `inflight_tray::subagent_row_shows_last_tool_and_count`.
    /// Completion stays on the card (`finished_subagent_line_shows_completion`):
    /// the final outcome is the one fact a live surface cannot keep.
    #[wasm_bindgen_test]
    async fn task_card_defers_live_subagent_detail_to_the_tray() {
        let mut entry = completed_other_request("toolu_task", "Task");
        entry.result = None; // Task tool is still pending while agent runs.
        let (container, _state) = mount_card(entry, Some(subagent_progress_data(12, false)));
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("Explore running"),
            "the running sub-agent is named: {body}"
        );
        assert!(
            body.contains("In-flight tray"),
            "the card points at the tray for live status: {body}"
        );
        assert!(body.contains("Open agent"), "open-agent link: {body}");
        assert!(
            !body.contains("last tool") && !body.contains("12 tool calls"),
            "live detail renders in the tray, not the card: {body}"
        );
    }

    #[wasm_bindgen_test]
    async fn native_task_card_retries_after_registry_reconnect() {
        let mut entry = completed_other_request("toolu_task", "Task");
        entry.result = None;
        let (container, state) = mount_card(entry, Some(subagent_progress_data(2, false)));
        next_tick().await;

        let link = container
            .query_selector(".tool-live-subagent .tool-live-link")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        link.click();
        next_tick().await;
        assert_eq!(count(&container, ".tool-agent-open-feedback"), 1);

        let mut parent = agent_info("agent-1", "Parent", true);
        parent.parent_agent_id = None;
        let mut replacement = agent_info("native-replacement", "Explore", true);
        replacement.host_id = "native-host".to_owned();
        state.agents.set(vec![parent, replacement]);
        next_tick().await;

        assert_eq!(count(&container, ".tool-agent-open-feedback"), 0);
        link.click();
        next_tick().await;
        let opened = state
            .active_agent
            .get_untracked()
            .expect("native replacement opens");
        assert_eq!(opened.agent_id, AgentId("native-replacement".to_owned()));
        assert_eq!(opened.host_id, "native-host");
    }

    #[wasm_bindgen_test]
    async fn finished_subagent_line_shows_completion() {
        let entry = completed_other_request("toolu_task", "Task");
        let (container, _state) = mount_card(entry, Some(subagent_progress_data(30, true)));
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("Explore finished"),
            "finished line visible: {body}"
        );
        assert!(body.contains("Done"), "tool status is Done: {body}");
    }

    /// The spawn/await cards are receipts, not live monitors: the referenced
    /// agent renders as an open-agent action under its live AppState name,
    /// and once the tool result lands the card is Done even while the child
    /// keeps working. Liveness — status, previews, summaries, stats — renders
    /// exactly once, in the In-flight tray. The behavior this replaces
    /// (`agent_control_spawn_card_tracks_live_agent_state`) rendered
    /// identical live rows in both the spawn and await cards by
    /// construction; its live-state contract now lives in the tray tests
    /// (`inflight_tray::running_child_shows_streaming_preview_then_idles`,
    /// `unknown_spawned_agent_renders_starting_row`).
    #[wasm_bindgen_test]
    async fn agent_control_card_is_a_receipt_with_open_action() {
        let entry = completed_other_request("toolu_agent_control", "tyde_spawn_agent");
        let (container, state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Spawn)),
        );
        let agent_id = AgentId("agent-sub".to_owned());
        state.agents.update(|agents| {
            agents.push(agent_info("agent-sub", "Worker Real", true));
        });
        state.agent_turn_active.update(|map| {
            map.insert(agent_id.clone(), true);
        });
        state.streaming_text.update(|map| {
            map.insert(
                agent_id.clone(),
                streaming_state("Implementing live tool cards"),
            );
        });
        next_tick().await;

        let body = text(&container);
        assert!(body.contains("Worker Real"), "AppState name wins: {body}");
        assert_eq!(
            tool_header_status(&container),
            "Done",
            "a completed spawn is Done even while the child runs — liveness belongs to the tray"
        );
        assert!(
            !body.contains("Implementing live tool cards"),
            "no streaming preview in the receipt: {body}"
        );
        assert_eq!(
            count(&container, ".tool-live-agent-status"),
            0,
            "no live status badge in the receipt"
        );

        let link = container
            .query_selector(".tool-live-agent-receipt-link")
            .expect("query receipt link")
            .expect("receipt names the agent as an open action")
            .dyn_into::<HtmlElement>()
            .expect("receipt link is an HTML element");
        link.click();
        next_tick().await;
        let opened = state
            .active_agent
            .get_untracked()
            .expect("clicking the receipt opens the child agent");
        assert_eq!(opened.agent_id, agent_id);
        assert_eq!(opened.host_id, "host-1");
    }

    #[wasm_bindgen_test]
    async fn projectless_child_receipt_uses_parent_project() {
        let entry = completed_other_request("toolu_agent_control", "tyde_await_agents");
        let (container, state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Await)),
        );
        let project_id = ProjectId("parent-project".to_owned());
        state.active_project.set(Some(ActiveProjectRef {
            host_id: "host-1".to_owned(),
            project_id: project_id.clone(),
        }));
        let mut parent = agent_info("agent-1", "Parent", true);
        parent.parent_agent_id = None;
        parent.project_id = Some(project_id.clone());
        let child = agent_info("agent-sub", "Worker", true);
        assert_eq!(
            child.project_id, None,
            "fixture is the legacy projectless child"
        );
        state.agents.set(vec![parent, child]);
        next_tick().await;

        container
            .query_selector(".tool-live-agent-receipt-link")
            .expect("query receipt link")
            .expect("receipt link")
            .dyn_into::<HtmlElement>()
            .expect("HTML button")
            .click();
        next_tick().await;

        assert_eq!(
            state.active_project.get_untracked(),
            Some(ActiveProjectRef {
                host_id: "host-1".to_owned(),
                project_id,
            }),
            "missing child metadata must not switch the transcript to Home"
        );
        assert_eq!(
            state
                .active_agent
                .get_untracked()
                .map(|agent| agent.agent_id),
            Some(AgentId("agent-sub".to_owned())),
            "the receipt opens the projectless legacy child"
        );
    }

    /// The receipt is a vertical list: one row per referenced agent, each
    /// carrying the agent's live name and its own "Open agent" action. This
    /// replaces the inline chip run whose auto-margin buttons scattered
    /// across the full card width.
    #[wasm_bindgen_test]
    async fn receipt_lists_each_agent_on_its_own_row() {
        let entry = completed_other_request("toolu_agent_control", "tyde_await_agents");
        let progress = ToolProgressData {
            tool_call_id: "toolu_agent_control".to_owned(),
            execution_mode: ToolExecutionMode::Foreground,
            cancellable: false,
            update: ToolProgressUpdate::AgentControl(AgentControlProgress {
                progress_kind: AgentControlProgressKind::Await,
                agents: vec![
                    AgentControlAgentRef {
                        agent_id: AgentId("agent-a".to_owned()),
                        name: Some("Codex design".to_owned()),
                    },
                    AgentControlAgentRef {
                        agent_id: AgentId("agent-b".to_owned()),
                        name: Some("Claude design".to_owned()),
                    },
                ],
                status: protocol::AgentControlProgressStatus::Running,
            }),
        };
        let (container, _state) = mount_card(entry, Some(progress));
        next_tick().await;

        assert_eq!(
            count(&container, ".tool-live-agent-receipt-row"),
            2,
            "one receipt row per referenced agent"
        );
        assert_eq!(
            count(
                &container,
                ".tool-live-agent-receipt-row .tool-live-agent-receipt-link"
            ),
            2,
            "each row carries its own open action"
        );
        let body = text(&container);
        assert!(
            body.contains("Codex design") && body.contains("Claude design"),
            "every agent is named in the list: {body}"
        );
    }

    /// A native backend's wait card still exposes a working open action for
    /// the awaited child. The open contract is unchanged; the action is the
    /// row's "Open agent" button beside the agent's live name.
    #[wasm_bindgen_test]
    async fn native_codex_wait_card_opens_awaited_agent() {
        let entry = completed_other_request("native-wait", "wait");
        let progress = ToolProgressData {
            tool_call_id: "native-wait".to_owned(),
            execution_mode: ToolExecutionMode::Foreground,
            cancellable: false,
            update: ToolProgressUpdate::AgentControl(AgentControlProgress {
                progress_kind: AgentControlProgressKind::Await,
                agents: vec![AgentControlAgentRef {
                    agent_id: AgentId("native-child".to_owned()),
                    name: Some("/root/sleeper".to_owned()),
                }],
                status: protocol::AgentControlProgressStatus::Running,
            }),
        };
        let (container, state) = mount_card(entry, Some(progress));
        let mut child = agent_info("native-child", "Sleeper", true);
        child.origin = AgentOrigin::BackendNative;
        state.agents.update(|agents| agents.push(child));
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains("Sleeper"),
            "awaited native child named by its live name: {body}"
        );

        let link = container
            .query_selector(".tool-live-agent-receipt-link")
            .expect("query receipt link")
            .expect("receipt link is rendered")
            .dyn_into::<HtmlElement>()
            .expect("receipt link is an HTML element");
        link.click();
        next_tick().await;

        let opened = state
            .active_agent
            .get_untracked()
            .expect("clicking the rendered action opens the native child");
        assert_eq!(opened.agent_id, AgentId("native-child".to_owned()));
        assert_eq!(opened.host_id, "host-1");
    }

    #[wasm_bindgen_test]
    async fn reconnect_resolves_name_alias_across_hosts_and_clears_feedback() {
        let entry = completed_other_request("toolu_agent_control", "tyde_spawn_agent");
        let (container, state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Spawn)),
        );
        next_tick().await;

        let link = container
            .query_selector(".tool-live-agent-receipt-link")
            .expect("query receipt link")
            .expect("receipt link")
            .dyn_into::<HtmlElement>()
            .expect("HTML link");
        link.click();
        next_tick().await;
        assert_eq!(count(&container, ".tool-agent-open-feedback"), 1);
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='status']"),
            1,
            "an absent parent is announced as transient reconnect status"
        );
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='alert']"),
            0
        );

        let mut parent = agent_info("agent-1", "Parent", true);
        parent.host_id = "parent-live-host".to_owned();
        parent.parent_agent_id = None;
        state.agents.set(vec![parent.clone()]);
        next_tick().await;
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='alert']"),
            1,
            "a present parent with no matching child is announced as an error"
        );
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='status']"),
            0
        );
        assert!(
            text(&container).contains("no longer in the current registry"),
            "the alert identifies the not-found outcome"
        );

        let mut replacement = agent_info("replacement-id", "Worker", true);
        replacement.host_id = "child-live-host".to_owned();
        replacement.project_id = Some(ProjectId("child-project".to_owned()));
        state.agents.set(vec![parent, replacement]);
        next_tick().await;

        assert_eq!(
            count(&container, ".tool-agent-open-feedback"),
            0,
            "feedback clears as soon as the live registry resolves"
        );
        link.click();
        next_tick().await;
        let opened = state
            .active_agent
            .get_untracked()
            .expect("replacement opens");
        assert_eq!(opened.agent_id, AgentId("replacement-id".to_owned()));
        assert_eq!(opened.host_id, "child-live-host");
        let project = state
            .active_project
            .get_untracked()
            .expect("replacement project selected");
        assert_eq!(project.host_id, "child-live-host");
        assert_eq!(project.project_id, ProjectId("child-project".to_owned()));
    }

    #[wasm_bindgen_test]
    async fn churn_uses_captured_member_id_before_stale_name() {
        let entry = completed_other_request("toolu_agent_control", "tyde_spawn_agent");
        let (container, state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Spawn)),
        );
        let mut old = agent_info("agent-sub", "Worker", true);
        old.team_member_id = Some(TeamMemberId("member-1".to_owned()));
        state.agents.set(vec![old]);
        next_tick().await;

        let mut parent = agent_info("agent-1", "Parent", true);
        parent.parent_agent_id = None;
        let mut replacement = agent_info("replacement", "Renamed worker", true);
        replacement.host_id = "host-2".to_owned();
        replacement.team_member_id = Some(TeamMemberId("member-1".to_owned()));
        state.agents.set(vec![parent, replacement]);
        next_tick().await;

        assert!(
            text(&container).contains("Renamed worker"),
            "member identity survives both id churn and rename"
        );
        let link = container
            .query_selector(".tool-live-agent-receipt-link")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        link.click();
        next_tick().await;
        let opened = state
            .active_agent
            .get_untracked()
            .expect("replacement opens");
        assert_eq!(opened.agent_id, AgentId("replacement".to_owned()));
        assert_eq!(opened.host_id, "host-2");
    }

    #[wasm_bindgen_test]
    async fn ambiguous_click_alert_clears_when_registry_becomes_unique() {
        let entry = completed_other_request("toolu_agent_control", "tyde_spawn_agent");
        let (container, state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Spawn)),
        );
        let mut parent = agent_info("agent-1", "Parent", true);
        parent.parent_agent_id = None;
        let one = agent_info("replacement-one", "Worker", true);
        let mut two = agent_info("replacement-two", "Worker", true);
        two.host_id = "host-2".to_owned();
        state.agents.set(vec![parent, one, two]);
        next_tick().await;

        let link = container
            .query_selector(".tool-live-agent-receipt-link")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        link.click();
        next_tick().await;
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='alert']"),
            1
        );
        assert_eq!(
            count(&container, ".tool-agent-open-feedback[role='status']"),
            0
        );
        assert!(
            text(&container).contains("Multiple current agents match this card"),
            "the alert identifies the ambiguous outcome"
        );
        assert!(state.active_agent.get_untracked().is_none());

        state.agents.update(|agents| {
            agents.retain(|agent| agent.agent_id != AgentId("replacement-two".to_owned()));
        });
        next_tick().await;
        assert_eq!(count(&container, ".tool-agent-open-feedback"), 0);
        link.click();
        next_tick().await;
        assert_eq!(
            state
                .active_agent
                .get_untracked()
                .map(|agent| agent.agent_id),
            Some(AgentId("replacement-one".to_owned()))
        );
    }

    /// Neither card renders live per-agent detail, even when the server has
    /// all of it — summary, stats, output line, live status. Successor of
    /// `spawn_card_shows_no_summary_or_stats`, widened to the await card:
    /// the await card's summary/stats/output rendering moved to the tray
    /// (see `inflight_tray::summary_states_follow_server_enum` and the
    /// stats-line tests there), so on the cards the detail's *absence* is
    /// now the contract for both kinds.
    #[wasm_bindgen_test]
    async fn cards_render_no_live_agent_detail() {
        for (tool_name, kind) in [
            ("tyde_spawn_agent", AgentControlProgressKind::Spawn),
            ("tyde_await_agents", AgentControlProgressKind::Await),
        ] {
            let entry = completed_other_request("toolu_agent_control", tool_name);
            let (container, state) = mount_card(entry, Some(agent_control_progress_data(kind)));
            let mut info = agent_info("agent-sub", "Worker", true);
            info.activity_summary = AgentActivitySummaryState::Fresh {
                summary: AgentActivitySummary {
                    text: "Summary belongs to the tray".to_owned(),
                    generated_at_ms: js_sys::Date::now() as u64,
                    source_from_seq: Some(1),
                    source_through_seq: Some(9),
                },
            };
            state.agents.update(|agents| agents.push(info));
            seed_stats(
                &state,
                "agent-sub",
                activity_stats(
                    Some("output belongs to the tray"),
                    7,
                    token_usage(10, 0, 5, 0),
                ),
            );
            next_tick().await;

            let body = text(&container);
            assert!(
                !body.contains("Summary belongs to the tray"),
                "{tool_name} card must not render the summary: {body}"
            );
            assert!(
                !body.contains("output belongs to the tray"),
                "{tool_name} card must not render the output line: {body}"
            );
            assert!(
                !body.contains("7 tool calls"),
                "{tool_name} card must not render the stats line: {body}"
            );
            assert_eq!(
                count(&container, ".tool-live-agent-stats"),
                0,
                "{tool_name} card must not contain a stats line element"
            );
            assert_eq!(
                count(&container, ".tool-live-agent-summary"),
                0,
                "{tool_name} card must not contain a summary element"
            );
            assert!(
                body.contains("Worker"),
                "{tool_name} receipt still names the agent: {body}"
            );
        }
    }

    // ── Typed Tyde orchestration cards ──────────────────────────────────
    //
    // These exercise the whole `ToolCardView` shell, not just a renderer,
    // because the raw-JSON duplication they lock out was a property of the
    // shell: the agent-control card rendered and then *fell through* to the
    // generic body.

    fn typed_send_entry(message: &str, outcome: Option<ToolExecutionOutcome>) -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "tyde_send_agent_message".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_send".to_owned(),
                tool_name: "tyde_send_agent_message".to_owned(),
                tool_type: ToolRequestType::TydeSendAgentMessage {
                    agent_id: AgentId("agent-sub".to_owned()),
                    message: message.to_owned(),
                    interrupt: false,
                },
            },
            result: outcome.map(|outcome| ToolExecutionCompletedData {
                tool_call_id: "toolu_send".to_owned(),
                outcome,
            }),
        }
    }

    fn typed_await_entry() -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "tyde_await_agents".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_agent_control".to_owned(),
                tool_name: "tyde_await_agents".to_owned(),
                tool_type: ToolRequestType::TydeAwaitAgents {
                    agent_ids: vec![AgentId("agent-sub".to_owned())],
                },
            },
            result: Some(succeeded_completion(
                "toolu_agent_control",
                ToolExecutionResult::TydeAwaitAgents {
                    ready: vec![protocol::TydeAgentWaitStatus {
                        agent_id: AgentId("agent-sub".to_owned()),
                        status: protocol::AgentControlStatus::Idle,
                    }],
                    still_thinking: Vec::new(),
                },
            )),
        }
    }

    /// Force the card's disclosure open. Only `Full` opens a card by default
    /// (true of every tool bar the approval-gated ones), so `Summary` and
    /// `Compact` bodies have to be opened before asserting on their contents.
    fn open_card(container: &HtmlElement) {
        let details = container
            .query_selector("details.tool-card")
            .expect("query card")
            .expect("tool card present")
            .dyn_into::<web_sys::HtmlDetailsElement>()
            .expect("details element");
        details.set_open(true);
        details
            .dispatch_event(&web_sys::Event::new("toggle").expect("toggle event"))
            .expect("dispatch toggle");
    }

    /// Regression lock for the screenshot's defect B. The await card's receipt
    /// and verdict are the complete presentation: no raw JSON below them, in
    /// any output mode — Full included. (The open action moved from a per-row
    /// "Open agent" button onto the receipt's named link when the live rows
    /// moved to the In-flight tray; the reachability contract is unchanged.)
    #[wasm_bindgen_test]
    async fn await_card_renders_no_raw_json_in_any_mode() {
        for mode in [
            ToolOutputMode::Summary,
            ToolOutputMode::Compact,
            ToolOutputMode::Full,
        ] {
            let (container, state) = mount_card(
                typed_await_entry(),
                Some(agent_control_progress_data(AgentControlProgressKind::Await)),
            );
            state.tool_output_mode.set(mode);
            state.agents.update(|agents| {
                agents.push(agent_info("agent-sub", "Awaited Worker", true));
            });
            next_tick().await;
            open_card(&container);
            next_tick().await;

            assert_eq!(
                count(&container, "pre.tool-raw-args"),
                0,
                "await card shows no raw args in {mode:?}"
            );
            assert_eq!(
                count(&container, "pre.tool-raw-result"),
                0,
                "await card shows no raw result in {mode:?}"
            );

            let body = text(&container);
            assert!(
                !body.contains("Result JSON"),
                "no Result JSON panel in {mode:?}: {body}"
            );
            // The useful card survives, intact.
            assert!(
                body.contains("Awaited Worker"),
                "agent name still shown in {mode:?}: {body}"
            );
            assert_eq!(
                count(&container, ".tool-live-agent-receipt-link"),
                1,
                "open-agent action still reachable via the receipt link in {mode:?}"
            );
        }
    }

    /// Regression lock for the screenshot's defect A, through the full shell: the
    /// message renders as Markdown exactly once, the recipient is named by their
    /// human name in the header (so a collapsed card still answers "who was
    /// messaged"), and no JSON envelope appears.
    #[wasm_bindgen_test]
    async fn send_message_card_renders_markdown_and_names_recipient() {
        let (container, state) = mount_card(
            typed_send_entry(
                "## Fixing exact rerun behavior\n\n- check `mock.rs`\n- then rerun",
                Some(ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::TydeSendAgentMessage,
                }),
            ),
            None,
        );
        state.agents.update(|agents| {
            agents.push(agent_info("agent-sub", "Agent state bugs", true));
        });
        next_tick().await;

        let header = container
            .query_selector(".tool-card-detail")
            .expect("query header detail")
            .expect("send card names its recipient in the header")
            .text_content()
            .unwrap_or_default();
        assert_eq!(
            header, "Agent state bugs",
            "collapsed header names the recipient by their live human name"
        );

        open_card(&container);
        next_tick().await;

        assert_eq!(count(&container, "h2"), 1, "message renders as Markdown");
        assert_eq!(count(&container, "li"), 2, "bullets render as list items");
        assert_eq!(count(&container, "pre.tool-raw-args"), 0, "no raw args");
        assert_eq!(count(&container, "pre.tool-raw-result"), 0, "no raw result");

        let body = text(&container);
        assert_eq!(
            body.matches("Fixing exact rerun behavior").count(),
            1,
            "the message appears exactly once: {body}"
        );
        assert!(
            !body.contains("agent_id"),
            "no JSON keys in the default view: {body}"
        );
    }

    /// A failed orchestration call still renders its full error body — a pretty
    /// card must never hide a failure.
    #[wasm_bindgen_test]
    async fn send_message_failure_renders_error_body() {
        let (container, _state) = mount_card(
            typed_send_entry(
                "please pick this up",
                Some(ToolExecutionOutcome::Failed {
                    message: "unknown agent_id".to_owned(),
                    details: Some("agent-sub is not a direct child".to_owned()),
                    normalization_failure: None,
                    result: None,
                }),
            ),
            None,
        );
        next_tick().await;

        let body = text(&container);
        assert_eq!(tool_header_status(&container), "Failed");
        assert!(
            body.contains("agent-sub is not a direct child"),
            "the error detail stays visible: {body}"
        );
        assert!(
            !body.contains("please pick this up"),
            "a failed send renders the error, not the Markdown card: {body}"
        );
    }

    fn malformed_entry(
        message: &str,
        details: Option<&str>,
        normalization_failure: ToolExecutionNormalizationFailure,
    ) -> ToolRequestEntry {
        ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "mcp__tyde-agent-control__tyde_send_agent_message".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_send_3".to_owned(),
                tool_name: "probe_tool".to_owned(),
                tool_type: ToolRequestType::Other {
                    args: json!({
                        "tool": "mcp__tyde-agent-control__tyde_send_agent_message",
                        "arguments": { "agent_id": "", "message": "" },
                    }),
                },
            },
            result: Some(failed_completion(
                "toolu_send_3",
                message,
                details,
                Some(normalization_failure),
            )),
        }
    }

    #[wasm_bindgen_test]
    async fn failed_question_with_unicode_error_remains_readable() {
        let message = "é".repeat(100);
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "unicode-question-error".to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: ToolRequestType::AskUserQuestion {
                    mode: protocol::UserQuestionMode::Blocking,
                    questions: Vec::new(),
                },
            },
            result: Some(failed_completion(
                "unicode-question-error",
                &message,
                None,
                None,
            )),
        };
        let (container, state) = mount_card(entry, None);
        state.tool_output_mode.set(ToolOutputMode::Summary);
        next_tick().await;
        assert_eq!(tool_header_status(&container), "Failed");
        assert_eq!(
            completion_summary(&container),
            format!("error · {}…", "é".repeat(43))
        );
        assert!(text(&container).contains(&format!("Error: {}…", "é".repeat(78))));
        state.tool_output_mode.set(ToolOutputMode::Full);
        next_tick().await;
        assert!(
            text(&container).contains(&message),
            "full error remains readable"
        );
    }

    #[wasm_bindgen_test]
    async fn malformed_drift_forces_open_failed_accessible_shell() {
        for appearance in [
            crate::appearance::ChatAppearance::Current,
            crate::appearance::ChatAppearance::Ink,
        ] {
            let mut pending = malformed_entry(
                "canonical data could not be normalized",
                None,
                ToolExecutionNormalizationFailure::CanonicalRequest,
            );
            let failure = pending.result.take();
            let entry = ArcRwSignal::new(pending);
            let state = AppState::new();
            state.chat_appearance.set(appearance);
            state.tool_output_mode.set(ToolOutputMode::Summary);
            let container = make_container();
            let mounted_entry = entry.clone();
            let handle = mount_to(container.clone(), move || {
                provide_context(state);
                let agent_ref = Signal::derive(|| Some(chat_agent_ref()));
                view! { <StreamingToolCardView agent_ref=agent_ref entry=mounted_entry /> }
            });
            next_tick().await;
            set_card_open(&container, true);
            next_tick().await;
            set_card_open(&container, false);
            next_tick().await;
            assert!(
                !card_details(&container).open(),
                "user collapsed the running card"
            );
            entry.update(|entry| entry.result = failure);
            next_tick().await;

            let outer = container
                .query_selector("details.tool-card")
                .unwrap()
                .expect("outer tool disclosure")
                .dyn_into::<web_sys::HtmlDetailsElement>()
                .expect("details element");
            assert!(outer.open(), "malformed drift is visibly open");
            assert_eq!(tool_header_status(&container), "Failed");
            assert_eq!(
                outer.get_attribute("aria-label").as_deref(),
                Some("Tool failed: canonical data could not be normalized")
            );
            let alert = container
                .query_selector(".tool-typed-mismatch")
                .unwrap()
                .expect("normalization alert");
            assert_eq!(alert.get_attribute("role").as_deref(), Some("alert"));
            assert!(
                alert.get_bounding_client_rect().height() > 0.0,
                "the normalization diagnostic is visibly laid out"
            );

            let nested = container
                .query_selector("details.tool-malformed-payload")
                .unwrap()
                .expect("sanitized nested disclosure")
                .dyn_into::<web_sys::HtmlDetailsElement>()
                .expect("details element");
            assert!(!nested.open(), "only the sanitized payload stays closed");

            outer.set_open(false);
            outer
                .dispatch_event(&web_sys::Event::new("toggle").unwrap())
                .unwrap();
            next_tick().await;
            assert!(outer.open(), "malformed outer detail cannot be collapsed");
            drop(handle);
            container.remove();
        }
    }

    #[wasm_bindgen_test]
    async fn result_only_marker_fails_shell_without_request_diagnostic() {
        let mut entry = typed_send_entry(
            "message remains semantic",
            Some(ToolExecutionOutcome::Succeeded {
                result: ToolExecutionResult::TydeSendAgentMessage,
            }),
        );
        entry.result = Some(failed_completion(
            "toolu_send",
            "result normalization failed",
            None,
            Some(ToolExecutionNormalizationFailure::CanonicalResult),
        ));
        let (container, _state) = mount_card(entry, None);
        next_tick().await;

        let outer = container
            .query_selector("details.tool-card")
            .unwrap()
            .expect("tool shell")
            .dyn_into::<web_sys::HtmlDetailsElement>()
            .expect("details element");
        assert!(outer.open());
        assert_eq!(tool_header_status(&container), "Failed");
        assert!(text(&container).contains("result normalization failed"));
        assert_eq!(count(&container, ".tool-typed-mismatch[role='alert']"), 1);
        assert_eq!(count(&container, ".tool-malformed-payload"), 0);
    }

    #[wasm_bindgen_test]
    async fn combined_marker_keeps_request_diagnostic_and_combined_header() {
        let entry = malformed_entry(
            "request and result normalization failed",
            None,
            ToolExecutionNormalizationFailure::CanonicalRequestAndResult,
        );
        let (container, _state) = mount_card(entry, None);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Failed");
        assert!(text(&container).contains("request and result normalization failed"));
        assert_eq!(count(&container, ".tool-malformed-payload"), 1);
    }

    #[wasm_bindgen_test]
    async fn normalization_error_completion_keeps_sanitized_request() {
        let mut entry = malformed_entry(
            "worker launch failed",
            Some("request rejected before execution"),
            ToolExecutionNormalizationFailure::CanonicalRequest,
        );
        let ToolRequestType::Other { args } = &mut entry.request.tool_type else {
            unreachable!();
        };
        args["arguments"]["OPENAI_API_KEY"] = json!("sk-never-render");

        let (container, _state) = mount_card(entry, None);
        next_tick().await;

        assert_eq!(tool_header_status(&container), "Failed");
        let text = text(&container);
        assert!(text.contains("Sanitized raw request"));
        assert!(text.contains("OPENAI_API_KEY") && text.contains("[REDACTED]"));
        assert!(!text.contains("sk-never-render"));
    }

    #[wasm_bindgen_test]
    async fn matching_error_prose_without_marker_does_not_trigger_diagnostic() {
        let mut entry = completed_other_request("toolu_spawn_error", "tyde_spawn_agent");
        entry.result = Some(failed_completion(
            "toolu_spawn_error",
            "worker launch failed",
            Some("process exited before ready"),
            None,
        ));
        let (container, _state) = mount_card(entry, None);
        next_tick().await;

        assert_eq!(count(&container, ".tool-malformed-payload"), 0);
        assert_eq!(count(&container, ".tool-card-malformed"), 0);
        assert_eq!(tool_header_status(&container), "Failed");
        assert!(text(&container).contains("process exited before ready"));
    }

    /// The `tyde_spawn_agent` prompt must stay visible.
    ///
    /// Spawn is deliberately *not* typed in this change, so it still routes to
    /// the generic `Other` renderer and its prompt still shows exactly as it did
    /// before. This test is the guard against a future "simplification" that
    /// turns the orchestration rule into a blanket "agent-control cards hide
    /// raw" — which would silently delete the spawn prompt, the one place the
    /// task brief is visible at all.
    #[wasm_bindgen_test]
    async fn spawn_card_keeps_prompt_visible() {
        const PROMPT: &str = "Implement the typed orchestration cards and lock them with tests";
        let mut entry = completed_other_request("toolu_agent_control", "tyde_spawn_agent");
        entry.request.tool_type = ToolRequestType::Other {
            args: json!({ "prompt": PROMPT, "name": "Worker" }),
        };
        let (container, _state) = mount_card(
            entry,
            Some(agent_control_progress_data(AgentControlProgressKind::Spawn)),
        );
        next_tick().await;

        let body = text(&container);
        assert!(
            body.contains(PROMPT),
            "the spawn prompt must remain visible in the default view: {body}"
        );
        assert_eq!(
            count(&container, "pre.tool-raw-args"),
            1,
            "spawn still routes to the generic renderer, unchanged"
        );
    }

    // `await_stats_are_scoped_to_owning_host` moved with the stats line it
    // pinned: the host-scoping contract is asserted on the tray rows in
    // `inflight_tray::stats_are_scoped_to_owning_host`, and the card side —
    // that no stats render here at all, from any host — is pinned by
    // `cards_render_no_live_agent_detail` above.
}
