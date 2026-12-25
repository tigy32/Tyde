//! Interactive renderer for a typed `AskUserQuestion` tool call.
//!
//! Backends emit `AskUserQuestion` to ask the user one or more multiple-choice
//! questions (single- or multi-select), each with an optional free-text answer.
//! Rather than dumping the raw JSON, this card renders the questions as
//! selectable options plus a custom-text field and a Submit button.
//!
//! Submitting composes the chosen answers into a typed tool response
//! and sends it through the normal `SendMessage` path. Structured provider
//! answers retain question identity, option boundaries and notes.

use std::{collections::HashMap, sync::Arc};

use leptos::prelude::*;
use protocol::{
    AskUserQuestion, FrameKind, SendMessagePayload, SendMessageToolResponse, StreamPath,
    ToolExecutionResult, ToolRequestType,
};
use wasm_bindgen::{JsCast, closure::Closure};
use wasm_bindgen_futures::spawn_local;

use crate::send::{new_human_input, send_frame};
use crate::state::{ActiveAgentRef, AppState, ToolCallId, ToolOutputMode};

/// Pane-local layout information only. The server's pending requests decide
/// what can be answered; the viewport decides where to offer the form.
#[derive(Clone, Copy)]
pub(crate) struct QuestionViewport {
    root: NodeRef<leptos::html::Div>,
    visible: RwSignal<HashMap<(ActiveAgentRef, ToolCallId), usize>>,
}

impl QuestionViewport {
    pub(crate) fn new(root: NodeRef<leptos::html::Div>) -> Self {
        Self {
            root,
            visible: RwSignal::new(HashMap::new()),
        }
    }

    pub(crate) fn contains(self, agent: &ActiveAgentRef, call_id: &str) -> bool {
        self.visible
            .with(|visible| visible.contains_key(&(agent.clone(), ToolCallId(call_id.to_owned()))))
    }
}

pub(crate) struct InlineQuestion {
    pub card: NodeRef<leptos::html::Details>,
    pub agent_ref: Signal<Option<ActiveAgentRef>>,
    pub tool_call_id: ToolCallId,
}

pub(crate) fn observe_inline_question(question: InlineQuestion) {
    let Some(viewport) = use_context::<QuestionViewport>() else {
        return;
    };
    let pending = expect_context::<AppState>().pending_user_questions;
    let live_key = Memo::new(move |_| {
        let agent = question.agent_ref.get()?;
        let is_pending = pending.with(|requests| {
            requests.get(&agent.agent_id).is_some_and(|requests| {
                requests
                    .iter()
                    .any(|request| request.tool_call_id == question.tool_call_id.0)
            })
        });
        is_pending.then(|| (agent, question.tool_call_id.clone()))
    });
    let card = question.card;
    Effect::new(move |_| {
        let (Some(key), Some(root), Some(card)) = (live_key.get(), viewport.root.get(), card.get())
        else {
            return;
        };
        let root: web_sys::Element = root.unchecked_into();
        let card: web_sys::Element = card.unchecked_into();
        if !root.contains(Some(&card)) {
            return;
        }

        let visible = StoredValue::new(false);
        let report = move |in_view| {
            if visible.get_value() == in_view {
                return;
            }
            visible.set_value(in_view);
            let _ = viewport.visible.try_update(|questions| {
                if in_view {
                    *questions.entry(key.clone()).or_default() += 1;
                } else if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    questions.entry(key.clone())
                {
                    *entry.get_mut() -= 1;
                    if *entry.get() == 0 {
                        entry.remove();
                    }
                }
            });
        };
        let report_entry = report.clone();
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            if let Some(entry) = entries
                .get(entries.length().saturating_sub(1))
                .dyn_ref::<web_sys::IntersectionObserverEntry>()
            {
                report_entry(entry.is_intersecting());
            }
        });
        let options = web_sys::IntersectionObserverInit::new();
        options.set_root(Some(&root));
        let Ok(observer) = web_sys::IntersectionObserver::new_with_options(
            callback.as_ref().unchecked_ref(),
            &options,
        ) else {
            log::error!("Cannot observe question visibility in chat");
            return;
        };
        let bounds = root.get_bounding_client_rect();
        let rect = card.get_bounding_client_rect();
        report(rect.height() > 0.0 && rect.bottom() > bounds.top() && rect.top() < bounds.bottom());
        observer.observe(&card);
        let wiring = StoredValue::new_local((observer, callback));
        on_cleanup(move || {
            wiring.with_value(|(observer, _)| observer.disconnect());
            report(false);
        });
    });
}

/// Compose the chosen answers into the message sent back to the agent. One line
/// per answered question: `"{header}: {answers}"`, answers comma-joined.
fn format_answer(questions: &[AskUserQuestion], responses: &[(Vec<usize>, String)]) -> String {
    let mut lines = Vec::new();
    for (q, (selected, custom)) in questions.iter().zip(responses) {
        let mut parts: Vec<String> = selected
            .iter()
            .filter_map(|&idx| q.options.get(idx).map(|o| o.label.clone()))
            .collect();
        let custom = custom.trim();
        if !custom.is_empty() {
            parts.push(custom.to_owned());
        }
        if parts.is_empty() {
            continue;
        }
        let label = q
            .header
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| q.question.trim());
        lines.push(format!("{label}: {}", parts.join(", ")));
    }
    lines.join("\n")
}

pub(crate) fn render(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: &str,
    req: &ToolRequestType,
    result: Option<&ToolExecutionResult>,
    _mode: ToolOutputMode,
) -> AnyView {
    let ToolRequestType::AskUserQuestion { questions, .. } = req else {
        unreachable!("ask_user_question::render dispatched on non-AskUserQuestion request");
    };

    view! {
        <AskUserQuestionCard
            agent_ref=agent_ref
            tool_call_id=tool_call_id.to_owned()
            questions=questions.clone()
            answered=result.is_some()
            answers=match result {
                Some(ToolExecutionResult::AskUserQuestion { answers }) => answers.clone(),
                _ => Vec::new(),
            }
        />
    }
    .into_any()
}

#[derive(Clone, Copy)]
struct QuestionState {
    selected: RwSignal<Vec<usize>>,
    custom: RwSignal<String>,
    note: RwSignal<String>,
}

#[derive(Clone)]
struct AnswerSendStatus {
    submission: ArcRwSignal<Option<(String, protocol::HumanInputId)>>,
    delivered: ArcRwSignal<bool>,
    sending: ArcRwSignal<bool>,
    send_error: ArcRwSignal<Option<String>>,
}

fn structured_response(
    question: &AskUserQuestion,
    state: QuestionState,
) -> Result<protocol::UserQuestionAnswer, String> {
    let selected = state.selected.get();
    let labels = selected
        .iter()
        .map(|index| {
            question
                .options
                .get(*index)
                .map(|option| option.label.clone())
                .ok_or("Selected question option is unavailable".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let note = state.note.get();
    question.structured_answer(
        labels,
        state.custom.get(),
        (!note.is_empty()).then_some(note),
    )
}

fn target_is_fatal_tracked(state: &AppState, agent_ref: Signal<Option<ActiveAgentRef>>) -> bool {
    let Some(target) = agent_ref.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == target.host_id
                && agent.agent_id == target.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

#[component]
fn AskUserQuestionCard(
    agent_ref: Signal<Option<ActiveAgentRef>>,
    tool_call_id: String,
    questions: Vec<AskUserQuestion>,
    answered: bool,
    answers: Vec<protocol::UserQuestionAnswer>,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    let draft = state.user_question_draft(
        agent_ref.get_untracked().map(|target| target.agent_id),
        &tool_call_id,
        &questions,
        answered,
        &answers,
    );
    let questions = Arc::new(questions);
    let states: Arc<Vec<QuestionState>> = Arc::new(
        draft
            .questions
            .iter()
            .map(|item| QuestionState {
                selected: RwSignal::from(item.selected.clone()),
                custom: RwSignal::from(item.custom.clone()),
                note: RwSignal::from(item.note.clone()),
            })
            .collect(),
    );
    let send_status = AnswerSendStatus {
        submission: draft.submission,
        delivered: draft.delivered.clone(),
        sending: draft.sending.clone(),
        send_error: draft.send_error.clone(),
    };
    let delivered = RwSignal::from(draft.delivered);
    let sending = RwSignal::from(draft.sending);
    let send_error = RwSignal::from(draft.send_error);
    let fatal_state = state.clone();
    let target_is_fatal = Memo::new(move |_| target_is_fatal_tracked(&fatal_state, agent_ref));

    let all_answered = {
        let states = states.clone();
        let questions = questions.clone();
        move || {
            states.iter().zip(questions.iter()).all(|(qs, question)| {
                if question.answer_schema.is_some() {
                    structured_response(question, *qs).is_ok()
                } else {
                    !qs.selected.get().is_empty() || !qs.custom.get().trim().is_empty()
                }
            })
        }
    };

    // Only the server's completion of this request marks it answered. A sent
    // frame is not an accepted answer: the server can still refuse it.
    let locked = Signal::derive(move || answered || delivered.get() || sending.get());

    let question_views = questions
        .iter()
        .enumerate()
        .map(|(idx, question)| {
            render_question(question.clone(), states[idx], locked, target_is_fatal)
        })
        .collect::<Vec<_>>();

    let on_submit = {
        let questions = questions.clone();
        let states = states.clone();
        let tool_call_id = tool_call_id.clone();
        move |_| {
            if locked.get_untracked() || target_is_fatal.get_untracked() {
                return;
            }
            send_error.set(None);
            let responses: Vec<(Vec<usize>, String)> = states
                .iter()
                .map(|qs| (qs.selected.get_untracked(), qs.custom.get_untracked()))
                .collect();
            let message = format_answer(&questions, &responses);
            let structured_answers = if questions
                .iter()
                .any(|question| question.answer_schema.is_some())
            {
                match questions
                    .iter()
                    .zip(states.iter())
                    .map(|(question, state)| structured_response(question, *state))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(answers) => Some(answers),
                    Err(error) => {
                        send_error.set(Some(error));
                        return;
                    }
                }
            } else {
                None
            };
            if message.is_empty() && structured_answers.is_none() {
                return;
            }
            let Some(agent_ref) = agent_ref.get_untracked() else {
                log::error!("ask_user_question: rendered chat has no agent target");
                send_error.set(Some(
                    "No active agent is available. Reopen the chat and try again.".to_owned(),
                ));
                return;
            };
            let (host_id, stream) = match answer_target(&state, &agent_ref) {
                Ok(target) => target,
                Err(message) => {
                    send_error.set(Some(message.to_owned()));
                    return;
                }
            };
            let payload = match new_human_input(
                protocol::HumanInputAction::Send,
                SendMessagePayload {
                    message: message.clone(),
                    images: None,
                    origin: None,
                    tool_response: Some(SendMessageToolResponse::AskUserQuestion {
                        tool_call_id: tool_call_id.clone(),
                        answer: message,
                        structured_answers,
                    }),
                },
            ) {
                Ok(payload) => payload,
                Err(error) => {
                    send_error.set(Some(error));
                    return;
                }
            };
            send_status
                .submission
                .set(Some((host_id.clone(), payload.id.clone())));
            sending.set(true);
            send_answer(host_id, stream, payload, send_status.clone());
        }
    };

    let submit_disabled = {
        let all_answered = all_answered.clone();
        move || locked.get() || target_is_fatal.get() || !all_answered()
    };

    view! {
        <div class="ask-question-card">
            {question_views}
            <div class="ask-question-actions">
                <button
                    class="ask-question-submit"
                    prop:disabled=submit_disabled
                    on:click=on_submit
                >
                    {move || {
                        if answered {
                            "Answer sent"
                        } else if delivered.get() {
                            "Awaiting the agent..."
                        } else if sending.get() {
                            "Sending..."
                        } else {
                            "Submit answer"
                        }
                    }}
                </button>
                {answered.then(|| view! {
                    <span class="ask-question-sent-note" role="status">
                        "Answer sent to the agent."
                    </span>
                })}
                <Show when=move || !answered && delivered.get()>
                    <span class="ask-question-pending-note" role="status">
                        "Waiting for the agent to accept this answer."
                    </span>
                </Show>
                <Show when=move || send_error.get().is_some()>
                    <span class="ask-question-error-note" role="alert">
                        {move || send_error.get().unwrap_or_default()}
                    </span>
                </Show>
            </div>
        </div>
    }
}

fn render_question(
    question: AskUserQuestion,
    qstate: QuestionState,
    locked: Signal<bool>,
    target_is_fatal: Memo<bool>,
) -> AnyView {
    let multi_select = question.multi_select;
    let schema = question.answer_schema.clone();
    let max_selections = schema.as_ref().and_then(|schema| schema.max_selections);
    let structured = schema.is_some();
    let header = question
        .header
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let prompt = question.question.clone();

    let option_views = question
        .options
        .iter()
        .enumerate()
        .map(|(idx, option)| {
            let selected = qstate.selected;
            let is_selected = move || selected.get().contains(&idx);
            let on_click = move |_| {
                if locked.get_untracked() || target_is_fatal.get_untracked() {
                    return;
                }
                if structured { qstate.custom.set(String::new()); }
                selected.update(|current| {
                    if multi_select {
                        if let Some(pos) = current.iter().position(|&i| i == idx) {
                            current.remove(pos);
                        } else {
                            current.push(idx);
                        }
                    } else if current.first() == Some(&idx) {
                        current.clear();
                    } else {
                        current.clear();
                        current.push(idx);
                    }
                });
            };
            let label = option.label.clone();
            let description = option
                .description
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_owned();
            view! {
                <button
                    class="ask-question-option"
                    class:selected=is_selected
                    prop:disabled=move || locked.get() || target_is_fatal.get()
                        || (multi_select && max_selections.is_some_and(|max| selected.get().len() >= max as usize) && !is_selected())
                    aria-pressed=move || if is_selected() { "true" } else { "false" }
                    on:click=on_click
                >
                    <span class="ask-question-option-label">{label}</span>
                    {(!description.is_empty()).then(|| view! {
                        <span class="ask-question-option-desc">{description}</span>
                    })}
                </button>
            }
        })
        .collect::<Vec<_>>();

    let custom = qstate.custom;
    let on_custom_input = move |ev: leptos::ev::Event| {
        if locked.get_untracked() || target_is_fatal.get_untracked() {
            return;
        }
        let value = event_target_value(&ev);
        if structured && !value.is_empty() {
            qstate.selected.set(Vec::new());
        }
        custom.set(value);
    };
    let note = qstate.note;
    let validation_question = question.clone();
    let validation_message = move || {
        if structured
            && (!qstate.selected.get().is_empty()
                || !qstate.custom.get().is_empty()
                || !note.get().is_empty())
        {
            structured_response(&validation_question, qstate).err()
        } else {
            None
        }
    };

    view! {
        <div class="ask-question">
            {(!header.is_empty()).then(|| view! {
                <div class="ask-question-header">{header}</div>
            })}
            <div class="ask-question-text">{prompt}</div>
            <div class="ask-question-options" class:multi=multi_select>
                {option_views}
            </div>
            {schema.as_ref().and_then(|schema| match (schema.min_selections, schema.max_selections) {
                (Some(min), Some(max)) if min == max => Some(format!("Select exactly {min} options")),
                (Some(min), Some(max)) => Some(format!("Select {min}–{max} options")),
                (Some(min), None) => Some(format!("Select at least {min} options")),
                (None, Some(max)) => Some(format!("Select at most {max} options")),
                _ => None,
            }).map(|text| view! { <div class="ask-question-selection-hint">{text}</div> })}
            {if structured {
                view! { <textarea class="ask-question-custom" rows="2" placeholder="Or type your own answer"
                    prop:value=move || custom.get()
                    prop:disabled=move || locked.get() || target_is_fatal.get()
                    on:input=on_custom_input /> }.into_any()
            } else {
                view! { <input class="ask-question-custom" r#type="text" placeholder="Or type your own answer"
                    prop:value=move || custom.get()
                    prop:disabled=move || locked.get() || target_is_fatal.get()
                    on:input=on_custom_input /> }.into_any()
            }}
            {structured.then(|| view! {
                <textarea class="ask-question-custom ask-question-note" rows="2" placeholder="Optional note" aria-label="Optional note"
                    prop:value=move || note.get()
                    prop:disabled=move || locked.get() || target_is_fatal.get()
                    on:input=move |ev| {
                        if !locked.get_untracked() && !target_is_fatal.get_untracked() { note.set(event_target_value(&ev)); }
                    }
                />
                <div role="status">{validation_message}</div>
            })}
        </div>
    }
    .into_any()
}

fn answer_target(
    state: &AppState,
    agent_ref: &ActiveAgentRef,
) -> Result<(String, StreamPath), &'static str> {
    let stream = state.agents.get_untracked().iter().find_map(|a| {
        (a.host_id == agent_ref.host_id
            && a.agent_id == agent_ref.agent_id
            && a.fatal_error.is_none())
        .then(|| a.instance_stream.clone())
    });
    let Some(stream) = stream else {
        log::error!(
            "ask_user_question: rendered agent {} on host {} has no instance stream",
            agent_ref.agent_id,
            agent_ref.host_id
        );
        return Err(
            "The rendered agent stream is not available yet. Try again after reconnecting.",
        );
    };
    Ok((agent_ref.host_id.clone(), stream))
}

fn send_answer(
    host_id: String,
    stream: StreamPath,
    payload: protocol::HumanInputPayload,
    status: AnswerSendStatus,
) {
    spawn_local(async move {
        let result = send_frame(&host_id, stream, FrameKind::HumanInput, &payload).await;
        // A server verdict or completion can arrive before native IPC returns,
        // and the card can unmount while the transport is pending.
        if !status.sending.get_untracked()
            || status
                .submission
                .with_untracked(|submission| submission.as_ref() != Some(&(host_id, payload.id)))
        {
            return;
        }
        match result {
            Ok(()) => status.delivered.set(true),
            Err(error) => {
                log::error!("ask_user_question: failed to send answer: {error}");
                status
                    .send_error
                    .set(Some(format!("Could not send answer: {error}")));
            }
        }
        status.sending.set(false);
    });
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::components::tool_card::{ToolCardView, test_utils::*};
    use crate::state::{AgentInfo, AppState, TabContent, ToolRequestEntry};
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentId, AgentOrigin, AskUserQuestionOption, BackendKind, StreamPath, ToolRequest,
    };
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_test::*;
    use web_sys::{HtmlButtonElement, HtmlDetailsElement, HtmlElement, HtmlInputElement};

    wasm_bindgen_test_configure!(run_in_browser);

    fn test_agent_ref() -> Signal<Option<ActiveAgentRef>> {
        Signal::derive(|| {
            Some(ActiveAgentRef {
                host_id: "host-1".to_owned(),
                agent_id: AgentId("agent-1".to_owned()),
            })
        })
    }

    fn no_agent_ref() -> Signal<Option<ActiveAgentRef>> {
        Signal::derive(|| None)
    }

    fn opt(label: &str, desc: &str) -> AskUserQuestionOption {
        AskUserQuestionOption {
            label: label.to_owned(),
            description: (!desc.is_empty()).then(|| desc.to_owned()),
        }
    }

    fn single_select_req() -> ToolRequestType {
        ToolRequestType::AskUserQuestion {
            mode: protocol::UserQuestionMode::Blocking,
            questions: vec![AskUserQuestion {
                id: None,
                question: "Which language?".to_owned(),
                header: Some("Language".to_owned()),
                options: vec![opt("Rust", "Systems lang"), opt("Python", "Scripting lang")],
                answer_schema: None,
                multi_select: false,
            }],
        }
    }

    fn multi_select_req() -> ToolRequestType {
        ToolRequestType::AskUserQuestion {
            mode: protocol::UserQuestionMode::Blocking,
            questions: vec![AskUserQuestion {
                id: None,
                question: "Which frameworks?".to_owned(),
                header: Some("Frameworks".to_owned()),
                options: vec![opt("Leptos", ""), opt("Axum", ""), opt("Tauri", "")],
                answer_schema: None,
                multi_select: true,
            }],
        }
    }

    /// Mount a renderer fn with the `AppState` that owns the explicitly
    /// supplied rendered agent's stream.
    fn mount_with_state<F>(view_fn: F) -> HtmlElement
    where
        F: FnOnce() -> AnyView + 'static,
    {
        mount_with_state_setup(|_| {}, view_fn)
    }

    fn mount_with_state_setup<F, S>(setup: S, view_fn: F) -> HtmlElement
    where
        F: FnOnce() -> AnyView + 'static,
        S: FnOnce(&AppState) + 'static,
    {
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            setup(&state);
            provide_context(state);
            view_fn()
        });
        handle.forget();
        container
    }

    fn configure_active_agent(state: &AppState) {
        let host_id = "host-1".to_owned();
        let agent_id = AgentId("agent-1".to_owned());
        state.agents.update(|agents| {
            agents.push(AgentInfo {
                owner: None,
                tyde_permissions: Default::default(),
                host_id: host_id.clone(),
                agent_id: agent_id.clone(),
                name: "Claude".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                team_member_id: None,
                session_id: None,
                custom_agent_id: None,
                workflow: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: None,
                activity_summary: Default::default(),
                review_recipient: false,
            });
        });
        state.open_tab(
            TabContent::chat_with_agent(ActiveAgentRef { host_id, agent_id }),
            "Claude".to_owned(),
            true,
        );
    }

    fn rendered_agent_a() -> ActiveAgentRef {
        ActiveAgentRef {
            host_id: "host-a".to_owned(),
            agent_id: AgentId("agent-a".to_owned()),
        }
    }

    fn rendered_agent_a_signal() -> Signal<Option<ActiveAgentRef>> {
        Signal::derive(|| Some(rendered_agent_a()))
    }

    fn agent_info(agent_ref: ActiveAgentRef, stream: &str) -> AgentInfo {
        AgentInfo {
            owner: None,
            tyde_permissions: Default::default(),
            host_id: agent_ref.host_id,
            agent_id: agent_ref.agent_id,
            name: "Agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            team_member_id: None,
            session_id: None,
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 0,
            instance_stream: StreamPath(stream.to_owned()),
            started: true,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: false,
        }
    }

    fn configure_agent_a_while_b_owns_composer(state: &AppState) {
        let agent_a = rendered_agent_a();
        let agent_b = ActiveAgentRef {
            host_id: "host-b".to_owned(),
            agent_id: AgentId("agent-b".to_owned()),
        };
        state.agents.set(vec![
            agent_info(agent_a.clone(), "/agent/a/stream"),
            agent_info(agent_b.clone(), "/agent/b/stream"),
        ]);
        state.open_tab(
            TabContent::chat_with_agent(agent_a),
            "Agent A".to_owned(),
            true,
        );
        state.open_tab(
            TabContent::chat_with_agent(agent_b),
            "Agent B".to_owned(),
            true,
        );
    }

    fn install_send_capture_stub() -> js_sys::Array {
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
            .expect("install send capture stub")
            .dyn_into::<js_sys::Array>()
            .expect("array")
    }

    fn last_send_route(calls: &js_sys::Array) -> (String, String) {
        assert_eq!(calls.length(), 1, "one control activation must send once");
        let entry = calls
            .get(0)
            .dyn_into::<js_sys::Array>()
            .expect("call entry");
        assert_eq!(entry.get(0).as_string().as_deref(), Some("send_host_line"));
        let args: serde_json::Value =
            serde_json::from_str(&entry.get(1).as_string().expect("serialized invoke args"))
                .expect("invoke args JSON");
        let host_id = args
            .get("hostId")
            .and_then(|value| value.as_str())
            .expect("hostId")
            .to_owned();
        let envelope: serde_json::Value = serde_json::from_str(
            args.get("line")
                .and_then(|value| value.as_str())
                .expect("serialized envelope"),
        )
        .expect("envelope JSON");
        let stream = envelope
            .get("stream")
            .and_then(|value| value.as_str())
            .expect("stream")
            .to_owned();
        (host_id, stream)
    }

    fn last_send_line(calls: &js_sys::Array) -> String {
        assert_eq!(calls.length(), 1, "one control activation must send once");
        let entry = calls
            .get(0)
            .dyn_into::<js_sys::Array>()
            .expect("call entry");
        let args: serde_json::Value =
            serde_json::from_str(&entry.get(1).as_string().expect("serialized invoke args"))
                .expect("invoke args JSON");
        args.get("line")
            .and_then(|value| value.as_str())
            .expect("serialized envelope")
            .to_owned()
    }

    fn install_deferred_send_stub() -> js_sys::Array {
        let code = r#"
            (function() {
                window.__test_send_calls = [];
                window.__test_send_resolve = null;
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    window.__test_send_calls.push([cmd, JSON.stringify(args || {})]);
                    if (cmd === "send_host_line") {
                        return new Promise(function(resolve) {
                            window.__test_send_resolve = resolve;
                        });
                    }
                    return Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
                return window.__test_send_calls;
            })();
        "#;
        js_sys::eval(code)
            .expect("install deferred send stub")
            .dyn_into::<js_sys::Array>()
            .expect("array")
    }

    fn install_failing_send_stub() -> js_sys::Array {
        let code = r#"
            (function() {
                window.__test_send_calls = [];
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    window.__test_send_calls.push([cmd, JSON.stringify(args || {})]);
                    if (cmd === "send_host_line") {
                        return Promise.reject("send failed");
                    }
                    return Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
                return window.__test_send_calls;
            })();
        "#;
        js_sys::eval(code)
            .expect("install failing send stub")
            .dyn_into::<js_sys::Array>()
            .expect("array")
    }

    fn resolve_deferred_send() {
        let window = JsValue::from(web_sys::window().unwrap());
        let resolver = js_sys::Reflect::get(&window, &JsValue::from_str("__test_send_resolve"))
            .expect("read resolver")
            .dyn_into::<js_sys::Function>()
            .expect("resolver function");
        resolver.call0(&JsValue::NULL).expect("resolve send");
    }

    fn option_buttons(container: &HtmlElement) -> Vec<HtmlButtonElement> {
        let nodes = container
            .query_selector_all(".ask-question-option")
            .unwrap();
        (0..nodes.length())
            .filter_map(|i| nodes.get(i))
            .filter_map(|n| n.dyn_into::<HtmlButtonElement>().ok())
            .collect()
    }

    fn submit_button(container: &HtmlElement) -> HtmlButtonElement {
        container
            .query_selector(".ask-question-submit")
            .unwrap()
            .expect("submit button")
            .dyn_into::<HtmlButtonElement>()
            .unwrap()
    }

    fn custom_input(container: &HtmlElement) -> HtmlInputElement {
        container
            .query_selector(".ask-question-custom")
            .unwrap()
            .expect("custom input")
            .dyn_into::<HtmlInputElement>()
            .unwrap()
    }

    fn assert_answer_controls_disabled(container: &HtmlElement) {
        assert!(
            option_buttons(container)
                .iter()
                .all(HtmlButtonElement::disabled),
            "option controls should be disabled"
        );
        assert!(
            custom_input(container).disabled(),
            "custom answer input should be disabled"
        );
    }

    fn is_pressed(btn: &HtmlButtonElement) -> bool {
        btn.get_attribute("aria-pressed").as_deref() == Some("true")
    }

    fn has_sent_note(container: &HtmlElement) -> bool {
        container
            .query_selector(".ask-question-sent-note")
            .unwrap()
            .is_some()
    }

    fn error_note_text(container: &HtmlElement) -> String {
        container
            .query_selector(".ask-question-error-note")
            .unwrap()
            .and_then(|el| el.text_content())
            .unwrap_or_default()
    }

    #[wasm_bindgen_test]
    async fn renders_question_text_and_all_options() {
        let req = single_select_req();
        let container = mount_with_state(move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        let body = text(&container);
        assert!(body.contains("Which language?"), "question text: {body}");
        assert!(body.contains("Rust"), "option Rust: {body}");
        assert!(body.contains("Python"), "option Python: {body}");
        assert_eq!(option_buttons(&container).len(), 2);
    }

    #[wasm_bindgen_test]
    async fn completed_question_stays_readable_without_resubmission() {
        // The live Codex UI remounted this card after accepting the answer and
        // re-enabled its buttons, although the actor rejects that id as stale.
        // Preserve the open question text without reopening the interaction.
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_ask".to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: single_select_req(),
            },
            result: Some(succeeded_completion(
                "toolu_ask",
                ToolExecutionResult::Other {
                    result: serde_json::json!({}),
                },
            )),
        };
        let container = mount_with_state(move || {
            view! { <ToolCardView agent_ref=test_agent_ref() entry=entry /> }.into_any()
        });
        next_tick().await;

        let details = container
            .query_selector("details.tool-card")
            .unwrap()
            .expect("tool card details")
            .dyn_into::<HtmlDetailsElement>()
            .unwrap();
        assert!(details.open(), "completed question card should stay open");
        assert!(text(&container).contains("Which language?"));
        assert!(text(&container).contains("Answer sent"));
        assert_answer_controls_disabled(&container);
    }

    #[wasm_bindgen_test]
    async fn failed_completion_renders_non_interactive_card() {
        // A question that completes with `success=false` (and a non-`Error`
        // result, so the dispatcher's `Error` short-circuit does not fire) is no
        // longer answerable. Mirror mobile: render the normal completion body,
        // not the interactive card.
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_ask".to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: single_select_req(),
            },
            result: Some(failed_completion(
                "toolu_ask",
                "question failed",
                None,
                None,
            )),
        };
        let container = mount_with_state(move || {
            view! { <ToolCardView agent_ref=test_agent_ref() entry=entry /> }.into_any()
        });
        next_tick().await;

        assert!(
            container
                .query_selector(".ask-question-option")
                .unwrap()
                .is_none(),
            "failed question must not render interactive options"
        );
        assert!(
            container
                .query_selector(".ask-question-submit")
                .unwrap()
                .is_none(),
            "failed question must not render the submit button"
        );
        assert!(
            text(&container).contains("Failed"),
            "failed status should remain visible in the header"
        );
    }

    #[wasm_bindgen_test]
    async fn submit_disabled_until_an_option_is_chosen() {
        let req = single_select_req();
        let container = mount_with_state(move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        assert!(
            submit_button(&container).disabled(),
            "disabled before choice"
        );

        option_buttons(&container)[0].click();
        next_tick().await;

        assert!(
            !submit_button(&container).disabled(),
            "enabled after choice"
        );
    }

    #[wasm_bindgen_test]
    async fn single_select_replaces_previous_choice() {
        let req = single_select_req();
        let container = mount_with_state(move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        let buttons = option_buttons(&container);
        buttons[0].click();
        next_tick().await;
        assert!(is_pressed(&buttons[0]));
        assert!(!is_pressed(&buttons[1]));

        buttons[1].click();
        next_tick().await;
        assert!(!is_pressed(&buttons[0]), "first deselected");
        assert!(is_pressed(&buttons[1]), "second selected");
    }

    #[wasm_bindgen_test]
    async fn multi_select_keeps_multiple_choices() {
        let req = multi_select_req();
        let container = mount_with_state(move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        let buttons = option_buttons(&container);
        buttons[0].click();
        buttons[2].click();
        next_tick().await;
        assert!(is_pressed(&buttons[0]));
        assert!(!is_pressed(&buttons[1]));
        assert!(is_pressed(&buttons[2]));

        // Clicking an already-selected option toggles it off.
        buttons[0].click();
        next_tick().await;
        assert!(!is_pressed(&buttons[0]));
        assert!(is_pressed(&buttons[2]));
    }

    #[wasm_bindgen_test]
    async fn native_question_bounds_and_text_limits_control_submission() {
        let calls = install_deferred_send_stub();
        let mut req = multi_select_req();
        let ToolRequestType::AskUserQuestion { questions, .. } = &mut req else {
            panic!("question fixture must contain questions");
        };
        questions[0].id = Some(protocol::UserQuestionId("bounded-question".to_owned()));
        questions[0].answer_schema = Some(protocol::UserQuestionAnswerSchema {
            min_selections: Some(2),
            max_selections: Some(2),
            max_free_text_chars: Some(5),
            max_note_chars: Some(5),
        });
        questions[0].options = vec![
            opt("Leptos, UI", ""),
            opt("Axum, HTTP", ""),
            opt("Tauri, shell", ""),
        ];
        questions.push(AskUserQuestion {
            id: Some(protocol::UserQuestionId("free-text-question".to_owned())),
            question: "Add implementation details".to_owned(),
            header: Some("Frameworks".to_owned()),
            options: Vec::new(),
            multi_select: false,
            answer_schema: Some(protocol::UserQuestionAnswerSchema {
                min_selections: Some(1),
                max_selections: Some(1),
                max_free_text_chars: Some(5),
                max_note_chars: Some(5),
            }),
        });
        let mount_req = req.clone();
        let container = mount_with_state_setup(configure_active_agent, move || {
            render(
                test_agent_ref(),
                "bounded-tool",
                &mount_req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;
        let free_text: web_sys::HtmlTextAreaElement = container
            .query_selector_all(".ask-question-custom:not(.ask-question-note)")
            .unwrap()
            .get(1)
            .unwrap()
            .dyn_into()
            .unwrap();
        free_text.set_value("a\nb");
        free_text
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        let free_note: web_sys::HtmlTextAreaElement = container
            .query_selector_all(".ask-question-note")
            .unwrap()
            .get(1)
            .unwrap()
            .dyn_into()
            .unwrap();
        free_note.set_value("c\nd");
        free_note
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(text(&container).contains("Add implementation details"));
        assert_eq!(free_text.value(), "a\nb");
        assert_eq!(free_note.value(), "c\nd");
        let options = option_buttons(&container);
        let submit: HtmlButtonElement = container
            .query_selector(".ask-question-submit")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert!(submit.disabled());
        options[0].click();
        next_tick().await;
        assert!(
            submit.disabled(),
            "one choice cannot satisfy the native minimum"
        );
        options[1].click();
        next_tick().await;
        assert!(!submit.disabled(), "two choices satisfy the native bounds");
        assert!(
            options[2].disabled(),
            "an unselected third choice must be unavailable at the native maximum"
        );
        options[0].click();
        next_tick().await;
        assert!(
            !options[2].disabled(),
            "deselection restores another available choice"
        );
        assert!(submit.disabled());
        options[2].click();
        next_tick().await;
        assert!(
            !submit.disabled(),
            "two choices restore a valid answer before testing the note limit"
        );
        let input: web_sys::HtmlTextAreaElement = container
            .query_selector(".ask-question-note")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("sixsix");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(submit.disabled(), "an oversized note cannot be submitted");
        options[1].click();
        options[2].click();
        next_tick().await;
        input.set_value("five");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        let input: web_sys::HtmlTextAreaElement = container
            .query_selector(".ask-question-custom")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("sixsix");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(
            submit.disabled(),
            "an oversized free-text answer cannot be submitted either"
        );
        input.set_value("five");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(
            !submit.disabled(),
            "valid free text remains available beside bounded choices"
        );
        assert_eq!(calls.length(), 0, "editing must not submit an answer");
        options[1].click();
        options[2].click();
        next_tick().await;
        assert_eq!(input.value(), "", "choosing options replaces free text");
        assert!(is_pressed(&options[1]) && is_pressed(&options[2]));
        assert!(!submit.disabled());
        submit.click();
        next_tick().await;

        assert_eq!(
            last_send_route(&calls),
            ("host-1".to_owned(), "/agent/agent-1/inst".to_owned())
        );
        let envelope: protocol::Envelope = serde_json::from_str(&last_send_line(&calls)).unwrap();
        assert_eq!(envelope.kind, FrameKind::HumanInput);
        let human: protocol::HumanInputPayload = envelope.parse_payload().unwrap();
        assert_eq!(human.action, protocol::HumanInputAction::Send);
        assert!(
            !human.id.0.is_empty(),
            "Question answers need a replay identity"
        );
        let payload = human.input;
        let Some(SendMessageToolResponse::AskUserQuestion {
            tool_call_id,
            structured_answers: Some(answers),
            ..
        }) = payload.tool_response
        else {
            panic!("the UI bridge must emit typed structured question answers");
        };
        assert_eq!(tool_call_id, "bounded-tool");
        assert_eq!(
            answers,
            vec![
                protocol::UserQuestionAnswer {
                    question_id: protocol::UserQuestionId("bounded-question".to_owned()),
                    answer: protocol::UserQuestionAnswerValue::Selected {
                        labels: vec!["Axum, HTTP".to_owned(), "Tauri, shell".to_owned()],
                        note: Some("five".to_owned()),
                    },
                },
                protocol::UserQuestionAnswer {
                    question_id: protocol::UserQuestionId("free-text-question".to_owned()),
                    answer: protocol::UserQuestionAnswerValue::FreeText {
                        text: "a\nb".to_owned(),
                        note: Some("c\nd".to_owned()),
                    },
                },
            ],
            "submission must preserve question identity, label boundaries, text and notes"
        );
        assert!(submit.disabled());
        assert!(options.iter().all(HtmlButtonElement::disabled));
        assert_eq!(
            container
                .query_selector_all("textarea:not([disabled])")
                .unwrap()
                .length(),
            0,
            "all structured answer controls lock during submission"
        );
        assert!(text(&container).contains("Sending..."));
        assert!(!has_sent_note(&container));
        submit.click();
        next_tick().await;
        assert_eq!(
            calls.length(),
            1,
            "a pending answer cannot be submitted twice"
        );

        resolve_deferred_send();
        next_tick().await;
        assert!(text(&container).contains("Waiting for the agent to accept this answer."));
        assert!(!has_sent_note(&container));
        assert!(submit.disabled());
        assert!(options.iter().all(HtmlButtonElement::disabled));
        assert!(free_text.disabled() && free_note.disabled());

        let result = ToolExecutionResult::AskUserQuestion { answers };
        let saved = mount_with_state(move || {
            render(
                test_agent_ref(),
                "bounded-tool",
                &req,
                Some(&result),
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;
        let saved_options = option_buttons(&saved);
        assert!(is_pressed(&saved_options[1]) && is_pressed(&saved_options[2]));
        assert!(saved_options.iter().all(HtmlButtonElement::disabled));
        let textareas = saved.query_selector_all("textarea").unwrap();
        for (index, expected) in ["", "five", "a\nb", "c\nd"].iter().enumerate() {
            let input: web_sys::HtmlTextAreaElement =
                textareas.get(index as u32).unwrap().dyn_into().unwrap();
            assert_eq!(input.value(), *expected, "settled answers remain readable");
            assert!(input.disabled());
        }
        assert!(submit_button(&saved).disabled());
        assert!(has_sent_note(&saved));
    }

    #[wasm_bindgen_test]
    async fn submit_without_active_agent_shows_retryable_error() {
        let req = single_select_req();
        let container = mount_with_state(move || {
            render(
                no_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        option_buttons(&container)[0].click();
        next_tick().await;
        submit_button(&container).click();
        next_tick().await;

        assert!(!has_sent_note(&container));
        assert!(
            error_note_text(&container).contains("No active agent"),
            "missing active-agent note should be visible"
        );
        assert!(
            !submit_button(&container).disabled(),
            "answer should remain retryable"
        );
    }

    #[wasm_bindgen_test]
    async fn fatal_question_owner_disables_every_reply_control() {
        let calls = install_send_capture_stub();
        let req = single_select_req();
        let container = mount_with_state_setup(
            |state| {
                configure_active_agent(state);
                state.agents.update(|agents| {
                    agents[0].fatal_error = Some("backend crashed".to_owned());
                });
                assert!(
                    answer_target(
                        state,
                        &ActiveAgentRef {
                            host_id: "host-1".to_owned(),
                            agent_id: AgentId("agent-1".to_owned()),
                        },
                    )
                    .is_err(),
                    "the callback target resolver must reject a fatal owner"
                );
            },
            move || {
                render(
                    test_agent_ref(),
                    "toolu_test",
                    &req,
                    None,
                    ToolOutputMode::Summary,
                )
            },
        );
        next_tick().await;

        assert_answer_controls_disabled(&container);
        assert!(
            submit_button(&container).disabled(),
            "a fatal question owner cannot accept an answer"
        );
        submit_button(&container).click();
        next_tick().await;
        assert_eq!(
            calls.length(),
            0,
            "no SendMessage frame may target a dead owner"
        );
    }

    #[wasm_bindgen_test]
    async fn expired_question_renders_as_no_longer_answerable() {
        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_ask".to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: single_select_req(),
            },
            result: Some(cancelled_completion(
                "toolu_ask",
                "Expired: the agent restarted before this was answered, so it can no longer be answered.",
            )),
        };
        let container = mount_with_state(move || {
            view! { <ToolCardView agent_ref=test_agent_ref() entry=entry /> }.into_any()
        });
        next_tick().await;

        assert!(text(&container).contains("can no longer be answered"));
        assert!(!text(&container).contains("Answer sent"));
        assert!(
            container
                .query_selector_all(
                    ".tool-card-body button:not([disabled]), .tool-card-body input:not([disabled])"
                )
                .unwrap()
                .length()
                == 0,
            "an expired question must offer no answer controls"
        );
    }

    #[wasm_bindgen_test]
    async fn submit_waits_for_successful_send_before_showing_sent() {
        let calls = install_deferred_send_stub();
        let req = single_select_req();
        let container = mount_with_state_setup(configure_active_agent, move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        option_buttons(&container)[0].click();
        next_tick().await;
        submit_button(&container).click();
        next_tick().await;

        assert_eq!(calls.length(), 1, "send_frame should be invoked once");
        let line = last_send_line(&calls);
        assert!(line.contains("AskUserQuestion"));
        assert!(line.contains("toolu_test"));
        assert!(line.contains("Rust"));
        assert!(
            submit_button(&container).disabled(),
            "disabled while sending"
        );
        assert_answer_controls_disabled(&container);
        assert!(text(&container).contains("Sending..."));
        assert!(
            !has_sent_note(&container),
            "not marked sent before send resolves"
        );

        resolve_deferred_send();
        next_tick().await;

        // The frame reaching the host is not the server accepting the answer:
        // it refuses answers to requests it no longer tracks. Only the
        // request's completion (see
        // `completed_question_stays_readable_without_resubmission`) may
        // report the answer as sent.
        assert!(
            !has_sent_note(&container),
            "a delivered answer is not reported sent before the server completes the request"
        );
        assert!(!text(&container).contains("Answer sent"));
        assert!(text(&container).contains("Waiting for the agent to accept this answer."));
        assert!(submit_button(&container).disabled());
        assert_answer_controls_disabled(&container);
    }

    #[wasm_bindgen_test]
    async fn send_failure_leaves_answer_retryable() {
        install_failing_send_stub();
        let req = single_select_req();
        let container = mount_with_state_setup(configure_active_agent, move || {
            render(
                test_agent_ref(),
                "toolu_test",
                &req,
                None,
                ToolOutputMode::Summary,
            )
        });
        next_tick().await;

        option_buttons(&container)[0].click();
        next_tick().await;
        submit_button(&container).click();
        next_tick().await;

        assert!(!has_sent_note(&container));
        assert!(
            error_note_text(&container).contains("Could not send answer"),
            "send failure note should be visible"
        );
        assert!(
            !submit_button(&container).disabled(),
            "answer should remain retryable after send failure"
        );
    }

    #[wasm_bindgen_test]
    async fn answer_routes_to_rendered_agent_while_other_agent_owns_composer() {
        let calls = install_send_capture_stub();
        let state = AppState::new();
        configure_agent_a_while_b_owns_composer(&state);
        let composer_before = state
            .center_zone
            .with_untracked(|center| center.composer_owner());
        let active_before = state.active_agent.get_untracked();
        assert_eq!(
            active_before
                .as_ref()
                .map(|agent| agent.agent_id.0.as_str()),
            Some("agent-b"),
            "agent B must own the composer before activating agent A's control"
        );

        let entry = ToolRequestEntry {
            presentation: Default::default(),
            tool_name: "AskUserQuestion".to_owned(),
            request: ToolRequest {
                tool_call_id: "toolu_ask_agent_a".to_owned(),
                tool_name: "AskUserQuestion".to_owned(),
                tool_type: single_select_req(),
            },
            result: None,
        };
        let container = make_container();
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! {
                <ToolCardView agent_ref=rendered_agent_a_signal() entry=entry />
            }
        });
        handle.forget();
        next_tick().await;

        option_buttons(&container)[0].click();
        next_tick().await;
        submit_button(&container).click();
        next_tick().await;

        assert_eq!(
            last_send_route(&calls),
            ("host-a".to_owned(), "/agent/a/stream".to_owned()),
            "AskUserQuestion must route through rendered agent A"
        );
        assert_eq!(
            state
                .center_zone
                .with_untracked(|center| center.composer_owner()),
            composer_before,
            "answering agent A must not focus its chat or move composer ownership"
        );
        assert_eq!(
            state.active_agent.get_untracked(),
            active_before,
            "agent B must remain composer owner after agent A's answer"
        );
    }
}
