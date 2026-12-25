//! Shared review controls and helpers for the always-on inline review flow.
//!
//! The standalone three-pane workbench has been retired: reviews are now an
//! always-on, workspace-scoped layer over the normal git diff surfaces
//! (`ReviewableDiffView` in `diff_view.rs`). There is one active workspace
//! review per project spanning every root plus exact committed-range drafts;
//! each per-root diff tab renders its own slice.
//! Send, secondary review actions and round history live in the main
//! comments surface. The Git panel shows a compact status row plus Send.
//!
//! Reactivity rules (`dev-docs/01-philosophy.md`):
//! * No optimistic UI: action buttons disable on click and re-enable when
//!   the corresponding `ReviewEvent` echoes back via dispatch.
//! * No cached counts on the frontend; per-file thread counts derive via
//!   `Memo` from the live `Review` record.
//! * Late-subscribe replay: `ReviewEvent::Snapshot` is the source of truth
//!   on subscribe and replaces any prior partial entry.

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

// `ComposerState` is re-exported because `inline_review` imports it from here.
use crate::components::inline_review::ThreadRegionFiltered;
pub(crate) use crate::components::review_layer::ComposerState;
use crate::send::send_frame;

use crate::state::{
    ActiveAgentRef, AgentInfo, AppState, DiffKey, DiffViewState, ReviewActionTarget, TabContent,
    root_display_name,
};

use protocol::{
    BackendKind, DiffContextMode, FrameKind, ProjectDiffScope, ProjectGitDiffLineKind, ProjectId,
    ProjectReadDiffPayload, ProjectRootPath, Review, ReviewActionPayload, ReviewAiReviewerStatus,
    ReviewAnchor, ReviewCommentSource, ReviewDiffSide, ReviewId, ReviewLocation, ReviewStatus,
    ReviewSuggestionState, ReviewSummary, ReviewSummaryScope, StreamPath,
};

type ReviewAiIntervalSlot = StoredValue<Option<(i32, Closure<dyn Fn()>)>, LocalStorage>;

/// Local copy of the `format_relative_time` pattern used by chat_message
/// and agents_panel — kept inline here so the review surface doesn't
/// depend on a sibling component's private helper.
pub(crate) fn format_relative_time(timestamp_ms: u64) -> String {
    if timestamp_ms == 0 {
        return String::new();
    }
    let now = js_sys::Date::now() as u64;
    let diff_secs = now.saturating_sub(timestamp_ms) / 1000;
    if diff_secs < 60 {
        "just now".to_owned()
    } else if diff_secs < 3600 {
        format!("{}m ago", diff_secs / 60)
    } else if diff_secs < 86400 {
        format!("{}h ago", diff_secs / 3600)
    } else {
        format!("{}d ago", diff_secs / 86400)
    }
}

/// Wire a textarea so its height tracks its content. Mounts an Effect
/// that reads the body signal and resizes the element each render. The
/// height is capped to keep extremely long bodies from eating the
/// composer area entirely; users can still scroll inside the textarea
/// past the cap.
pub(crate) fn autosize_textarea(
    node_ref: NodeRef<leptos::html::Textarea>,
    body: impl Get<Value = String> + 'static,
) {
    Effect::new(move |_| {
        let _ = body.get();
        if let Some(el) = node_ref.get() {
            let html_el: web_sys::HtmlElement = (*el).clone();
            let style = html_el.style();
            // Reset to auto first so scrollHeight reflects content
            // truthfully — without this, shrinking the body wouldn't
            // shrink the box.
            let _ = style.set_property("height", "auto");
            let scroll_h = html_el.scroll_height();
            let capped = scroll_h.min(300);
            let _ = style.set_property("height", &format!("{capped}px"));
        }
    });
}

/// "1m 23s" / "12s" — used for the AI reviewer's elapsed-time chip.
fn format_elapsed(start_ms: u64) -> String {
    if start_ms == 0 {
        return String::new();
    }
    let now = js_sys::Date::now() as u64;
    let secs = now.saturating_sub(start_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Secondary actions for a Draft review: the AI-reviewer form and Clear.
/// Sending lives in [`ReviewSendControl`]. Reviews are always-on, so there
/// is no Cancel/discard-review affordance here.
///
/// `can_run_ai` is an optional extra gate on the AI reviewer: when supplied
/// and `false`, "Run AI reviewer" is disabled (e.g. the workspace has no
/// reviewable changes, so the reviewer would see an empty diff). Omitted
/// (`None`) ⇒ no extra gate, the historical behavior.
#[component]
pub(crate) fn ReviewSidebar(
    host_id: String,
    review_id: protocol::ReviewId,
    is_draft: Memo<bool>,
    #[prop(optional)] can_run_ai: Option<Memo<bool>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();

    // Live re-derivation of the review record so sidebar buttons reflect
    // server-pushed status updates without remount.
    let live: Memo<Option<Review>> = {
        let id = review_id.clone();
        Memo::new(move |_| state.reviews.with(|map| map.get(&id).cloned()))
    };
    let live_for_count = live;
    let live_for_ai = live;

    // Reactive counts derived from the live signal — never cached.
    let user_comment_count: Memo<usize> = Memo::new(move |_| {
        live_for_count
            .get()
            .map(|r| {
                r.comments
                    .iter()
                    .filter(|c| {
                        matches!(
                            c.source,
                            ReviewCommentSource::User | ReviewCommentSource::AiSuggestion { .. }
                        )
                    })
                    .count()
            })
            .unwrap_or(0)
    });

    let pending_suggestion_count: Memo<usize> = Memo::new(move |_| {
        live_for_count
            .get()
            .map(|r| {
                r.suggestions
                    .iter()
                    .filter(|s| matches!(s.state, ReviewSuggestionState::Pending))
                    .count()
            })
            .unwrap_or(0)
    });

    let review_id_for_pending = review_id.clone();
    let pending_state = state.clone();
    let action_pending = move || {
        pending_state
            .review_action_pending
            .with(|map| map.get(&review_id_for_pending).copied().unwrap_or_default())
    };

    let cost_pick: RwSignal<Option<protocol::SpawnCostHint>> = RwSignal::new(None);
    let instructions: RwSignal<String> = RwSignal::new(String::new());
    let settings_state = state.clone();
    let settings_host = host_id.clone();
    let settings_ready = Memo::new(move |_| {
        settings_state
            .host_settings_by_host
            .with(|m| m.contains_key(&settings_host))
    });

    // ── Clear: drop all comments + AI suggestions (and reset the AI
    // reviewer) without delivering anything. Distinct from Cancel, which
    // discards the whole review. Server echoes `Cleared` with the reset
    // (empty) review, which dispatch folds in and which clears the gate.
    let host_for_clear = host_id.clone();
    let review_for_clear = review_id.clone();
    let state_for_clear = state.clone();
    let count_for_clear = user_comment_count;
    let pending_for_clear = pending_suggestion_count;
    let on_clear = move |_| {
        let host = host_for_clear.clone();
        let rid = review_for_clear.clone();
        let target_state = state_for_clear.clone();
        let total = count_for_clear.get_untracked() + pending_for_clear.get_untracked();
        spawn_local(async move {
            let message = format!(
                "Clear {total} comment{} and AI suggestion{} from this review? This cannot be undone.",
                if count_for_clear.get_untracked() == 1 {
                    ""
                } else {
                    "s"
                },
                if pending_for_clear.get_untracked() == 1 {
                    ""
                } else {
                    "s"
                },
            );
            if !crate::bridge::confirm_dialog("Clear review", &message).await {
                log::info!("review.clear.click review={rid} dialog=declined");
                return;
            }
            let mut claimed = false;
            target_state.review_action_pending.update(|map| {
                let gate = map.entry(rid.clone()).or_default();
                if !gate.clear {
                    gate.clear = true;
                    claimed = true;
                }
            });
            log::info!("review.clear.click review={rid} claimed={claimed}");
            if !claimed {
                return;
            }
            match send_review_action_inner(&host, rid.clone(), ReviewActionPayload::ClearComments)
                .await
            {
                Ok(()) => log::info!("review.clear.send_ok review={rid}"),
                Err(e) => {
                    log::error!("review.clear.send_err review={rid} error={e}");
                    target_state.review_action_pending.update(|map| {
                        if let Some(gate) = map.get_mut(&rid) {
                            gate.clear = false;
                            if gate.is_idle() {
                                map.remove(&rid);
                            }
                        }
                    });
                }
            }
        });
    };
    let clear_reason = {
        let action_pending = action_pending.clone();
        move || -> &'static str {
            if !is_draft.get() {
                return "Review is no longer Draft";
            }
            if user_comment_count.get() == 0 && pending_suggestion_count.get() == 0 {
                return "Nothing to clear";
            }
            if action_pending().clear {
                return "Clear in progress\u{2026}";
            }
            ""
        }
    };
    let clear_disabled = {
        let clear_reason = clear_reason.clone();
        move || !clear_reason().is_empty()
    };

    let host_for_ai = host_id.clone();
    let review_for_ai = review_id.clone();
    let state_for_ai = state.clone();
    let ai_reason = {
        let action_pending = action_pending.clone();
        let live = live_for_ai;
        move || -> &'static str {
            if !is_draft.get() {
                return "Review is no longer Draft";
            }
            // Extra gate (e.g. workspace has no reviewable changes): an empty
            // diff would spawn a reviewer with nothing to review.
            if !can_run_ai.map(|m| m.get()).unwrap_or(true) {
                return "No reviewable changes";
            }
            if !settings_ready.get() {
                return "Waiting for review settings";
            }
            if action_pending().start_ai {
                return "AI reviewer starting\u{2026}";
            }
            let running = live
                .get()
                .map(|r| matches!(r.ai_reviewer.status, ReviewAiReviewerStatus::Running))
                .unwrap_or(false);
            if running {
                return "AI reviewer is already running";
            }
            ""
        }
    };
    let ai_disabled = {
        let ai_reason = ai_reason.clone();
        move || !ai_reason().is_empty()
    };
    let dialog_open = RwSignal::new(false);
    let live_for_run_ai = live_for_ai;
    let on_run_ai = move |plan: protocol::ReviewPlan| {
        let rid = review_for_ai.clone();
        // Mirror the disabled gate: never spawn a reviewer when the extra
        // gate forbids it (e.g. no reviewable changes — empty diff).
        if !can_run_ai.map(|m| m.get_untracked()).unwrap_or(true) {
            log::info!("review.start_ai.skipped review={rid} reason=no_reviewable_changes");
            return;
        }
        let host = host_for_ai.clone();
        let cost = cost_pick.get_untracked();
        let inst = {
            let raw = instructions.get_untracked();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        let inst_len = inst.as_deref().map(|s| s.len()).unwrap_or(0);
        let gate_before = state_for_ai
            .review_action_pending
            .with_untracked(|m| m.get(&rid).copied().unwrap_or_default());
        let ai_status = live_for_run_ai
            .get_untracked()
            .map(|r| match r.ai_reviewer.status {
                ReviewAiReviewerStatus::Idle => "idle",
                ReviewAiReviewerStatus::Running => "running",
                ReviewAiReviewerStatus::Completed => "completed",
                ReviewAiReviewerStatus::Failed => "failed",
            })
            .unwrap_or("unknown");
        let mut claimed = false;
        state_for_ai.review_action_pending.update(|map| {
            let gate = map.entry(rid.clone()).or_default();
            if !gate.start_ai {
                gate.start_ai = true;
                claimed = true;
            }
        });
        log::info!(
            "review.start_ai.click review={} claimed={} gate_before_start_ai={} cost={:?} instructions_len={} ai_status={} {}",
            rid,
            claimed,
            gate_before.start_ai,
            cost,
            inst_len,
            ai_status,
            conn_diag(&state_for_ai, &host)
        );
        if !claimed {
            return;
        }
        let target_state = state_for_ai.clone();
        let target_rid = rid.clone();
        spawn_local(async move {
            let payload = ReviewActionPayload::StartAiReview {
                author_agent_id: plan.author_agent_id.clone(),
                expected_plan: Some(Box::new(plan.clone())),
                mode: Some(plan.mode),
                backend_kind: None,
                cost_hint: cost,
                instructions: inst,
                scope: protocol::ReviewAiScope::WorkingTree,
            };
            match send_review_action_inner(&host, target_rid.clone(), payload).await {
                Ok(()) => {
                    log::info!("review.start_ai.send_ok review={target_rid}");
                }
                Err(e) => {
                    log::error!("review.start_ai.send_err review={target_rid} error={e}");
                    target_state.review_action_pending.update(|map| {
                        if let Some(gate) = map.get_mut(&target_rid) {
                            gate.start_ai = false;
                            if gate.is_idle() {
                                map.remove(&target_rid);
                            }
                        }
                    });
                    log::info!(
                        "review.start_ai.local_gate_clear review={target_rid} reason=send_err"
                    );
                }
            }
        });
    };

    let ai_status_kind = {
        let live = live_for_ai;
        move || -> &'static str {
            match live.get().map(|r| r.ai_reviewer.status) {
                Some(ReviewAiReviewerStatus::Idle) => "idle",
                Some(ReviewAiReviewerStatus::Running) => "running",
                Some(ReviewAiReviewerStatus::Completed) => "completed",
                Some(ReviewAiReviewerStatus::Failed) => "failed",
                None => "unknown",
            }
        }
    };
    let ai_status_text = {
        let live = live_for_ai;
        move || -> &'static str {
            match live.get().map(|r| r.ai_reviewer.status) {
                Some(ReviewAiReviewerStatus::Idle) => "Idle",
                Some(ReviewAiReviewerStatus::Running) => "Running",
                Some(ReviewAiReviewerStatus::Completed) => "Completed",
                Some(ReviewAiReviewerStatus::Failed) => "Failed",
                None => "\u{2014}",
            }
        }
    };

    // Elapsed time tick — only meaningful while Running. setInterval
    // bumps `elapsed_tick` every second; the Effect reinstalls when
    // running state flips so we don't keep timers alive after Completed.
    let live_for_elapsed = live_for_ai;
    let agents_for_elapsed = state.clone();
    let host_for_elapsed = host_id.clone();
    let elapsed_tick = RwSignal::new(0u32);
    let live_for_tick = live_for_ai;
    let interval_slot: ReviewAiIntervalSlot = StoredValue::new_local(None);
    let interval_for_cleanup = interval_slot;
    Effect::new(move |_| {
        let running = live_for_tick
            .get()
            .map(|r| matches!(r.ai_reviewer.status, ReviewAiReviewerStatus::Running))
            .unwrap_or(false);
        // Always clear any prior interval before deciding whether to
        // install a new one. setInterval ids leak otherwise.
        interval_slot.update_value(|slot| {
            if let Some((id, _cb)) = slot.take()
                && let Some(window) = web_sys::window()
            {
                window.clear_interval_with_handle(id);
            }
        });
        if !running {
            return;
        }
        let tick = elapsed_tick;
        let cb = Closure::<dyn Fn()>::new(move || {
            tick.update(|t| *t = t.wrapping_add(1));
        });
        if let Some(window) = web_sys::window()
            && let Ok(id) = window.set_interval_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                1000,
            )
        {
            interval_slot.update_value(|slot| *slot = Some((id, cb)));
        }
    });
    on_cleanup(move || {
        interval_for_cleanup.update_value(|slot| {
            if let Some((id, _cb)) = slot.take()
                && let Some(window) = web_sys::window()
            {
                window.clear_interval_with_handle(id);
            }
        });
    });
    let elapsed_label = move || -> Option<String> {
        let _ = elapsed_tick.get();
        let r = live_for_elapsed.get()?;
        if !matches!(r.ai_reviewer.status, ReviewAiReviewerStatus::Running) {
            return None;
        }
        let agent_id = r.ai_reviewer.agent_id?;
        let host = host_for_elapsed.clone();
        let start_ms = agents_for_elapsed.agents.with(|agents| {
            agents
                .iter()
                .find(|a| a.host_id == host && a.agent_id == agent_id)
                .map(|a| a.created_at_ms)
        })?;
        Some(format_elapsed(start_ms))
    };

    // AI reviewer agent link — open/focus the reviewer's chat tab so the
    // user can watch its reasoning live.
    let host_for_ai_link = host_id.clone();
    let live_for_ai_link = live_for_ai;
    let ai_state_link = state.clone();
    let ai_agent_link = move || -> Option<protocol::AgentId> {
        live_for_ai_link.get().and_then(|r| r.ai_reviewer.agent_id)
    };
    let on_open_ai_agent = {
        let host = host_for_ai_link.clone();
        let state = ai_state_link.clone();
        move |agent_id: protocol::AgentId| {
            let label = state.agents.with_untracked(|agents| {
                agents
                    .iter()
                    .find(|a| a.host_id == host && a.agent_id == agent_id)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| "AI Review".to_owned())
            });
            state.open_tab(
                TabContent::chat_with_agent(ActiveAgentRef {
                    host_id: host.clone(),
                    agent_id,
                }),
                label,
                true,
            );
        }
    };

    // AI reviewer error string surfaced from the server. Local
    // `dismissed_error` holds the value of the last error the user
    // explicitly dismissed; when the server pushes a new error string
    // (different value) the dismiss is automatically cleared so the new
    // failure shows.
    let live_for_ai_err = live_for_ai;
    let dismissed_error: RwSignal<Option<String>> = RwSignal::new(None);
    let ai_error = move || -> Option<String> {
        let err = live_for_ai_err.get().and_then(|r| r.ai_reviewer.error)?;
        if dismissed_error.get().as_deref() == Some(err.as_str()) {
            return None;
        }
        Some(err)
    };

    // Disclosure state for the "Run AI reviewer" form (#6 polish).
    // Defaults closed; force-open while the reviewer is running so users
    // can see what's happening without expanding it manually.
    let ai_disclosure_open = RwSignal::new(false);
    let ai_running_for_disclosure = live_for_ai;
    let ai_open_attr = move || {
        let user_open = ai_disclosure_open.get();
        let running = ai_running_for_disclosure
            .get()
            .map(|r| matches!(r.ai_reviewer.status, ReviewAiReviewerStatus::Running))
            .unwrap_or(false);
        user_open || running
    };
    // Disclosure arrow matching the app's collapsible pattern (the git
    // panel's CHANGES sections use the same ▾/▸ `fe-chevron`).
    let ai_chevron = move || {
        if ai_open_attr() {
            "\u{25be}"
        } else {
            "\u{25b8}"
        }
    };
    let config_state = state.clone();
    let config_host = host_id.clone();
    let configuration = Memo::new(move |_| {
        config_state
            .host_settings_by_host
            .with(|settings| settings.get(&config_host).map(|s| s.review.clone()))
    });
    let stop_host = host_id.clone();
    let stop_review = review_id.clone();
    let on_stop = move |_| {
        let host = stop_host.clone();
        let id = stop_review.clone();
        spawn_local(async move {
            if let Err(error) =
                send_review_action_inner(&host, id, ReviewActionPayload::StopAiReview).await
            {
                log::error!("Could not stop review: {error}");
            }
        });
    };
    let dialog_host = host_id.clone();
    let dialog_review = review_id.clone();
    let start_review = Callback::new(on_run_ai);
    view! {
        <div class="review-sidebar">
            {move || dialog_open.get().then(|| view! { <ReviewDialog host_id=dialog_host.clone() review_id=dialog_review.clone() on_start=start_review on_close=Callback::new(move |()| dialog_open.set(false)) /> })}
            <crate::notices::InlineNotices scopes=vec![crate::notices::NoticeScope::Review(host_id.clone(), review_id.clone())] />
            <div class="review-sidebar-section">
                <div class="review-ai-row">
                    <button
                        class="review-btn primary review-run-ai-btn"
                        data-test="review-run-ai"
                        disabled=move || ai_disabled() || configuration.get().is_some_and(|s| !s.enabled)
                        title=ai_reason
                        on:click=move |ev| {
                            // Opening the disclosure on Run is a UX nicety —
                            // the user should always see the reviewer's
                            // current configuration when they kick it off.
                            ai_disclosure_open.set(true);
                            let _ = ev;
                            dialog_open.set(true);
                        }
                    >
                        {move || if configuration.get().is_some_and(|s| !s.aspects.is_empty()) { "Run review" } else { "Run AI reviewer" }}
                    </button>
                    <div
                        class=move || format!("review-ai-status status-{}", ai_status_kind())
                        data-status=ai_status_kind
                        title="AI reviewer status"
                    >
                        <span class="review-ai-status-dot"></span>
                        <span class="review-ai-status-label">{ai_status_text}</span>
                        {move || elapsed_label().map(|e| view! {
                            <span class="review-ai-status-elapsed">{e}</span>
                        })}
                    </div>
                </div>
                <Show when=move || live_for_ai.get().is_some_and(|r| r.ai_reviewer.status == ReviewAiReviewerStatus::Running)>
                    <button class="review-btn" on:click=on_stop.clone()>"Stop review"</button>
                </Show>
                <Show when=move || configuration.get().is_some_and(|s| !s.aspects.is_empty())>
                    <p class="review-round-note">"Aspects and execution settings are configured in Settings → Review."</p>
                </Show>
                <details
                    class="review-ai-disclosure"
                    prop:open=ai_open_attr
                    on:toggle=move |ev: leptos::ev::Event| {
                        if let Some(target) = ev.target()
                            && let Ok(el) = target.dyn_into::<web_sys::HtmlDetailsElement>() {
                            ai_disclosure_open.set(el.open());
                        }
                    }
                >
                    <summary class="review-ai-disclosure-summary">
                        <span class="fe-chevron">{ai_chevron}</span>
                        "Additional review instructions"
                    </summary>
                    <div class="review-ai-disclosure-body">
                        <select
                            class="review-cost-select"
                            on:change=move |ev| {
                                let val = event_target_value(&ev);
                                cost_pick.set(parse_cost_hint(&val));
                            }
                        >
                            <option value="">"Default cost"</option>
                            <option value="low">"Low"</option>
                            <option value="medium">"Medium"</option>
                            <option value="high">"High"</option>
                        </select>
                        {
                            let instructions_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
                            autosize_textarea(instructions_ref, instructions);
                            view! {
                                <textarea
                                    node_ref=instructions_ref
                                    class="review-instructions"
                                    placeholder="Optional instructions for the AI reviewer\u{2026}"
                                    prop:value=move || instructions.get()
                                    on:input=move |ev| instructions.set(event_target_value(&ev))
                                />
                            }
                        }
                    </div>
                </details>
                {
                    let agent_state = state.clone();
                    let host_for_label = host_id.clone();
                    move || ai_agent_link().map(|agent_id| {
                        let click_agent = agent_id.clone();
                        let on_open = on_open_ai_agent.clone();
                        let label = agent_state.agents.with(|agents| {
                            agents
                                .iter()
                                .find(|a| a.host_id == host_for_label && a.agent_id == agent_id)
                                .map(|a| a.name.clone())
                        });
                        let label_text = match label {
                            Some(name) if !name.is_empty() => format!("Open {name}"),
                            _ => "Open AI reviewer chat".to_owned(),
                        };
                        view! {
                            <button
                                class="review-ai-agent-link"
                                title="Open the AI reviewer agent's chat"
                                on:click=move |_| on_open(click_agent.clone())
                            >
                                {label_text}
                            </button>
                        }
                    })
                }
                {move || ai_error().map(|err| {
                    let err_for_dismiss = err.clone();
                    view! {
                        <div class="review-ai-error" data-test="review-ai-error">
                            <div class="review-ai-error-message">{err}</div>
                            <div class="review-ai-error-actions">
                                <button
                                    class="review-btn review-ai-error-dismiss"
                                    on:click=move |_| {
                                        dismissed_error.set(Some(err_for_dismiss.clone()));
                                    }
                                >
                                    "Dismiss"
                                </button>
                            </div>
                        </div>
                    }
                })}
            </div>

            <div class="review-sidebar-section">
                <div class="review-action-row">
                    <button
                        class="review-btn review-clear-btn"
                        data-test="review-clear-btn"
                        disabled=clear_disabled
                        title=clear_reason
                        on:click=on_clear
                    >
                        "Clear comments"
                    </button>
                </div>
            </div>
        </div>
    }
}

/// Agent picker plus Send for a Draft review's feedback bundle. The picker
/// always shows a concrete destination: the user's explicit choice while it
/// stays deliverable, otherwise [`best_guess_recipient`]. `compact` drops the
/// new-agent instructions field so the control fits the Git sidebar card.
#[component]
pub(crate) fn ReviewSendControl(
    host_id: String,
    review_id: ReviewId,
    project_id: ProjectId,
    #[prop(optional)] compact: bool,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let picked: RwSignal<Option<protocol::ReviewSubmitTarget>> = RwSignal::new(None);
    let new_instructions: RwSignal<String> = RwSignal::new(String::new());

    let live_state = state.clone();
    let live_id = review_id.clone();
    let live: Memo<Option<Review>> =
        Memo::new(move |_| live_state.reviews.with(|map| map.get(&live_id).cloned()));

    let candidates_state = state.clone();
    let candidates_host = host_id.clone();
    let candidates_project = project_id.clone();
    let candidates: Memo<Vec<RecipientCandidate>> = Memo::new(move |_| {
        candidates_state
            .agents
            .with(|agents| review_recipients(agents, &candidates_host, &candidates_project))
    });
    let focus_state = state.clone();
    let focus_host = host_id.clone();
    let focused = Memo::new(move |_| {
        focus_state
            .active_agent
            .get()
            .filter(|active| active.host_id == focus_host)
            .map(|active| active.agent_id)
    });
    let target: Memo<Option<protocol::ReviewSubmitTarget>> = Memo::new(move |_| {
        candidates.with(|candidates| match picked.get() {
            Some(protocol::ReviewSubmitTarget::ExistingAgent { agent_id })
                if candidates.iter().any(|c| c.agent_id == agent_id) =>
            {
                Some(protocol::ReviewSubmitTarget::ExistingAgent { agent_id })
            }
            Some(new @ protocol::ReviewSubmitTarget::NewAgent { .. }) => Some(new),
            _ => best_guess_recipient(candidates, focused.get().as_ref())
                .map(|agent_id| protocol::ReviewSubmitTarget::ExistingAgent { agent_id }),
        })
    });
    let target_value = Memo::new(move |_| target.get().map(|t| submit_target_value(&t)));

    let backends_state = state.clone();
    let backends_host = host_id.clone();
    let backends = Memo::new(move |_| {
        backends_state
            .host_settings_by_host
            .with(|map| map.get(&backends_host).map(|s| s.enabled_backends.clone()))
            .unwrap_or_default()
    });

    let pending_state = state.clone();
    let pending_id = review_id.clone();
    let submit_pending = Memo::new(move |_| {
        pending_state
            .review_action_pending
            .with(|map| map.get(&pending_id).is_some_and(|gate| gate.submit))
    });

    let reason = Memo::new(move |_| -> &'static str {
        let Some(review) = live.get() else {
            return "Review is loading";
        };
        if !matches!(review.status, ReviewStatus::Draft) {
            return "Review is no longer Draft";
        }
        if matches!(review.ai_reviewer.status, ReviewAiReviewerStatus::Running) {
            return "Wait for the AI reviewer to finish";
        }
        if review.comments.is_empty() {
            let pending = review
                .suggestions
                .iter()
                .any(|s| matches!(s.state, ReviewSuggestionState::Pending));
            return if pending {
                "Accept or reject the AI suggestions first, or add a comment"
            } else {
                "Add at least one comment first"
            };
        }
        if target.get().is_none() {
            return "No agent can receive this review";
        }
        if submit_pending.get() {
            return "Sending\u{2026}";
        }
        ""
    });
    let is_draft = Memo::new(move |_| {
        live.with(|r| {
            r.as_ref()
                .is_some_and(|r| matches!(r.status, ReviewStatus::Draft))
        })
    });

    let send_state = state.clone();
    let send_host = host_id.clone();
    let send_id = review_id.clone();
    let on_send = move |_| {
        if !reason.get_untracked().is_empty() {
            return;
        }
        let Some(mut target_value) = target.get_untracked() else {
            return;
        };
        if let protocol::ReviewSubmitTarget::NewAgent { instructions, .. } = &mut target_value {
            let text = new_instructions.get_untracked();
            let trimmed = text.trim();
            *instructions = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let rid = send_id.clone();
        let mut claimed = false;
        send_state.review_action_pending.update(|map| {
            let gate = map.entry(rid.clone()).or_default();
            if !gate.submit {
                gate.submit = true;
                claimed = true;
            }
        });
        let host = send_host.clone();
        log::info!(
            "review.submit.click review={rid} claimed={claimed} target={} {}",
            submit_target_value(&target_value),
            conn_diag(&send_state, &host)
        );
        if !claimed {
            return;
        }
        let target_state = send_state.clone();
        spawn_local(async move {
            match send_review_action_inner(
                &host,
                rid.clone(),
                ReviewActionPayload::Submit {
                    target: target_value,
                },
            )
            .await
            {
                Ok(()) => log::info!("review.submit.send_ok review={rid}"),
                Err(e) => {
                    log::error!("review.submit.send_err review={rid} error={e}");
                    target_state.review_action_pending.update(|map| {
                        if let Some(gate) = map.get_mut(&rid) {
                            gate.submit = false;
                            if gate.is_idle() {
                                map.remove(&rid);
                            }
                        }
                    });
                }
            }
        });
    };

    view! {
        <div class="review-send" data-test="review-send">
            <div class="review-send-row">
                <select
                    class="review-send-target"
                    data-test="review-submit-target"
                    aria-label="Send feedback to"
                    disabled=move || !is_draft.get()
                    on:change=move |ev| picked.set(parse_submit_target(&event_target_value(&ev)))
                >
                    {move || {
                        let selected = target_value.get();
                        let is_selected = |value: &str| selected.as_deref() == Some(value);
                        let agents = candidates.get();
                        let kinds = backends.get();
                        let none = selected.is_none().then(|| view! {
                            <option value="" selected=true>"Choose agent"</option>
                        });
                        let existing = agents.into_iter().map(|candidate| {
                            let name = candidate.name;
                            let value = format!("existing:{}", candidate.agent_id.0);
                            let selected = is_selected(&value);
                            view! { <option value=value selected=selected>{name}</option> }
                        }).collect::<Vec<_>>();
                        let new = (!kinds.is_empty()).then(|| view! {
                            <optgroup label="New agent">
                                {kinds.into_iter().map(|kind| {
                                    let label = backend_kind_label(kind);
                                    let value = format!("new:{label}");
                                    let selected = is_selected(&value);
                                    view! {
                                        <option value=value selected=selected>
                                            {format!("New {label} agent")}
                                        </option>
                                    }
                                }).collect::<Vec<_>>()}
                            </optgroup>
                        });
                        view! { {none} {existing} {new} }
                    }}
                </select>
                <button
                    class="review-btn primary review-submit-btn"
                    data-test="review-send-btn"
                    disabled=move || !reason.get().is_empty()
                    title=move || reason.get()
                    on:click=on_send
                >
                    {move || if submit_pending.get() { "Sending\u{2026}" } else { "Send" }}
                </button>
            </div>
            {move || {
                let is_new = !compact
                    && matches!(target.get(), Some(protocol::ReviewSubmitTarget::NewAgent { .. }));
                is_new.then(|| {
                    let instructions_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
                    autosize_textarea(instructions_ref, new_instructions);
                    view! {
                        <textarea
                            node_ref=instructions_ref
                            class="review-submit-instructions"
                            data-test="review-submit-instructions"
                            placeholder="Instructions for the new agent (optional)"
                            prop:value=move || new_instructions.get()
                            on:input=move |ev| new_instructions.set(event_target_value(&ev))
                        />
                    }
                })
            }}
        </div>
    }
}

fn submit_target_value(target: &protocol::ReviewSubmitTarget) -> String {
    match target {
        protocol::ReviewSubmitTarget::ExistingAgent { agent_id } => {
            format!("existing:{}", agent_id.0)
        }
        protocol::ReviewSubmitTarget::NewAgent { backend_kind, .. } => {
            format!("new:{}", backend_kind_label(*backend_kind))
        }
    }
}

fn backend_kind_label(kind: BackendKind) -> &'static str {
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

/// Translate a submit-target picker option value into a `ReviewSubmitTarget`.
/// `None` ⇒ no concrete target selected ("Choose where to send…"). This is
/// the single place that constructs the still-settling `ReviewSubmitTarget`
/// shape, so a protocol change only has to be reconciled here.
fn parse_submit_target(value: &str) -> Option<protocol::ReviewSubmitTarget> {
    if let Some(id) = value.strip_prefix("existing:") {
        Some(protocol::ReviewSubmitTarget::ExistingAgent {
            agent_id: protocol::AgentId(id.to_owned()),
        })
    } else if let Some(label) = value.strip_prefix("new:") {
        parse_backend_kind(label).map(|backend_kind| protocol::ReviewSubmitTarget::NewAgent {
            backend_kind,
            cost_hint: None,
            custom_agent_id: None,
            name: None,
            instructions: None,
        })
    } else {
        None
    }
}

/// A deliverable review recipient: its id, display name, and creation time.
#[derive(Clone, PartialEq)]
struct RecipientCandidate {
    agent_id: protocol::AgentId,
    name: String,
    created_at_ms: u64,
}

/// Live same-project agents on `host_id` for `project_id` — the deliverable
/// review submit targets. "Live" excludes agents with a fatal error
/// (terminated); the server-owned `review_recipient` flag admits only agents
/// the server accepts feedback for, so the picker never offers reviewers or
/// team, swarm, workflow, or provider-native sub-agents. The review's own
/// origin is intentionally never consulted: project-scoped reviews use a
/// synthetic, non-deliverable origin.
fn review_recipients(
    agents: &[AgentInfo],
    host_id: &str,
    project_id: &ProjectId,
) -> Vec<RecipientCandidate> {
    agents
        .iter()
        .filter(|a| {
            a.host_id == host_id
                && a.project_id.as_ref() == Some(project_id)
                && a.fatal_error.is_none()
                && a.review_recipient
        })
        .map(|a| RecipientCandidate {
            agent_id: a.agent_id.clone(),
            name: if a.name.is_empty() {
                let short: String = a.agent_id.0.chars().take(8).collect();
                format!("agent {short}")
            } else {
                a.name.clone()
            },
            created_at_ms: a.created_at_ms,
        })
        .collect()
}

/// The recipient a review most plausibly belongs to: the focused chat when it
/// can receive the review, otherwise the newest eligible agent.
fn best_guess_recipient(
    candidates: &[RecipientCandidate],
    focused: Option<&protocol::AgentId>,
) -> Option<protocol::AgentId> {
    focused
        .filter(|id| candidates.iter().any(|c| c.agent_id == **id))
        .cloned()
        .or_else(|| {
            candidates
                .iter()
                .max_by_key(|c| c.created_at_ms)
                .map(|c| c.agent_id.clone())
        })
}

fn parse_backend_kind(s: &str) -> Option<BackendKind> {
    match s {
        "Tycode" => Some(BackendKind::Tycode),
        "Kiro" => Some(BackendKind::Kiro),
        "Claude" => Some(BackendKind::Claude),
        "Codex" => Some(BackendKind::Codex),
        "Antigravity" => Some(BackendKind::Antigravity),
        "Hermes" => Some(BackendKind::Hermes),
        "Grok" => Some(BackendKind::Grok),
        "IBM Bob" => Some(BackendKind::Bob),
        "OpenCode" => Some(BackendKind::Opencode),
        "Muse" => Some(BackendKind::Muse),
        _ => None,
    }
}

fn parse_cost_hint(s: &str) -> Option<protocol::SpawnCostHint> {
    match s {
        "low" => Some(protocol::SpawnCostHint::Low),
        "medium" => Some(protocol::SpawnCostHint::Medium),
        "high" => Some(protocol::SpawnCostHint::High),
        _ => None,
    }
}

pub(crate) async fn send_review_action_inner(
    host_id: &str,
    review_id: protocol::ReviewId,
    payload: ReviewActionPayload,
) -> Result<(), String> {
    let stream = StreamPath(format!("/review/{}", review_id.0));
    send_frame(host_id, stream, FrameKind::ReviewAction, &payload).await
}

/// Short string describing the current connection state for diagnostics.
/// Format: `conn=<connected|connecting|disconnected|error> has_host_stream=<bool>`
fn conn_diag(state: &AppState, host_id: &str) -> String {
    let status = state
        .connection_statuses
        .with_untracked(|m| m.get(host_id).cloned());
    let label = match status {
        Some(crate::state::ConnectionStatus::Connected) => "connected",
        Some(crate::state::ConnectionStatus::Connecting) => "connecting",
        Some(crate::state::ConnectionStatus::Reconnecting { .. }) => "reconnecting",
        Some(crate::state::ConnectionStatus::Disconnected) => "disconnected",
        Some(crate::state::ConnectionStatus::Error(_)) => "error",
        None => "unknown",
    };
    let has_stream = state
        .host_streams
        .with_untracked(|m| m.contains_key(host_id));
    format!("conn={label} has_host_stream={has_stream}")
}

/// Fire a `ReviewAction` and clear the corresponding per-target gate on
/// local send failure (so the buttons re-enable). On success the gate
/// remains set until dispatch sees the matching server echo or error.
pub(crate) async fn send_review_action_with_failure_clear(
    state: AppState,
    host_id: &str,
    review_id: protocol::ReviewId,
    payload: ReviewActionPayload,
    target: ReviewActionTarget,
) {
    let target_label = target_label(&target);
    match send_review_action_inner(host_id, review_id.clone(), payload).await {
        Ok(()) => {
            log::info!("review.action.send_ok review={review_id} target={target_label}");
        }
        Err(e) => {
            log::error!(
                "review.action.send_err review={review_id} target={target_label} error={e}"
            );
            state.review_action_target_pending.update(|set| {
                set.remove(&(review_id.clone(), target));
            });
            log::info!(
                "review.action.local_target_gate_clear review={review_id} target={target_label} reason=send_err"
            );
        }
    }
}

fn target_label(target: &ReviewActionTarget) -> &'static str {
    match target {
        ReviewActionTarget::AddComment => "add_comment",
        ReviewActionTarget::UpdateComment(_) => "update_comment",
        ReviewActionTarget::DeleteComment(_) => "delete_comment",
        ReviewActionTarget::AcceptSuggestion(_) => "accept_suggestion",
        ReviewActionTarget::RejectSuggestion(_) => "reject_suggestion",
    }
}

/// Atomic re-entry guard for action handlers. Returns `true` if the
/// caller should proceed (gate was newly set), `false` if a request for
/// this exact `(review_id, target)` is already in flight.
///
/// Synchronous JS event dispatch can fire multiple `on:click` handlers
/// before Leptos flushes the reactive `disabled` attribute to the DOM,
/// so the visual disable alone does not prevent re-entry — handlers
/// must check this guard before sending.
pub(crate) fn try_claim_review_action(
    state: &AppState,
    review_id: &protocol::ReviewId,
    target: &ReviewActionTarget,
) -> bool {
    let mut claimed = false;
    state.review_action_target_pending.update(|set| {
        claimed = set.insert((review_id.clone(), target.clone()));
    });
    log::info!(
        "review.action.claim review={} target={} claimed={}",
        review_id,
        target_label(target),
        claimed
    );
    claimed
}

/// The single active workspace Draft summary for a project, if present.
/// The server emits exactly one active summary per project with
/// `ReviewSummaryScope::Workspace`, spanning every root. Legacy root-scoped
/// summaries are never active and are ignored. Submitted/Consumed/Cancelled
/// records are filtered out — only an actively editable Draft is a review
/// surface.
pub(crate) fn pick_workspace_draft(summaries: &[ReviewSummary]) -> Option<&ReviewSummary> {
    summaries
        .iter()
        .filter(|s| {
            matches!(s.scope, ReviewSummaryScope::Workspace)
                && matches!(s.status, ReviewStatus::Draft)
        })
        .max_by_key(|s| s.updated_at_ms)
}

/// First root with an unstaged change (modified-but-unstaged or untracked)
/// for `project_id`, or `None` when nothing is reviewable. Reviews track
/// `Unstaged`, so a staged-only root is skipped — it would open an empty
/// review surface.
fn review_root_for_project(
    state: &AppState,
    project_id: &protocol::ProjectId,
) -> Option<protocol::ProjectRootPath> {
    state.git_status.with_untracked(|m| {
        m.get(project_id)?
            .iter()
            .find_map(|r| root_has_reviewable_changes(r).then(|| r.root.clone()))
    })
}

/// Whether a root carries changes an always-on (`Unstaged`) review would
/// cover: any file that is modified-but-unstaged or untracked. Staged-only
/// files do not count — they are not part of the active inline review.
fn root_has_reviewable_changes(root: &protocol::ProjectRootGitStatus) -> bool {
    root.files
        .iter()
        .any(|f| f.unstaged.is_some() || f.untracked)
}

/// Open (or focus) the whole-root unstaged diff surface for an explicit
/// `(host, project, root)` — the review surface for *that exact* root.
///
/// An active review covers a root's unstaged changes, so this opens the
/// whole-root diff (empty `path` ⇒ all files) at
/// [`ProjectDiffScope::Unstaged`], not a single file: every changed file
/// in the review must be able to display and accept comments. The empty path
/// is the established "all files" convention `DiffView` already renders and
/// is requested with `ProjectReadDiff { path: None }`.
///
/// The scope is deliberately `Unstaged` (index↔worktree): the server anchors
/// active review diffs and validates comment anchors against `Unstaged`. A
/// `Staged` or `Uncommitted` tab would show line numbers that don't line up
/// with the review's anchors, so `ReviewableDiffView` only binds review
/// affordances on `Unstaged` tabs.
///
/// Unlike [`open_changed_diff_for_project`], the caller picks the root, so a
/// multi-root project opens the clicked root (e.g. the git panel's per-root
/// review hub) rather than the first dirty one.
pub fn open_changed_diff_for_root(
    state: &AppState,
    host_id: &str,
    project_id: &protocol::ProjectId,
    root: &protocol::ProjectRootPath,
) {
    let scope = ProjectDiffScope::Unstaged;
    // Empty path ⇒ all files in the root (the whole-root unstaged surface).
    let path = String::new();

    let label = format!("Review: {}", root_display_name(root));
    state.open_tab(
        TabContent::Diff {
            host_id: host_id.to_owned(),
            project_id: project_id.clone(),
            root: root.clone(),
            scope,
            revision: protocol::ProjectDiffRevision::WorkingTree,
            path: path.clone(),
        },
        label,
        true,
    );

    // Seed a pending DiffViewState and request the whole-root diff.
    let context_mode = state.diff_context_mode.get_untracked();
    let key = crate::state::DiffKey::new(host_id, project_id.clone(), root.clone(), scope, path);
    state.diff_contents.update(|diffs| {
        let previous = diffs.get(&key);
        // `None` path ⇒ all files; dispatch keys the response back to the
        // empty-path entry.
        let next = DiffViewState::for_request(previous, root.clone(), scope, None, context_mode);
        diffs.insert(key, next);
    });
    let stream = StreamPath(format!("/project/{}", project_id.0));
    let host = host_id.to_owned();
    let root = root.clone();
    spawn_local(async move {
        let payload = ProjectReadDiffPayload {
            request_id: None,
            root,
            scope,
            revision: protocol::ProjectDiffRevision::WorkingTree,
            path: None,
            context_mode,
            out_of_band: false,
        };
        if let Err(e) = send_frame(&host, stream, FrameKind::ProjectReadDiff, &payload).await {
            log::error!("failed to send ProjectReadDiff for review surface: {e}");
        }
    });
}

/// Open (or focus) the compact review-comments surface for the project's
/// single workspace draft review: snippets around each human comment,
/// accepted AI comment, and pending AI suggestion — not the full diff —
/// grouped by root. Source-aware navigation opens the corresponding staged
/// diff, unstaged diff, or regular file.
pub fn open_comments_for_project(
    state: &AppState,
    host_id: &str,
    project_id: &protocol::ProjectId,
) {
    state.open_tab(
        TabContent::Comments {
            host_id: host_id.to_owned(),
            project_id: project_id.clone(),
        },
        "Review comments".to_owned(),
        true,
    );
}

/// One reviewable entry in the comments surface: a distinct anchored
/// location that has at least one comment or pending suggestion, with a
/// human-readable label. The diff snippet is computed *reactively in the row*
/// from `state.diff_contents`, not captured here — the path-scoped diff fetch
/// is async, so a captured snippet would render stale (empty) and never update
/// when the response lands under the same `<For>` key.
#[derive(Clone, Debug, PartialEq)]
struct CommentSurfaceEntry {
    location: ReviewLocation,
    /// Stable `<For>` key. Includes the review id so a different draft for the
    /// same path/anchor forces a fresh row instead of reusing one bound to the
    /// old review; the snippet itself updates reactively without a key change.
    key: String,
    label: String,
}

#[derive(Clone, Debug, PartialEq)]
struct SnippetLine {
    marker: char,
    number: Option<u32>,
    text: String,
}

fn snippet_marker(kind: ProjectGitDiffLineKind) -> char {
    match kind {
        ProjectGitDiffLineKind::Added => '+',
        ProjectGitDiffLineKind::Removed => '-',
        ProjectGitDiffLineKind::Context => ' ',
    }
}

fn snippet_line(line: &protocol::ProjectGitDiffLine, anchor: &ReviewAnchor) -> SnippetLine {
    let number = match (&line.kind, anchor) {
        (ProjectGitDiffLineKind::Removed, _)
        | (
            ProjectGitDiffLineKind::Context,
            ReviewAnchor::LineRange {
                side: ReviewDiffSide::Old,
                ..
            },
        ) => line.old_line_number,
        _ => line.new_line_number,
    };
    SnippetLine {
        marker: snippet_marker(line.kind),
        number,
        text: line.text.clone(),
    }
}

fn render_snippet_line(line: SnippetLine) -> impl IntoView {
    let class = match line.marker {
        '+' => "review-snippet-line added",
        '-' => "review-snippet-line removed",
        _ => "review-snippet-line context",
    };
    view! {
        <div class=class>
            <span class="review-snippet-num">{line.number}</span>
            <span class="review-snippet-marker">{line.marker.to_string()}</span>
            <span class="review-snippet-text">{line.text}</span>
        </div>
    }
}

pub(crate) fn sent_review(
    feedback: protocol::ReviewFeedback,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let open = Callback::new(move |location: ReviewLocation| {
        let Some(owner) = agent_ref.get_untracked() else {
            crate::components::header::report_user_error(
                "This chat has no host for the reviewed file.",
            );
            return;
        };
        open_review_location(&state, &owner.host_id, &feedback.project_id, &location);
    });
    use std::collections::{HashMap, HashSet};
    let mut paths = HashMap::<String, HashMap<_, HashSet<_>>>::new();
    for comment in &feedback.comments {
        let location = &comment.location;
        paths
            .entry(location.relative_path.clone())
            .or_default()
            .entry(location.root.clone())
            .or_default()
            .insert(location.target.label());
    }
    let comments = feedback
        .comments
        .into_iter()
        .map(|comment| {
            let location = &comment.location;
            let roots = &paths[&location.relative_path];
            let mixed = roots[&location.root].len() > 1;
            let mut path = protocol::visible_file_path(&location.relative_path);
            if roots.len() > 1 {
                let mut name = root_display_name(&location.root);
                if roots
                    .keys()
                    .any(|other| other != &location.root && root_display_name(other) == name)
                {
                    name = location.root.0.clone();
                }
                path = format!("{}/{path}", protocol::visible_file_path(&name));
            }
            sent_comment(comment, path, mixed, open)
        })
        .collect_view();
    view! {
        <div class="sent-review">
            {feedback.instructions.map(|text| view! { <div class="sent-review-note" dir="auto">{text}</div> })}
            {comments}
        </div>
    }
}

fn sent_comment(
    comment: protocol::ReviewFeedbackComment,
    path: String,
    mixed: bool,
    open: Callback<ReviewLocation>,
) -> impl IntoView {
    let protocol::ReviewFeedbackComment {
        location,
        body,
        excerpt,
    } = comment;
    let range = match &location.anchor {
        ReviewAnchor::File => None,
        ReviewAnchor::Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            ..
        } => Some(format!("-{old_start},{old_count} +{new_start},{new_count}")),
        ReviewAnchor::LineRange {
            side,
            start_line,
            end_line,
        } => {
            let prefix = if *side == ReviewDiffSide::Old {
                "old "
            } else {
                ""
            };
            Some(if start_line == end_line {
                format!("{prefix}{start_line}")
            } else {
                format!("{prefix}{start_line}–{end_line}")
            })
        }
    };
    let is_file = matches!(location.target, protocol::ReviewTarget::RegularFile { .. });
    let source = if is_file { "file" } else { "diff" };
    let mut label = anchor_label_for_path(&location, &path);
    let revision = match &location.target {
        protocol::ReviewTarget::CommittedDiff { base_oid, tip_oid } => {
            use crate::components::git_panel::short_oid;
            let range = format!("{}…{}", short_oid(base_oid), short_oid(tip_oid));
            label.push_str(&format!(" · {range}"));
            Some(range)
        }
        _ if mixed => Some(location.target.label().to_owned()),
        _ => None,
    };
    let title = format!(
        "Open {label} · {}",
        protocol::visible_file_path(&location.root.0)
    );
    let toggle_label = format!("Reviewed {source} for {label}");
    let anchor = location.anchor.clone();
    let expanded = RwSignal::new(false);
    let has_excerpt = !excerpt.is_empty();
    let lines = StoredValue::new(excerpt);
    let copied = RwSignal::new(false);
    let copy = move |_| {
        copied.set(false);
        let text = lines.with_value(|lines| {
            let mut text = String::new();
            for line in lines {
                if !is_file {
                    text.push(snippet_marker(line.kind));
                }
                text.push_str(&line.text);
                text.push('\n');
            }
            text
        });
        spawn_local(async move {
            match crate::bridge::write_clipboard_text(&text).await {
                Ok(()) => {
                    copied.try_set(true);
                }
                Err(error) => crate::components::header::report_user_error(error),
            }
        });
    };
    view! {
        <div class="sent-comment">
            <div class="sent-review-note" dir="auto">{body}</div>
            <div class="sent-review-actions">
                {has_excerpt.then(|| view! {
                    <button type="button" class="sent-review-toggle"
                        aria-label=toggle_label aria-expanded=move || expanded.get().to_string()
                        title=move || if expanded.get() { "Hide excerpt" } else { "Show excerpt" }
                        on:click=move |_| { copied.set(false); expanded.update(|value| *value = !*value); }>
                        <svg viewBox="0 0 16 16" aria-hidden="true"><path d="m6 3.5 4.5 4.5L6 12.5"/></svg>
                    </button>
                })}
                <button type="button" class="sent-review-location" title=title aria-label=format!("Open {label}")
                    on:click=move |_| open.run(location.clone())>
                    <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3 1.5h6l4 4v9H3zM9 1.5v4h4"/></svg>
                    <span class="sent-review-ref">
                        <span>{path}</span>
                        {range.map(|range| view! { <span class="sent-review-range">{range}</span> })}
                        {revision.map(|revision| view! { <span>{revision}</span> })}
                    </span>
                    <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 12.5l9-9M4 3.5h8.5V12"/></svg>
                </button>
                {move || expanded.get().then(|| view! {
                    <button class="sent-review-copy" type="button" aria-label=format!("Copy reviewed {source}") on:click=copy>
                        {move || if copied.get() { "Copied" } else { "Copy" }}
                    </button>
                })}
            </div>
            {move || expanded.get().then(|| view! {
                <div class="sent-review-excerpt" tabindex="0" role="region" aria-label=format!("Reviewed {source}")>
                    <div class="sent-review-lines">
                        {lines.with_value(|lines| lines.iter().map(|line| render_snippet_line(snippet_line(line, &anchor))).collect_view())}
                    </div>
                </div>
            })}
        </div>
    }
}

const SNIPPET_CONTEXT: u32 = 2;
const SNIPPET_MAX_LINES: usize = 14;

fn anchor_label(location: &ReviewLocation) -> String {
    anchor_label_for_path(
        location,
        &protocol::visible_file_path(&location.relative_path),
    )
}

fn anchor_label_for_path(location: &ReviewLocation, relative_path: &str) -> String {
    let source = location.target.label();
    match &location.anchor {
        ReviewAnchor::File => format!("{relative_path} \u{00b7} {source}"),
        ReviewAnchor::Hunk { .. } => format!("{relative_path} \u{00b7} {source} \u{00b7} hunk"),
        ReviewAnchor::LineRange {
            side,
            start_line,
            end_line,
        } => {
            let side = match side {
                ReviewDiffSide::Old => "old",
                ReviewDiffSide::New => "new",
            };
            if start_line == end_line {
                format!("{relative_path} \u{00b7} {source} \u{00b7} {side} L{start_line}")
            } else {
                format!(
                    "{relative_path} \u{00b7} {source} \u{00b7} {side} L{start_line}\u{2013}{end_line}"
                )
            }
        }
    }
}

/// Pull the small snippet of diff lines around `anchor` from already-loaded
/// project diff files (`state.diff_contents`), NOT from `review.diffs` — the
/// comments surface subscribes lightweight, so the review record carries no
/// diffs. Empty when the file isn't loaded yet, the anchor is file-level, the
/// file is binary, or the anchored range no longer maps to any diff line.
fn snippet_for_anchor(
    files: &[protocol::ProjectGitDiffFile],
    relative_path: &str,
    anchor: &ReviewAnchor,
) -> Vec<SnippetLine> {
    let Some(file) = files.iter().find(|f| f.relative_path == relative_path) else {
        return Vec::new();
    };

    let to_snippet = |line: &protocol::ProjectGitDiffLine| snippet_line(line, anchor);

    match anchor {
        ReviewAnchor::File => Vec::new(),
        // Bound the allocation: take at most `SNIPPET_MAX_LINES` before
        // collecting rather than collecting a whole hunk then truncating.
        ReviewAnchor::Hunk { hunk_id, .. } => file
            .hunks
            .iter()
            .find(|h| &h.hunk_id == hunk_id)
            .map(|h| {
                h.lines
                    .iter()
                    .take(SNIPPET_MAX_LINES)
                    .map(to_snippet)
                    .collect()
            })
            .unwrap_or_default(),
        ReviewAnchor::LineRange {
            side,
            start_line,
            end_line,
        } => {
            let lo = start_line.saturating_sub(SNIPPET_CONTEXT);
            let hi = end_line.saturating_add(SNIPPET_CONTEXT);
            let selected_number = |line: &protocol::ProjectGitDiffLine| match side {
                ReviewDiffSide::Old => line.old_line_number,
                ReviewDiffSide::New => line.new_line_number,
            };
            let in_window = |line: &protocol::ProjectGitDiffLine| matches!(selected_number(line), Some(n) if n >= lo && n <= hi);
            // A change line that carries no selected-side number — i.e. the
            // opposite side of a replacement (a `-` line when anchoring on New,
            // a `+` line when anchoring on Old). These have no selected-side
            // number to fall in the window, so they must be pulled in by
            // adjacency rather than by number.
            let opposite_change = |line: &protocol::ProjectGitDiffLine| {
                selected_number(line).is_none()
                    && !matches!(line.kind, ProjectGitDiffLineKind::Context)
            };
            // Include the positional span between the first and last in-window
            // line in each hunk, then extend it over directly-adjacent
            // opposite-side change lines so a top-of-hunk replacement like
            // `-old` / `+new` anchored on New L1 keeps its `-old` line even
            // with no preceding context. Bounded to `SNIPPET_MAX_LINES`.
            let mut out: Vec<SnippetLine> = Vec::new();
            for hunk in &file.hunks {
                let Some(mut first) = hunk.lines.iter().position(&in_window) else {
                    continue;
                };
                let mut last = hunk.lines.iter().rposition(&in_window).unwrap_or(first);
                while first > 0 && opposite_change(&hunk.lines[first - 1]) {
                    first -= 1;
                }
                while last + 1 < hunk.lines.len() && opposite_change(&hunk.lines[last + 1]) {
                    last += 1;
                }
                for line in &hunk.lines[first..=last] {
                    out.push(to_snippet(line));
                    if out.len() >= SNIPPET_MAX_LINES {
                        return out;
                    }
                }
            }
            out
        }
    }
}

fn snippet_for_file_snapshot(review: &Review, location: &ReviewLocation) -> Vec<SnippetLine> {
    let protocol::ReviewTarget::RegularFile { revision } = &location.target else {
        return Vec::new();
    };
    let Some(snapshot) = review.file_snapshots.iter().find(|snapshot| {
        snapshot.root == location.root
            && snapshot.relative_path == location.relative_path
            && snapshot.revision == *revision
    }) else {
        return Vec::new();
    };
    let ReviewAnchor::LineRange {
        start_line,
        end_line,
        ..
    } = &location.anchor
    else {
        return Vec::new();
    };
    let lo = start_line.saturating_sub(SNIPPET_CONTEXT).max(1);
    let hi = end_line.saturating_add(SNIPPET_CONTEXT);
    (lo..=hi)
        .filter_map(|number| {
            snapshot
                .lines
                .get(number.saturating_sub(1) as usize)
                .map(|text| SnippetLine {
                    marker: ' ',
                    number: Some(number),
                    text: text.clone(),
                })
        })
        .take(SNIPPET_MAX_LINES)
        .collect()
}

fn open_review_location(
    state: &AppState,
    host_id: &str,
    project_id: &ProjectId,
    location: &ReviewLocation,
) {
    let line = match &location.anchor {
        ReviewAnchor::File => None,
        ReviewAnchor::LineRange {
            side, start_line, ..
        } => Some((*side, *start_line)),
        ReviewAnchor::Hunk {
            old_start,
            new_count: 0,
            ..
        } => Some((ReviewDiffSide::Old, *old_start)),
        ReviewAnchor::Hunk { new_start, .. } => Some((ReviewDiffSide::New, *new_start)),
    };
    let Some((scope, revision)) = diff_surface_for_target(&location.target) else {
        crate::actions::open_project_path_for_navigation(
            state,
            host_id.to_owned(),
            project_id.clone(),
            protocol::ProjectPath {
                root: location.root.clone(),
                relative_path: location.relative_path.clone(),
            },
            line.map(|(_, number)| crate::state::PendingFileNavigation::Line(number)),
        );
        return;
    };
    let path = location.relative_path.clone();
    let tab = state.open_tab(
        TabContent::Diff {
            host_id: host_id.to_owned(),
            project_id: project_id.clone(),
            root: location.root.clone(),
            scope,
            revision: revision.clone(),
            path: path.clone(),
        },
        match &revision {
            protocol::ProjectDiffRevision::CommittedRange { .. } => {
                crate::components::git_panel::diff_label(&location.root, &path, &revision)
            }
            protocol::ProjectDiffRevision::WorkingTree => format!(
                "{} ({})",
                protocol::visible_file_path(&path),
                location.target.label()
            ),
        },
        true,
    );
    let key = DiffKey::with_revision(
        host_id,
        project_id.clone(),
        location.root.clone(),
        scope,
        revision,
        path,
    );
    crate::components::git_panel::request_diff(state, key);
    state.pending_diff_line.set(
        tab.zip(line)
            .map(|(tab, (side, number))| (tab, side, number)),
    );
}

/// Numeric sort key for a comment-surface entry: group by file, then by
/// anchor side, then by line range. Avoids the lexicographic ordering of the
/// Debug-string entry key (which would sort line 10 before line 2).
fn anchor_sort_key(location: &ReviewLocation) -> (String, u8, u32, u32) {
    let (rank, start, end) = match &location.anchor {
        ReviewAnchor::File => (0u8, 0u32, 0u32),
        ReviewAnchor::Hunk {
            new_start,
            old_start,
            ..
        } => (1, *new_start, *old_start),
        ReviewAnchor::LineRange {
            side,
            start_line,
            end_line,
        } => {
            let rank = match side {
                ReviewDiffSide::Old => 2,
                ReviewDiffSide::New => 3,
            };
            (rank, *start_line, *end_line)
        }
    };
    (location.relative_path.clone(), rank, start, end)
}

/// Resolve the project diff files that cover `relative_path` from the project
/// diff cache: prefer a per-file entry, else fall back to the whole-root entry
/// (which the full diff view shares). Empty when neither is loaded yet.
/// The project diff surface a review target renders on: its scope and the
/// revision it is pinned to. Regular files have no diff surface.
pub(crate) fn diff_surface_for_target(
    target: &protocol::ReviewTarget,
) -> Option<(ProjectDiffScope, protocol::ProjectDiffRevision)> {
    match target {
        protocol::ReviewTarget::UnstagedDiff => Some((
            ProjectDiffScope::Unstaged,
            protocol::ProjectDiffRevision::WorkingTree,
        )),
        protocol::ReviewTarget::StagedDiff => Some((
            ProjectDiffScope::Staged,
            protocol::ProjectDiffRevision::WorkingTree,
        )),
        protocol::ReviewTarget::CommittedDiff { base_oid, tip_oid } => Some((
            ProjectDiffScope::Uncommitted,
            protocol::ProjectDiffRevision::CommittedRange {
                base_oid: base_oid.clone(),
                tip_oid: tip_oid.clone(),
            },
        )),
        protocol::ReviewTarget::RegularFile { .. } => None,
    }
}

fn resolve_diff_files(
    diffs: &std::collections::HashMap<DiffKey, DiffViewState>,
    host_id: &str,
    project_id: &ProjectId,
    root: &ProjectRootPath,
    relative_path: &str,
    scope: ProjectDiffScope,
    revision: &protocol::ProjectDiffRevision,
) -> Vec<protocol::ProjectGitDiffFile> {
    let per_file = DiffKey::with_revision(
        host_id,
        project_id.clone(),
        root.clone(),
        scope,
        revision.clone(),
        relative_path,
    );
    if let Some(entry) = diffs.get(&per_file) {
        return entry.files.clone();
    }
    let whole_root = DiffKey::with_revision(
        host_id,
        project_id.clone(),
        root.clone(),
        scope,
        revision.clone(),
        "",
    );
    diffs
        .get(&whole_root)
        .map(|entry| entry.files.clone())
        .unwrap_or_default()
}

/// Whether the unstaged diff for `relative_path` is already represented in the
/// project diff cache — either a per-file entry or the shared whole-root entry.
/// Used to avoid re-fetching a file the diff view already loaded.
fn file_diff_cached(
    diffs: &std::collections::HashMap<DiffKey, DiffViewState>,
    host_id: &str,
    project_id: &ProjectId,
    root: &ProjectRootPath,
    relative_path: &str,
    scope: ProjectDiffScope,
    revision: &protocol::ProjectDiffRevision,
) -> bool {
    let per_file = DiffKey::with_revision(
        host_id,
        project_id.clone(),
        root.clone(),
        scope,
        revision.clone(),
        relative_path,
    );
    let whole_root = DiffKey::with_revision(
        host_id,
        project_id.clone(),
        root.clone(),
        scope,
        revision.clone(),
        "",
    );
    diffs.contains_key(&per_file) || diffs.contains_key(&whole_root)
}

/// Compact, comments-first surface for the project's single workspace draft
/// review, grouped by root.
///
/// Shows only the regions that carry feedback — each human comment, accepted
/// AI comment, and pending AI suggestion — as a small snippet plus its
/// thread, instead of the whole diff. One review spans every root, so entries
/// are grouped under per-root headers; global and per-root controls open a
/// real commented source rather than guessing a diff scope. Rejected
/// suggestions are excluded from the entry list (they
/// stay reachable under each thread's existing "N rejected" toggle). An empty
/// state covers the no-feedback case.
///
/// It reads and threads feedback only. The draft's write controls — the AI
/// reviewer, the submit target, and Clear — live on the git panel's review
/// card, next to the working tree they act on.
#[component]
pub fn ReviewCommentsSurface(host_id: String, project_id: ProjectId) -> impl IntoView {
    let state = expect_context::<AppState>();

    // Resolve the project's single workspace draft review id. Start from the
    // Draft summary (cheap, arrives first), but if we hold the full record
    // require *its* live status to still be Draft: a live `StatusChanged`
    // updates `state.reviews` before `review_summaries` refreshes, so trusting
    // a stale Draft summary alone would keep the comments surface bound to an
    // already-submitted review. Mirrors `ReviewableDiffView`'s guard.
    let draft_state = state.clone();
    let draft_host = host_id.clone();
    let draft_project = project_id.clone();
    let draft: Memo<Option<(String, ReviewId)>> = Memo::new(move |_| {
        let id = draft_state.review_summaries.with(|m| {
            m.get(&draft_project)
                .and_then(|sums| pick_workspace_draft(sums).map(|s| s.id.clone()))
        })?;
        let live_non_draft = draft_state.reviews.with(|r| {
            r.get(&id)
                .map(|rev| !matches!(rev.status, ReviewStatus::Draft))
                .unwrap_or(false)
        });
        if live_non_draft {
            return None;
        }
        Some((draft_host.clone(), id))
    });

    // Keep the draft subscribed so comments/suggestions/diffs are available.
    subscribe_review_reactive(&state, draft);

    let is_draft: Memo<bool> = Memo::new(move |_| draft.get().is_some());

    // A composer signal is required by `ThreadRegionFiltered`, but this
    // surface has no drag-to-comment gutter, so it never opens.
    let composer: RwSignal<Option<ComposerState>> = RwSignal::new(None);

    // Distinct (root, file) pairs that carry feedback (comments or pending
    // suggestions) across all roots. Drives the per-file diff fetch below.
    let files_state = state.clone();
    let commented_files: Memo<Vec<(ProjectRootPath, String, protocol::ReviewTarget)>> =
        Memo::new(move |_| {
            let Some((_, rid)) = draft.get() else {
                return Vec::new();
            };
            files_state.reviews.with(|map| {
                let Some(review) = map.get(&rid) else {
                    return Vec::new();
                };
                let mut seen: std::collections::HashSet<(
                    ProjectRootPath,
                    String,
                    protocol::ReviewTarget,
                )> = std::collections::HashSet::new();
                let mut files = Vec::new();
                let comment_files = review.comments.iter().map(|c| &c.location);
                let suggestion_files = review
                    .suggestions
                    .iter()
                    .filter(|s| matches!(s.state, ReviewSuggestionState::Pending))
                    .map(|s| &s.location);
                for loc in comment_files.chain(suggestion_files) {
                    let pair = (
                        loc.root.clone(),
                        loc.relative_path.clone(),
                        loc.target.clone(),
                    );
                    if seen.insert(pair.clone()) {
                        files.push(pair);
                    }
                }
                files
            })
        });

    // Fetch the unstaged diff for each commented (root, file) not already in
    // the project diff cache (per-file or shared whole-root). Lightweight:
    // only commented files, Hunks context. Snippets render reactively from
    // `state.diff_contents` once these responses land. `requested` dedupes so
    // a file is fetched at most once per surface mount.
    {
        let fetch_state = state.clone();
        let fetch_host = host_id.clone();
        let fetch_pid = project_id.clone();
        let requested: StoredValue<
            std::collections::HashSet<(
                ProjectRootPath,
                String,
                ProjectDiffScope,
                protocol::ProjectDiffRevision,
            )>,
            LocalStorage,
        > = StoredValue::new_local(std::collections::HashSet::new());
        Effect::new(move |_| {
            for (root, path, target) in commented_files.get() {
                let Some((scope, revision)) = diff_surface_for_target(&target) else {
                    continue;
                };
                let cached = fetch_state.diff_contents.with_untracked(|diffs| {
                    file_diff_cached(
                        diffs,
                        &fetch_host,
                        &fetch_pid,
                        &root,
                        &path,
                        scope,
                        &revision,
                    )
                });
                let pair = (root.clone(), path.clone(), scope, revision.clone());
                if cached || requested.with_value(|set| set.contains(&pair)) {
                    continue;
                }
                requested.update_value(|set| {
                    set.insert(pair.clone());
                });
                let key = DiffKey::with_revision(
                    fetch_host.clone(),
                    fetch_pid.clone(),
                    root.clone(),
                    scope,
                    revision.clone(),
                    path.clone(),
                );
                fetch_state.diff_contents.update(|diffs| {
                    let previous = diffs.get(&key);
                    let next = DiffViewState::for_request(
                        previous,
                        root.clone(),
                        scope,
                        Some(path.clone()),
                        DiffContextMode::Hunks,
                    );
                    diffs.insert(key, next);
                });
                let stream = StreamPath(format!("/project/{}", fetch_pid.0));
                let host = fetch_host.clone();
                let payload = ProjectReadDiffPayload {
                    request_id: None,
                    root: root.clone(),
                    scope,
                    revision,
                    path: Some(path.clone()),
                    context_mode: DiffContextMode::Hunks,
                    out_of_band: false,
                };
                spawn_local(async move {
                    if let Err(e) =
                        send_frame(&host, stream, FrameKind::ProjectReadDiff, &payload).await
                    {
                        log::error!("review.comments.read_diff.err path={path} error={e}");
                    }
                });
            }
        });
    }

    // Distinct anchored locations carrying feedback, grouped by root. Depends
    // only on `state.reviews` + the draft id: the entry *set* changes when
    // comments or pending suggestions are added/removed, not when diffs
    // arrive. Each row then computes its snippet reactively from
    // `state.diff_contents`, so the async path-scoped diff fetch fills the
    // snippet in without changing the entry set or the `<For>` key. Comments
    // (human + accepted-AI) and pending suggestions define the set; rejected
    // suggestions are excluded.
    let entries_state = state.clone();
    let groups: Memo<Vec<(ProjectRootPath, Vec<CommentSurfaceEntry>)>> = Memo::new(move |_| {
        let Some((_, rid)) = draft.get() else {
            return Vec::new();
        };
        let mut entries: Vec<CommentSurfaceEntry> = entries_state.reviews.with(|map| {
            let Some(review) = map.get(&rid) else {
                return Vec::new();
            };
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut entries = Vec::new();
            let comment_locs = review.comments.iter().map(|c| &c.location);
            let suggestion_locs = review
                .suggestions
                .iter()
                .filter(|s| matches!(s.state, ReviewSuggestionState::Pending))
                .map(|s| &s.location);
            for loc in comment_locs.chain(suggestion_locs) {
                // Key includes the review id and root so a different draft, or
                // the same path/anchor in another root, forces a fresh row
                // rather than reusing one bound to the old review/root.
                let key = format!(
                    "{}|{}|{}|{:?}|{:?}",
                    rid.0, loc.root.0, loc.relative_path, loc.target, loc.anchor
                );
                if seen.insert(key.clone()) {
                    entries.push(CommentSurfaceEntry {
                        label: anchor_label(loc),
                        key,
                        location: loc.clone(),
                    });
                }
            }
            entries
        });
        // Stable order: by root, then by file/anchor within the root.
        entries.sort_by(|a, b| {
            a.location
                .root
                .0
                .cmp(&b.location.root.0)
                .then_with(|| anchor_sort_key(&a.location).cmp(&anchor_sort_key(&b.location)))
        });
        let mut groups: Vec<(ProjectRootPath, Vec<CommentSurfaceEntry>)> = Vec::new();
        for entry in entries {
            let root = entry.location.root.clone();
            match groups.last_mut() {
                Some((r, items)) if *r == root => items.push(entry),
                _ => groups.push((root, vec![entry])),
            }
        }
        groups
    });

    let has_entries = Memo::new(move |_| !groups.get().is_empty());

    let controls_state = state.clone();
    let controls_target = Memo::new(move |_| {
        let target = draft.get()?;
        controls_state
            .reviews
            .with(|reviews| reviews.contains_key(&target.1))
            .then_some(target)
    });
    let changes_state = state.clone();
    let changes_project = project_id.clone();
    let can_run_ai = Memo::new(move |_| {
        changes_state.git_status.with(|statuses| {
            statuses
                .get(&changes_project)
                .is_some_and(|roots| roots.iter().any(root_has_reviewable_changes))
        })
    });
    let send_pid = project_id.clone();
    let rounds_state = state.clone();
    let review_with_rounds = Memo::new(move |_| {
        let (_, id) = draft.get()?;
        rounds_state.reviews.with(|reviews| {
            reviews
                .get(&id)
                .filter(|review| !review.ai_reviewer.rounds.is_empty())
                .cloned()
        })
    });

    let toolbar_state = state.clone();
    let toolbar_host = host_id.clone();
    let toolbar_pid = project_id.clone();

    view! {
        <div class="review-comments-surface" data-test="review-comments-surface">
            <div class="review-comments-toolbar">
                <span class="review-comments-title">"Review comments"</span>
                {
                    let send_project = send_pid.clone();
                    move || controls_target.get().map(|(host, id)| view! {
                        <ReviewSendControl host_id=host review_id=id project_id=send_project.clone() />
                    })
                }
                {move || groups.get().first().and_then(|(_, entries)| entries.first().cloned()).map(|entry| {
                    let state = toolbar_state.clone();
                    let host = toolbar_host.clone();
                    let project = toolbar_pid.clone();
                    view! {
                        <button
                            class="review-btn review-comments-open-full"
                            data-test="review-comments-open-full"
                            title="Open the first commented source"
                            on:click=move |_| open_review_location(
                                &state, &host, &project, &entry.location,
                            )
                        >
                            "Open first comment"
                        </button>
                    }
                })}
            </div>
            {move || controls_target.get().map(|(host, id)| view! {
                <details class="review-actions">
                    <summary data-test="review-actions-toggle">"More actions"</summary>
                    <ReviewSidebar host_id=host review_id=id is_draft can_run_ai />
                </details>
            })}
            <Show when=move || review_with_rounds.get().is_some()>
                <details class="review-history">
                    <summary>"Review rounds"</summary>
                    {move || review_with_rounds.get().map(|review| view! { <ReviewRounds review /> })}
                </details>
            </Show>
            <Show
                when=move || has_entries.get()
                fallback=move || view! {
                    <div class="review-comments-empty" data-test="review-comments-empty">
                        "No review comments yet. Comments, accepted AI suggestions, and "
                        "pending suggestions show up here as you review."
                    </div>
                }
            >
                <div class="review-comments-list">
                    <For
                        each=move || groups.get()
                        key=|(root, entries)| {
                            // Re-key the group when its root or its entry set
                            // changes so added/removed rows re-render.
                            let ids: String = entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>().join(",");
                            format!("{}::{ids}", root.0)
                        }
                        children={
                            let host_id = host_id.clone();
                            let project_id = project_id.clone();
                            let state = state.clone();
                            move |(root, entries): (ProjectRootPath, Vec<CommentSurfaceEntry>)| {
                                let open_state = state.clone();
                                let open_host = host_id.clone();
                                let open_pid = project_id.clone();
                                let first_location = entries.first().map(|entry| entry.location.clone());
                                let row_host = host_id.clone();
                                let row_pid = project_id.clone();
                                let row_state = state.clone();
                                let rows = entries.into_iter().map(|entry| {
                                    review_comment_entry_row(
                                        &row_state,
                                        &row_host,
                                        &row_pid,
                                        draft,
                                        composer,
                                        is_draft,
                                        entry,
                                    )
                                }).collect::<Vec<_>>();
                                view! {
                                    <div
                                        class="review-comments-root-group"
                                        data-test="review-comments-root-group"
                                        data-root=root.0.clone()
                                    >
                                        <div class="review-comments-root-header">
                                            <span class="review-comments-root-name">
                                                {root_display_name(&root)}
                                            </span>
                                            {first_location.map(|location| view! {
                                                <button
                                                    class="review-btn review-comments-open-root"
                                                    data-test="review-comments-open-root"
                                                    title="Open this root's first commented source"
                                                    on:click=move |_| open_review_location(
                                                        &open_state,
                                                        &open_host,
                                                        &open_pid,
                                                        &location,
                                                    )
                                                >
                                                    "Open source"
                                                </button>
                                            })}
                                        </div>
                                        {rows}
                                    </div>
                                }.into_any()
                            }
                        }
                    />
                </div>
            </Show>
        </div>
    }
}

/// Render one comment-surface entry row: its label, a reactive diff snippet
/// pulled from the project diff cache, and the anchored comment thread. The
/// snippet is computed reactively (not captured) so the async path-scoped
/// diff fetch fills it in without remounting the row.
fn review_comment_entry_row(
    state: &AppState,
    host_id: &str,
    project_id: &ProjectId,
    draft: Memo<Option<(String, ReviewId)>>,
    composer: RwSignal<Option<ComposerState>>,
    is_draft: Memo<bool>,
    entry: CommentSurfaceEntry,
) -> impl IntoView {
    let Some((_, rid)) = draft.get_untracked() else {
        return view! { <div></div> }.into_any();
    };
    let anchor = entry.location.anchor.clone();
    let matcher: std::sync::Arc<dyn Fn(&ReviewAnchor) -> bool + Send + Sync> =
        std::sync::Arc::new(move |a: &ReviewAnchor| *a == anchor);

    let snip_state = state.clone();
    let snip_pid = project_id.clone();
    let snip_host = host_id.to_owned();
    let snip_root = entry.location.root.clone();
    let snip_path = entry.location.relative_path.clone();
    let snip_anchor = entry.location.anchor.clone();
    let snip_target = entry.location.target.clone();
    let snip_location = entry.location.clone();
    let snip_review_id = rid.clone();
    let snippet = move || {
        if matches!(snip_target, protocol::ReviewTarget::RegularFile { .. }) {
            return snip_state.reviews.with(|reviews| {
                reviews
                    .get(&snip_review_id)
                    .map(|review| snippet_for_file_snapshot(review, &snip_location))
                    .unwrap_or_default()
            });
        }
        let Some((scope, revision)) = diff_surface_for_target(&snip_target) else {
            unreachable!("regular files snippet from their snapshot");
        };
        snip_state.diff_contents.with(|diffs| {
            let files = resolve_diff_files(
                diffs, &snip_host, &snip_pid, &snip_root, &snip_path, scope, &revision,
            );
            snippet_for_anchor(&files, &snip_path, &snip_anchor)
        })
    };

    let region_root = entry.location.root.clone();
    let region_host = host_id.to_owned();
    let region_target = entry.location.target.clone();
    let open_state = state.clone();
    let open_host = host_id.to_owned();
    let open_project = project_id.clone();
    let open_location = entry.location.clone();
    view! {
        <div class="review-comments-entry" data-test="review-comments-entry">
            <button
                class="review-comments-entry-label"
                title="Open commented source"
                on:click=move |_| open_review_location(
                    &open_state,
                    &open_host,
                    &open_project,
                    &open_location,
                )
            >{entry.label.clone()}</button>
            {move || {
                let lines = snippet();
                (!lines.is_empty()).then(|| view! {
                    <pre class="review-comments-snippet">
                        {lines.into_iter().map(render_snippet_line).collect_view()}
                    </pre>
                })
            }}
            <ThreadRegionFiltered
                review_id=rid
                root=region_root
                relative_path=entry.location.relative_path.clone()
                target=region_target
                host_id=region_host
                composer=composer
                matcher=matcher
                is_draft=is_draft
                strict_target=true
            />
        </div>
    }
    .into_any()
}

/// Open (or focus) the whole-root unstaged diff surface for `project_id`'s
/// first root with reviewable changes — the canonical review surface for the
/// integrated flow. Returns true when a diff tab was opened.
///
/// (Multi-root projects: this opens the first root that has unstaged changes.
/// A single diff tab is per-root; other roots' changes need their own tab —
/// see [`open_changed_diff_for_root`].)
///
/// This is what the chat "Review changes" CTA routes through; reviews live on
/// the ordinary diff surfaces now, never in a standalone `TabContent::Review`
/// workbench.
pub fn open_changed_diff_for_project(
    state: &AppState,
    host_id: &str,
    project_id: &protocol::ProjectId,
) -> bool {
    let Some(root) = review_root_for_project(state, project_id) else {
        return false;
    };
    open_changed_diff_for_root(state, host_id, project_id, &root);
    true
}

/// Reactively keep `/review/<id>` subscribed for a (possibly changing)
/// target review, so a surface can render its comments/suggestions. Call
/// once on mount.
///
/// `target` yields `Some((host, review_id))` for the review to track, or
/// `None` when there's nothing to subscribe to (e.g. no draft yet).
///
/// It subscribes whenever the target's full record is absent from
/// `state.reviews`, the host is connected, and no subscribe for that exact
/// id is already in flight. Retry behavior is designed to be robust rather
/// than tight-looping:
/// * a **send failure** schedules a retry behind an exponential backoff
///   timer (250ms, 500ms, 1s … capped at 30s) — never an immediate clear,
///   which would spin on a persistent failure while connected;
/// * a **disconnect** drops the in-flight marker (the server-side
///   subscription is gone with the connection) so **reconnect resubscribes**
///   — this also recovers the "subscribed OK but no bootstrap ever arrived,
///   then reconnected" case, which an in-flight latch would otherwise wedge;
/// * the record being **lost later** (e.g. cleared) re-runs the effect and
///   resubscribes;
/// * the target id **changing** re-subscribes for the new id.
pub(crate) fn subscribe_review_reactive(
    state: &AppState,
    target: Memo<Option<(String, protocol::ReviewId)>>,
) {
    let state = state.clone();
    // The review id we currently have an outstanding `ReviewSubscribe` for
    // (send in flight, or sent and awaiting the bootstrap). Reactive so the
    // backoff timer / disconnect handling can clear it and re-run the effect.
    let in_flight: RwSignal<Option<protocol::ReviewId>> = RwSignal::new(None);
    // Bumped by the backoff timer to re-trigger a retry after a failure.
    let retry_tick: RwSignal<u32> = RwSignal::new(0);
    // Consecutive send-failure count, drives the backoff delay.
    let fail_count: StoredValue<u32, LocalStorage> = StoredValue::new_local(0);
    // Pending backoff timer (handle + its closure), cleared on cleanup or
    // whenever we move on.
    let timer: SubscribeTimerSlot = StoredValue::new_local(None);

    Effect::new(move |_| {
        // Tracked so a backoff-timer fire re-runs this effect.
        let _ = retry_tick.get();
        let Some((host, review_id)) = target.get() else {
            // No target right now (e.g. the owning project's draft resolved
            // away, or `state.projects` was cleared on disconnect). Drop any
            // outstanding subscription state so a later target — even the
            // same review id reappearing — resubscribes cleanly instead of
            // staying latched on a stale in-flight marker.
            clear_subscribe_timer(timer);
            fail_count.set_value(0);
            if in_flight.get_untracked().is_some() {
                in_flight.set(None);
            }
            return;
        };
        let present = state.reviews.with(|m| m.contains_key(&review_id));
        let connected = state.connection_statuses.with(|m| {
            matches!(
                m.get(&host),
                Some(crate::state::ConnectionStatus::Connected)
            )
        });

        if present {
            // Record in hand: reset retry state and drop the in-flight marker
            // so a later loss (reviews change ⇒ re-run) resubscribes.
            clear_subscribe_timer(timer);
            fail_count.set_value(0);
            if in_flight.get_untracked().as_ref() == Some(&review_id) {
                in_flight.set(None);
            }
            return;
        }
        if !connected {
            // No connection ⇒ any server-side subscription is gone. Drop the
            // in-flight marker (and any pending retry) so reconnect — which
            // re-runs this effect — resubscribes.
            clear_subscribe_timer(timer);
            fail_count.set_value(0);
            if in_flight.get_untracked().is_some() {
                in_flight.set(None);
            }
            return;
        }
        if in_flight.get().as_ref() == Some(&review_id) {
            // A subscribe for this exact id is already outstanding.
            return;
        }

        // Subscribe now.
        clear_subscribe_timer(timer);
        in_flight.set(Some(review_id.clone()));
        let stream = StreamPath(format!("/review/{}", review_id.0));
        let host_for_send = host.clone();
        let rid = review_id.clone();
        spawn_local(async move {
            if let Err(e) = send_frame(
                &host_for_send,
                stream,
                FrameKind::ReviewSubscribe,
                // The frontend never renders from `review.diffs` — diffs come
                // from the project diff pipeline (`state.diff_contents`), and
                // inline comments anchor off per-comment line numbers, not the
                // review's diff copy. Subscribe lightweight so bootstrap and
                // later Snapshot/Cleared payloads omit the redundant diffs.
                &protocol::ReviewSubscribePayload {
                    include_diffs: false,
                },
            )
            .await
            {
                log::error!("review.subscribe.err review={rid} error={e}");
                // Schedule a backoff retry — only if we're still the
                // in-flight target (a target change may have moved us on).
                if in_flight.get_untracked().as_ref() != Some(&rid) {
                    return;
                }
                let n = fail_count.get_value();
                fail_count.set_value(n.saturating_add(1));
                let delay = subscribe_backoff_ms(n);
                let cb = Closure::<dyn Fn()>::new(move || {
                    // Re-arm: drop the marker and bump the tick so the effect
                    // re-runs and re-attempts (after the backoff, not in a
                    // tight loop).
                    in_flight.set(None);
                    retry_tick.update(|t| *t = t.wrapping_add(1));
                });
                if let Some(window) = web_sys::window()
                    && let Ok(id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                        cb.as_ref().unchecked_ref(),
                        delay,
                    )
                {
                    timer.update_value(|slot| *slot = Some((id, cb)));
                }
            }
        });
    });

    on_cleanup(move || clear_subscribe_timer(timer));
}

type SubscribeTimerSlot = StoredValue<Option<(i32, Closure<dyn Fn()>)>, LocalStorage>;

/// Cancel and drop a pending review-subscribe backoff timer.
fn clear_subscribe_timer(timer: SubscribeTimerSlot) {
    timer.update_value(|slot| {
        if let Some((id, _cb)) = slot.take()
            && let Some(window) = web_sys::window()
        {
            window.clear_timeout_with_handle(id);
        }
    });
}

/// Exponential backoff for review-subscribe retries: 250ms, 500ms, 1s, 2s …
/// capped at 30s.
fn subscribe_backoff_ms(failures: u32) -> i32 {
    const BASE_MS: i64 = 250;
    const CAP_MS: i64 = 30_000;
    let delay = BASE_MS
        .checked_shl(failures.min(20))
        .unwrap_or(CAP_MS)
        .min(CAP_MS);
    delay as i32
}

#[component]
fn ReviewRounds(review: Review) -> impl IntoView {
    let total = review.ai_reviewer.rounds.len();
    view! {
        <div class="review-rounds">
            {review.ai_reviewer.rounds.into_iter().enumerate().rev().map(|(index, round)| {
                let completed = round.reviewers.iter().filter(|r| r.status == ReviewAiReviewerStatus::Completed).count();
                let count = round.reviewers.len();
                let findings = review.suggestions.clone();
                let dispositions = round.dispositions;
                let mut groups: Vec<(Vec<protocol::ReviewAspectSnapshot>, Vec<protocol::ReviewReviewerRun>)> = Vec::new();
                for reviewer in round.reviewers {
                    if let Some((_, members)) = groups.iter_mut().find(|(aspects, _)| !aspects.is_empty() && *aspects == reviewer.aspects) {
                        members.push(reviewer);
                    } else {
                        groups.push((reviewer.aspects.clone(), vec![reviewer]));
                    }
                }
                view! {
                    <details open=index + 1 == total>
                        <summary>{format!("Round {} · {} · {} of {} reviewers completed", index + 1, round.mode.map_or("Legacy", protocol::ReviewMode::label), completed, count)}</summary>
                        <p class="review-round-note">{if round.requested_by.is_some() { "Advisory review requested by an agent; completion is not approval." } else { "Manual review · select suggestions to submit." }}</p>
                        {round.delivery_error.map(|error| view! { <p role="alert">{error}</p> })}
                        {groups.into_iter().map(|(aspects, members)| {
                            let findings = findings.clone();
                            let dispositions = dispositions.clone();
                            view! { <section aria-label="Review aspect results">
                                {aspects.into_iter().map(|aspect| view! { <details><summary>{aspect.name}</summary><p>{aspect.description}</p><pre>{aspect.instructions}</pre></details> }).collect_view()}
                                {members.into_iter().map(|reviewer| {
                            let reviewer_findings = findings.iter().filter(|s| s.execution_id.as_ref() == Some(&round.id) && reviewer.agent_id.as_ref() == Some(&s.reviewer_agent_id)).cloned().collect::<Vec<_>>();
                            let dispositions = dispositions.clone();
                            view! {
                                <section class="review-round-member">
                                    <strong>{reviewer.name}</strong><span>{reviewer.status.status_label()}</span>
                                    {reviewer.error.map(|error| view! { <p role="alert">{error}</p> })}
                                    {reviewer_findings.into_iter().map(|finding| {
                                        let reason = dispositions.get(&finding.id.0).cloned();
                                        view! {
                                            <div class="review-round-finding">
                                                <small>{format!("{} · {}", protocol::visible_file_path(&finding.location.relative_path), finding.state.status_label())}</small>
                                                <p>{finding.body}</p>
                                                {reason.map(|reason| view! { <p class="review-round-note">"Agent response: "{reason}</p> })}
                                            </div>
                                        }
                                    }).collect_view()}
                                </section>
                            }
                                }).collect_view()}
                            </section> }
                        }).collect_view()}
                    </details>
                }
            }).collect_view()}
        </div>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
pub(crate) mod wasm_tests {
    use super::*;
    use crate::state::AgentInfo;
    use crate::wasm_test_support::Mounted;
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentId, AgentOrigin, DiffContextMode, ProjectDiffScope, ProjectGitDiffFile,
        ProjectGitDiffHunk, ProjectGitDiffLine, ProjectGitDiffLineKind, ProjectGitDiffPayload,
        ProjectId, ProjectRootPath, Review, ReviewAiReviewerState, ReviewAiReviewerStatus,
        ReviewAnchor, ReviewAnchorStatus, ReviewComment, ReviewCommentId, ReviewCommentSource,
        ReviewDiffSelection, ReviewDiffSide, ReviewId, ReviewLocation, ReviewSeverity,
        ReviewStatus, ReviewSuggestedComment, ReviewSuggestionId, ReviewSuggestionState, SessionId,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::{Element, HtmlElement};

    wasm_bindgen_test_configure!(run_in_browser);

    const PROD_STYLES: &str = include_str!("../../styles.css");

    fn ensure_styles_loaded() {
        let document = web_sys::window().unwrap().document().unwrap();
        if document.get_element_by_id("test-prod-styles-app").is_none() {
            let style = document.create_element("style").unwrap();
            style.set_id("test-prod-styles-app");
            style.set_text_content(Some(PROD_STYLES));
            document.head().unwrap().append_child(&style).unwrap();
        }
    }

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 1100px; height: 800px;",
            )
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn root_path() -> ProjectRootPath {
        ProjectRootPath("/repo".to_owned())
    }

    fn diff_payload() -> ProjectGitDiffPayload {
        ProjectGitDiffPayload {
            request_id: None,
            root: root_path(),
            scope: ProjectDiffScope::Uncommitted,
            revision: protocol::ProjectDiffRevision::WorkingTree,
            path: None,
            context_mode: DiffContextMode::FullFile,
            files: vec![
                ProjectGitDiffFile {
                    relative_path: "src/foo.rs".to_owned(),
                    change_kind: None,
                    is_binary: false,
                    unmerged: false,
                    hunks: vec![ProjectGitDiffHunk {
                        hunk_id: "src/foo.rs:1".to_owned(),
                        old_start: 1,
                        old_count: 1,
                        new_start: 1,
                        new_count: 5,
                        lines: vec![
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Context,
                                text: "fn handle()".to_owned(),
                                old_line_number: Some(1),
                                new_line_number: Some(1),
                            },
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Added,
                                text: "    let x = 1;".to_owned(),
                                old_line_number: None,
                                new_line_number: Some(2),
                            },
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Added,
                                text: "    let y = 2;".to_owned(),
                                old_line_number: None,
                                new_line_number: Some(3),
                            },
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Added,
                                text: "    let z = 3;".to_owned(),
                                old_line_number: None,
                                new_line_number: Some(4),
                            },
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Added,
                                text: "    let w = 4;".to_owned(),
                                old_line_number: None,
                                new_line_number: Some(5),
                            },
                        ],
                    }],
                },
                ProjectGitDiffFile {
                    relative_path: "src/bar.rs".to_owned(),
                    change_kind: None,
                    is_binary: false,
                    unmerged: false,
                    hunks: vec![ProjectGitDiffHunk {
                        hunk_id: "src/bar.rs:1".to_owned(),
                        old_start: 1,
                        old_count: 1,
                        new_start: 1,
                        new_count: 2,
                        lines: vec![
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Context,
                                text: "fn other()".to_owned(),
                                old_line_number: Some(1),
                                new_line_number: Some(1),
                            },
                            ProjectGitDiffLine {
                                kind: ProjectGitDiffLineKind::Added,
                                text: "    bar();".to_owned(),
                                old_line_number: None,
                                new_line_number: Some(2),
                            },
                        ],
                    }],
                },
            ],
        }
    }

    fn make_review() -> Review {
        Review {
            id: ReviewId("rev-1".to_owned()),
            project_id: ProjectId("proj-1".to_owned()),
            origin_agent_id: AgentId("agent-1".to_owned()),
            origin_session_id: SessionId("sess-1".to_owned()),
            selection: ReviewDiffSelection::AllUncommitted,
            status: ReviewStatus::Draft,
            diffs: vec![diff_payload()],
            file_snapshots: Vec::new(),
            comments: vec![],
            suggestions: vec![],
            ai_reviewer: ReviewAiReviewerState {
                rounds: Vec::new(),
                status: ReviewAiReviewerStatus::Idle,
                agent_id: None,
                error: None,
                scope: Default::default(),
            },
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn make_agent(name: &str, agent_id: &str, project: Option<&str>) -> AgentInfo {
        AgentInfo {
            owner: None,
            tyde_permissions: Default::default(),
            host_id: "h1".to_owned(),
            agent_id: AgentId(agent_id.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Tycode,
            workspace_roots: vec![],
            project_id: project.map(|s| ProjectId(s.to_owned())),
            parent_agent_id: None,
            team_member_id: None,
            session_id: None,
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 0,
            instance_stream: StreamPath("s".to_owned()),
            started: true,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: true,
        }
    }

    /// A same-project sub-agent: carries a typed `parent_agent_id` and a
    /// non-`User` `origin`, exactly as the server marks orchestrated children.
    fn make_sub_agent(name: &str, agent_id: &str, origin: AgentOrigin, parent: &str) -> AgentInfo {
        AgentInfo {
            parent_agent_id: Some(AgentId(parent.to_owned())),
            origin,
            review_recipient: false,
            ..make_agent(name, agent_id, Some("proj-1"))
        }
    }

    fn comment_at_line(line: u32, body: &str) -> ReviewComment {
        ReviewComment {
            id: ReviewCommentId(format!("c-{line}-{body}")),
            location: ReviewLocation {
                root: root_path(),
                relative_path: "src/foo.rs".to_owned(),
                target: protocol::ReviewTarget::UnstagedDiff,
                anchor: ReviewAnchor::LineRange {
                    side: ReviewDiffSide::New,
                    start_line: line,
                    end_line: line,
                },
            },
            anchor_status: ReviewAnchorStatus::Current,
            body: body.to_owned(),
            source: ReviewCommentSource::User,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn pending_suggestion_at_line(line: u32, body: &str) -> ReviewSuggestedComment {
        ReviewSuggestedComment {
            execution_id: None,
            audit: Vec::new(),
            id: ReviewSuggestionId(format!("s-{line}")),
            location: ReviewLocation {
                root: root_path(),
                relative_path: "src/foo.rs".to_owned(),
                target: protocol::ReviewTarget::UnstagedDiff,
                anchor: ReviewAnchor::LineRange {
                    side: ReviewDiffSide::New,
                    start_line: line,
                    end_line: line,
                },
            },
            anchor_status: ReviewAnchorStatus::Current,
            body: body.to_owned(),
            rationale: None,
            severity: ReviewSeverity::Warn,
            state: ReviewSuggestionState::Pending,
            reviewer_agent_id: AgentId("ai-1".to_owned()),
            created_at_ms: 1,
        }
    }

    #[wasm_bindgen_test]
    fn reused_reviewer_history_keeps_findings_in_their_execution() {
        let container = make_container();
        let mut review = make_review();
        let mut finding = pending_suggestion_at_line(10, "First execution evidence");
        finding.execution_id = Some("first".to_owned());
        review.suggestions.push(finding.clone());
        finding.id = ReviewSuggestionId("later".to_owned());
        finding.body = "Later execution evidence".to_owned();
        finding.execution_id = Some("later".to_owned());
        review.suggestions.push(finding);
        for id in ["first", "later"] {
            review.ai_reviewer.rounds.push(protocol::ReviewRound {
                request_id: None,
                id: id.to_owned(),
                mode: Some(protocol::ReviewMode::ReviewTeam),
                snapshot_id: None,
                scope: protocol::ReviewAiScope::WorkingTree,
                started_at_ms: 1,
                requested_by: None,
                dispositions: Default::default(),
                delivery_error: None,
                reviewers: vec![protocol::ReviewReviewerRun {
                    context_key: None,
                    reused_context: id == "later",
                    reviewer_id: None,
                    target: None,
                    session_settings: Default::default(),
                    aspects: Vec::new(),
                    name: "Same reviewer".to_owned(),
                    backend_kind: protocol::BackendKind::Codex,
                    agent_id: Some(AgentId("ai-1".to_owned())),
                    status: ReviewAiReviewerStatus::Completed,
                    error: None,
                }],
            });
        }
        let mounted = Mounted::new(
            mount_to(
                container.clone(),
                move || view! { <ReviewRounds review=review.clone() /> },
            ),
            (),
        );
        let executions = container.query_selector_all("details").unwrap();
        assert_eq!(executions.length(), 2);
        let later = executions.item(0).unwrap().text_content().unwrap();
        let first = executions.item(1).unwrap().text_content().unwrap();
        assert!(
            later.contains("Later execution evidence")
                && !later.contains("First execution evidence")
        );
        assert!(
            first.contains("First execution evidence")
                && !first.contains("Later execution evidence")
        );
        drop(mounted);
    }

    /// Mounts the shared `ReviewSidebar` (the surviving review-controls
    /// surface — the standalone three-pane workbench has been retired) with
    /// the given review pre-seeded. Returns the captured `AppState` so the
    /// test can drive signal updates that mirror dispatch events. `is_draft`
    /// derives reactively from the live review status, exactly as the
    /// git-panel workspace hub wires it. The mount handle is leaked so the
    /// view stays alive for the duration of the test.
    fn mount_sidebar(
        container: HtmlElement,
        review: Review,
    ) -> Mounted<std::rc::Rc<std::cell::RefCell<Option<AppState>>>> {
        let state_holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let state_holder_for_mount = state_holder.clone();
        let host_id = "h1".to_owned();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.reviews.update(|map| {
                map.insert(review.id.clone(), review.clone());
            });
            *state_holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state.clone());
            let rid = review.id.clone();
            let st = state.clone();
            let is_draft = Memo::new(move |_| {
                st.reviews.with(|m| {
                    m.get(&rid)
                        .map(|r| matches!(r.status, ReviewStatus::Draft))
                        .unwrap_or(false)
                })
            });
            view! {
                <ReviewSidebar
                    host_id=host_id.clone()
                    review_id=review.id.clone()
                    is_draft=is_draft
                />
            }
        });
        Mounted::new(handle, state_holder)
    }

    fn mount_send_control(
        container: HtmlElement,
        review: Review,
    ) -> Mounted<std::rc::Rc<std::cell::RefCell<Option<AppState>>>> {
        let state_holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let state_holder_for_mount = state_holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            state.reviews.update(|map| {
                map.insert(review.id.clone(), review.clone());
            });
            *state_holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! {
                <ReviewSendControl
                    host_id="h1".to_owned()
                    review_id=review.id.clone()
                    project_id=review.project_id.clone()
                />
            }
        });
        Mounted::new(handle, state_holder)
    }

    fn selected_target(container: &HtmlElement) -> String {
        let select: web_sys::HtmlSelectElement = container
            .query_selector("[data-test=\"review-submit-target\"]")
            .unwrap()
            .expect("send target picker rendered")
            .dyn_into()
            .unwrap();
        select.value()
    }

    fn send_button(container: &HtmlElement) -> web_sys::Element {
        container
            .query_selector("[data-test=\"review-send-btn\"]")
            .unwrap()
            .expect("send button rendered")
    }

    /// The send control always shows a concrete destination and gates Send
    /// on deliverable feedback. Only server-eligible same-project agents are
    /// offered (no name inference); with several, the newest is the best
    /// guess, the focused chat beats it, and an explicit pick beats both.
    #[wasm_bindgen_test]
    async fn send_control_picks_best_guess_recipient_and_gates_send() {
        ensure_styles_loaded();
        let container = make_container();
        let review = make_review();
        let review_id = review.id.clone();
        let state_holder = mount_send_control(container.clone(), review);
        next_tick().await;
        let state = state_holder.borrow().clone().unwrap();

        let send = send_button(&container);
        assert_eq!(send.text_content().as_deref(), Some("Send"));
        assert!(
            send.has_attribute("disabled"),
            "no comments, nothing to send"
        );
        assert_eq!(
            send.get_attribute("title").as_deref(),
            Some("Add at least one comment first")
        );

        state.reviews.update(|map| {
            map.get_mut(&review_id)
                .unwrap()
                .comments
                .push(comment_at_line(2, "fix this"));
        });
        next_tick().await;
        assert!(send.has_attribute("disabled"));
        assert_eq!(
            send.get_attribute("title").as_deref(),
            Some("No agent can receive this review")
        );
        assert_eq!(selected_target(&container), "");

        state.agents.update(|agents| {
            agents.push(make_agent("Agent", "a-top", Some("proj-1")));
        });
        next_tick().await;
        assert_eq!(
            selected_target(&container),
            "existing:a-top",
            "a sole eligible agent is preselected, even one named \"Agent\""
        );
        assert!(!send.has_attribute("disabled"));

        state.agents.update(|agents| {
            agents.push(AgentInfo {
                created_at_ms: 20,
                ..make_agent("Second Chat", "a-second", Some("proj-1"))
            });
            agents.push(AgentInfo {
                created_at_ms: 30,
                ..make_agent("Other Project", "a-other", Some("proj-2"))
            });
            for (name, id, origin) in [
                ("Implementer Child", "a-child", AgentOrigin::AgentControl),
                ("AI Review", "a-reviewer", AgentOrigin::AgentControl),
                ("Agent", "a-native", AgentOrigin::BackendNative),
                ("Stats Wiring", "a-workflow", AgentOrigin::Workflow),
            ] {
                agents.push(AgentInfo {
                    created_at_ms: 40,
                    ..make_sub_agent(name, id, origin, "a-top")
                });
            }
        });
        next_tick().await;
        let select = container
            .query_selector("[data-test=\"review-submit-target\"]")
            .unwrap()
            .unwrap();
        for hidden in ["a-other", "a-child", "a-reviewer", "a-native", "a-workflow"] {
            assert!(
                select
                    .query_selector(&format!("option[value=\"existing:{hidden}\"]"))
                    .unwrap()
                    .is_none(),
                "ineligible agent {hidden} must not be offered"
            );
        }
        assert_eq!(
            selected_target(&container),
            "existing:a-second",
            "the newest eligible agent is the best guess"
        );
        assert!(!send.has_attribute("disabled"));

        state.open_tab(
            TabContent::chat_with_agent(ActiveAgentRef {
                host_id: "h1".to_owned(),
                agent_id: AgentId("a-top".to_owned()),
            }),
            "Agent".to_owned(),
            true,
        );
        next_tick().await;
        assert_eq!(
            selected_target(&container),
            "existing:a-top",
            "the focused chat wins when it can receive the review"
        );

        let select: web_sys::HtmlSelectElement = select.dyn_into().unwrap();
        select.set_value("existing:a-second");
        select
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(selected_target(&container), "existing:a-second");

        // Every offered new-agent option must stay selected, never silently
        // falling back to the best-guess existing agent.
        let all_kinds = vec![
            BackendKind::Tycode,
            BackendKind::Kiro,
            BackendKind::Claude,
            BackendKind::Codex,
            BackendKind::Antigravity,
            BackendKind::Hermes,
            BackendKind::Grok,
            BackendKind::Opencode,
            BackendKind::Muse,
        ];
        seed_host_settings(&state, None, all_kinds.clone());
        next_tick().await;
        for kind in all_kinds {
            let value = format!("new:{}", backend_kind_label(kind));
            select.set_value(&value);
            select
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            next_tick().await;
            assert_eq!(selected_target(&container), value);
            assert!(!send.has_attribute("disabled"), "{value} must be sendable");
        }

        state.reviews.update(|map| {
            map.get_mut(&review_id).unwrap().status = ReviewStatus::Submitted {
                submitted_at_ms: 999,
            };
        });
        next_tick().await;
        assert!(
            send.has_attribute("disabled"),
            "send must disable when the review leaves Draft"
        );
    }

    /// The Clear control is gated on there being something to clear: it
    /// is disabled when the review has no comments or suggestions, and
    /// enables once a comment exists.
    #[wasm_bindgen_test]
    async fn clear_button_enables_with_content() {
        ensure_styles_loaded();
        let container = make_container();
        let review = make_review();
        let review_id = review.id.clone();
        let state_holder = mount_sidebar(container.clone(), review);

        next_tick().await;
        next_tick().await;

        let clear =
            find_button_by_text(&container, "Clear comments").expect("clear button rendered");
        assert!(
            clear.has_attribute("disabled"),
            "clear must be disabled when there is nothing to clear"
        );

        let state = state_holder.borrow().clone().unwrap();
        state.reviews.update(|map| {
            if let Some(r) = map.get_mut(&review_id) {
                r.comments.push(comment_at_line(2, "please fix"));
            }
        });
        next_tick().await;

        let clear =
            find_button_by_text(&container, "Clear comments").expect("clear button rendered");
        assert!(
            !clear.has_attribute("disabled"),
            "clear must enable once the review has a comment"
        );
    }

    /// Live review counts derive reactively from the comments/suggestions
    /// signal. The surviving compact indicator is the git panel's review
    /// status row (`gp-review-counts`, "{c} comments · {s} AI"). This mounts
    /// the real panel (`GitPanel`) and asserts that single indicator
    /// reflects live counts.
    #[wasm_bindgen_test]
    async fn sidebar_counts_derive_reactively() {
        ensure_styles_loaded();
        let container = make_container();
        let review = make_review();
        let review_id = review.id.clone();

        let holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = holder.clone();
        let review_for_mount = review.clone();
        let summary_id = review_id.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: ProjectId("proj-1".to_owned()),
                }));
            state.git_status.update(|m| {
                m.insert(
                    ProjectId("proj-1".to_owned()),
                    vec![protocol::ProjectRootGitStatus {
                        root: root_path(),
                        branch: Some("main".to_owned()),
                        head_oid: None,
                        empty_tree_oid: None,
                        ahead: 0,
                        behind: 0,
                        clean: false,
                        files: vec![protocol::ProjectGitFileStatus {
                            relative_path: "src/foo.rs".to_owned(),
                            staged: None,
                            unstaged: Some(protocol::ProjectGitChangeKind::Modified),
                            untracked: false,
                        }],
                        recent_commits: Vec::new(),
                        history_has_more: false,
                    }],
                );
            });
            state.review_summaries.update(|m| {
                m.insert(
                    ProjectId("proj-1".to_owned()),
                    vec![protocol::ReviewSummary {
                        id: summary_id.clone(),
                        scope: protocol::ReviewSummaryScope::Workspace,
                        status: ReviewStatus::Draft,
                        origin_session_id: SessionId("s".to_owned()),
                        origin_agent_id: AgentId("a".to_owned()),
                        created_at_ms: 0,
                        updated_at_ms: 1,
                        user_comment_count: 0,
                        pending_suggestion_count: 0,
                        file_comment_counts: vec![],
                    }],
                );
            });
            // Seed the full record so the hub doesn't fire a network subscribe.
            state.reviews.update(|m| {
                m.insert(review_for_mount.id.clone(), review_for_mount.clone());
            });
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <crate::components::git_panel::GitPanel /> }
        });
        let _mounted = Mounted::new(handle, ());

        next_tick().await;
        next_tick().await;

        let counts = container
            .query_selector("[data-test=\"gp-review-counts\"]")
            .unwrap()
            .expect("workspace counts indicator mounted");
        let counts_el: HtmlElement = counts.dyn_into().unwrap();
        assert!(
            counts_el
                .text_content()
                .unwrap_or_default()
                .contains("0 comment"),
            "expected initial '0 comment', got: {}",
            counts_el.text_content().unwrap_or_default()
        );

        let state = holder.borrow().clone().unwrap();
        state.reviews.update(|map| {
            if let Some(r) = map.get_mut(&review_id) {
                r.comments.push(comment_at_line(2, "first"));
                r.comments.push(comment_at_line(3, "second"));
                r.suggestions.push(pending_suggestion_at_line(2, "ai"));
            }
        });
        next_tick().await;

        let counts = container
            .query_selector("[data-test=\"gp-review-counts\"]")
            .unwrap()
            .expect("workspace counts indicator mounted");
        let counts_el: HtmlElement = counts.dyn_into().unwrap();
        let txt = counts_el.text_content().unwrap_or_default();
        assert!(
            txt.contains("2 comments"),
            "expected '2 comments' in: {txt}"
        );
        assert!(txt.contains("1 AI"), "expected '1 AI' in: {txt}");
    }

    /// Wait for settings, then let the server resolve reviewer readiness.
    /// The UI cannot gate explicit reviewer lists on the host default backend.
    #[wasm_bindgen_test]
    async fn run_ai_uses_default_backend_without_explicit_pick() {
        ensure_styles_loaded();
        let container = make_container();
        let review = make_review();
        let holder = mount_sidebar(container.clone(), review);

        next_tick().await;
        next_tick().await;

        // Settings have not arrived yet: the action waits for the server snapshot.
        let run_btn =
            find_button_by_text(&container, "Run AI reviewer").expect("run AI button rendered");
        assert!(
            run_btn.has_attribute("disabled"),
            "Run AI must wait for the host settings snapshot"
        );

        // Seed host settings with a default backend. No explicit picker choice.
        let state = holder.borrow().clone().unwrap();
        state.host_settings_by_host.update(|m| {
            m.insert(
                "h1".to_owned(),
                settings_model::HostSettings {
                    workbenches: Default::default(),
                    resume_previous_agents: settings_model::default_resume_previous_agents(),
                    pause_swarms_on_restart: false,
                    review: Default::default(),
                    self_improvement: Default::default(),
                    enabled_backends: vec![BackendKind::Codex],
                    default_backend: Some(BackendKind::Codex),
                    default_launch_profile_id: None,
                    enable_mobile_connections: false,

                    mobile_direct_hosting_enabled: false,
                    mobile_direct_bind_addr: None,
                    mobile_direct_public_origin: None,
                    mobile_direct_bundle_dir: None,
                    tyde_debug_mcp_enabled: false,
                    tyde_agent_control_mcp_enabled: false,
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
        next_tick().await;

        let run_btn =
            find_button_by_text(&container, "Run AI reviewer").expect("run AI button rendered");
        assert!(
            !run_btn.has_attribute("disabled"),
            "Run AI must enable using the host default backend without an explicit pick"
        );
    }

    fn root_status(
        path: &str,
        staged: Option<protocol::ProjectGitChangeKind>,
        unstaged: Option<protocol::ProjectGitChangeKind>,
        untracked: bool,
    ) -> protocol::ProjectRootGitStatus {
        protocol::ProjectRootGitStatus {
            root: ProjectRootPath(path.to_owned()),
            branch: Some("main".to_owned()),
            head_oid: None,
            empty_tree_oid: None,
            ahead: 0,
            behind: 0,
            clean: staged.is_none() && unstaged.is_none() && !untracked,
            files: vec![protocol::ProjectGitFileStatus {
                relative_path: "src/foo.rs".to_owned(),
                staged,
                unstaged,
                untracked,
            }],
            recent_commits: Vec::new(),
            history_has_more: false,
        }
    }

    fn active_agent_has_reviewable_changes(state: &AppState) -> bool {
        let Some(active_agent) = state.active_agent.get() else {
            return false;
        };
        let project_id = state.agents.with(|agents| {
            agents
                .iter()
                .find(|a| a.host_id == active_agent.host_id && a.agent_id == active_agent.agent_id)
                .and_then(|a| a.project_id.clone())
        });
        let Some(project_id) = project_id else {
            return false;
        };
        state.git_status.with(|map| {
            map.get(&project_id)
                .is_some_and(|roots| roots.iter().any(root_has_reviewable_changes))
        })
    }

    /// Fix 2: the chat "Review changes" button (gated on
    /// `active_agent_has_reviewable_changes`) must stay hidden for a
    /// staged-only root — reviews track `Unstaged`, so there'd be nothing to
    /// open — and appear once an unstaged change exists.
    #[wasm_bindgen_test]
    async fn reviewable_changes_excludes_staged_only() {
        let container = make_container();
        let holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state
                .agents
                .update(|a| a.push(make_agent("Agent", "a1", Some("proj-1"))));
            // `active_agent` is a Memo derived from the active Chat tab.
            state.open_tab(
                TabContent::chat_with_agent(ActiveAgentRef {
                    host_id: "h1".to_owned(),
                    agent_id: AgentId("a1".to_owned()),
                }),
                "chat".to_owned(),
                true,
            );
            // Staged-only root: not reviewable.
            state.git_status.update(|m| {
                m.insert(
                    ProjectId("proj-1".to_owned()),
                    vec![root_status(
                        "/repo",
                        Some(protocol::ProjectGitChangeKind::Modified),
                        None,
                        false,
                    )],
                );
            });
            *holder_for_mount.borrow_mut() = Some(state.clone());
            let s = state.clone();
            provide_context(state);
            view! {
                <div data-test="rc">
                    {move || if active_agent_has_reviewable_changes(&s) { "yes" } else { "no" }}
                </div>
            }
        });
        let _mounted = Mounted::new(handle, ());
        next_tick().await;

        let read = || {
            container
                .query_selector("[data-test=\"rc\"]")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default()
        };
        assert_eq!(
            read(),
            "no",
            "staged-only changes must not make the project reviewable"
        );

        // Flip the same root to an unstaged change ⇒ now reviewable.
        let state = holder.borrow().clone().unwrap();
        state.git_status.update(|m| {
            m.insert(
                ProjectId("proj-1".to_owned()),
                vec![root_status(
                    "/repo",
                    None,
                    Some(protocol::ProjectGitChangeKind::Modified),
                    false,
                )],
            );
        });
        next_tick().await;
        assert_eq!(
            read(),
            "yes",
            "an unstaged change must make the project reviewable"
        );
    }

    /// Workspace model (replaces the old per-root `existing_draft_for_root`
    /// test): `pick_workspace_draft` returns the single active Workspace draft
    /// spanning all roots, and ignores legacy `Root`-scoped summaries (which
    /// the server never emits as active).
    #[wasm_bindgen_test]
    fn pick_workspace_draft_ignores_legacy_root_summaries() {
        // A workspace draft is the active summary — found regardless of root.
        let workspace = protocol::ReviewSummary {
            id: ReviewId("rev-ws".to_owned()),
            scope: protocol::ReviewSummaryScope::Workspace,
            status: ReviewStatus::Draft,
            origin_session_id: SessionId("s".to_owned()),
            origin_agent_id: AgentId("project-review:rev-ws".to_owned()),
            created_at_ms: 0,
            updated_at_ms: 1,
            user_comment_count: 0,
            pending_suggestion_count: 0,
            file_comment_counts: vec![],
        };
        assert_eq!(
            pick_workspace_draft(std::slice::from_ref(&workspace)).map(|s| s.id.clone()),
            Some(ReviewId("rev-ws".to_owned())),
            "the active workspace draft must be found"
        );

        // A legacy root-scoped summary is never an active workspace draft.
        let legacy_root = protocol::ReviewSummary {
            id: ReviewId("rev-root".to_owned()),
            scope: protocol::ReviewSummaryScope::Root {
                root: ProjectRootPath("/repo-a".to_owned()),
            },
            ..workspace.clone()
        };
        assert_eq!(
            pick_workspace_draft(std::slice::from_ref(&legacy_root)),
            None,
            "a legacy root-scoped summary must not be treated as the active draft"
        );
    }

    /// Mounts the `ReviewCommentsSurface` for `review`, seeding both the full
    /// review record and a matching Draft `ReviewSummary` so the surface
    /// resolves its draft id. Returns the captured `AppState`.
    fn mount_comments_surface(
        container: HtmlElement,
        review: Review,
        seed_diff: bool,
    ) -> Mounted<std::rc::Rc<std::cell::RefCell<Option<AppState>>>> {
        let holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            let rid = review.id.clone();
            let pid = review.project_id.clone();
            let root = root_path();
            state.reviews.update(|m| {
                m.insert(rid.clone(), review.clone());
            });
            // Snippets source from the project diff cache, not review.diffs.
            // Seed a whole-root unstaged entry the surface can read from.
            if seed_diff {
                let key = DiffKey::new(
                    "h1",
                    pid.clone(),
                    root.clone(),
                    ProjectDiffScope::Unstaged,
                    "",
                );
                state.diff_contents.update(|m| {
                    m.insert(
                        key,
                        DiffViewState {
                            root: root.clone(),
                            scope: ProjectDiffScope::Unstaged,
                            path: None,
                            context_mode: DiffContextMode::Hunks,
                            pending: false,
                            files: diff_payload().files,
                        },
                    );
                });
            }
            state.review_summaries.update(|m| {
                m.insert(
                    pid.clone(),
                    vec![protocol::ReviewSummary {
                        id: rid.clone(),
                        scope: protocol::ReviewSummaryScope::Workspace,
                        status: ReviewStatus::Draft,
                        origin_session_id: SessionId("s".to_owned()),
                        origin_agent_id: AgentId("a".to_owned()),
                        created_at_ms: 0,
                        updated_at_ms: 1,
                        user_comment_count: 0,
                        pending_suggestion_count: 0,
                        file_comment_counts: vec![],
                    }],
                );
            });
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state.clone());
            view! {
                <ReviewCommentsSurface
                    host_id="h1".to_owned()
                    project_id=pid.clone()
                />
            }
        });
        Mounted::new(handle, holder)
    }

    fn rejected_suggestion_at_line(line: u32, body: &str) -> ReviewSuggestedComment {
        ReviewSuggestedComment {
            execution_id: None,
            audit: Vec::new(),
            state: ReviewSuggestionState::Rejected,
            ..pending_suggestion_at_line(line, body)
        }
    }

    /// Comments surface with no feedback shows the empty state and zero
    /// entries, without inventing a source navigation target.
    #[wasm_bindgen_test]
    async fn comments_surface_shows_empty_state() {
        ensure_styles_loaded();
        let container = make_container();
        let _mounted = mount_comments_surface(container.clone(), make_review(), true);

        next_tick().await;
        next_tick().await;

        assert!(
            container
                .query_selector("[data-test=\"review-comments-empty\"]")
                .unwrap()
                .is_some(),
            "empty state must render when there is no feedback"
        );
        let entries = container
            .query_selector_all("[data-test=\"review-comments-entry\"]")
            .unwrap();
        assert_eq!(entries.length(), 0, "no entries when there is no feedback");
        assert!(
            container
                .query_selector("[data-test=\"review-comments-open-full\"]")
                .unwrap()
                .is_none(),
            "an empty aggregate must not offer a navigation target"
        );
    }

    // Sending feedback is the primary action, so it stays visible above the
    // comments; secondary actions stay collapsed without losing navigation
    // to the exact commented source.
    #[wasm_bindgen_test]
    async fn comments_surface_opens_the_staged_comment_source() {
        ensure_styles_loaded();
        let container = make_container();
        let mut review = make_review();
        let mut staged = comment_at_line(2, "staged");
        staged.location.target = protocol::ReviewTarget::StagedDiff;
        review.comments.push(staged);
        let id = review.id.clone();
        let holder = mount_comments_surface(container.clone(), review, false);

        next_tick().await;
        let send = container
            .query_selector("[data-test=review-send-btn]")
            .unwrap()
            .expect("Send renders without opening any disclosure");
        assert!(
            send.get_bounding_client_rect().height() > 0.0,
            "Send must be visible above the comments"
        );
        for label in ["Run AI reviewer", "Clear comments"] {
            assert!(
                !container.inner_text().contains(label),
                "{label} stays collapsed while reading feedback"
            );
        }
        container
            .query_selector("[data-test=review-actions-toggle]")
            .unwrap()
            .expect("Review actions disclosure")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        for label in ["Run AI reviewer", "Clear comments"] {
            assert!(
                container.inner_text().contains(label),
                "Opening actions reveals {label}"
            );
        }
        container
            .query_selector("[data-test=\"review-comments-open-full\"]")
            .unwrap()
            .expect("source navigation renders")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;

        let state = holder.borrow().clone().unwrap();
        let opened = state.center_zone.with_untracked(|zone| {
            zone.all_tabs().any(|(_, tab)| {
                matches!(
                    &tab.content,
                    TabContent::Diff {
                        host_id,
                        project_id,
                        root,
                        scope: ProjectDiffScope::Staged,
                        path,
                        ..
                    } if host_id == "h1"
                        && *project_id == ProjectId("proj-1".to_owned())
                        && *root == root_path()
                        && path == "src/foo.rs"
                )
            })
        });
        assert!(opened, "a staged comment must navigate to its staged diff");

        let names = [(" ", r"\x20"), ("  ", r"\x20\x20"), (r"\x20", r"\\x20")];
        state.reviews.update(|reviews| {
            let comments = &mut reviews.get_mut(&id).unwrap().comments;
            for (path, label) in names {
                for target in [
                    protocol::ReviewTarget::RegularFile {
                        revision: "current".to_owned(),
                    },
                    protocol::ReviewTarget::StagedDiff,
                ] {
                    let mut comment = comment_at_line(1, &format!("{label} {}", target.label()));
                    comment.location.relative_path = path.to_owned();
                    comment.location.target = target;
                    comment.location.anchor = ReviewAnchor::File;
                    comments.push(comment);
                }
            }
        });
        let tabs = make_container();
        let tabs_mount = mount_to(tabs.clone(), move || {
            provide_context(state);
            view! { <crate::components::center_zone::CenterZone /> }
        });
        next_tick().await;
        let entries = container
            .query_selector_all(".review-comments-entry-label")
            .unwrap();
        let links: Vec<_> = (0..entries.length())
            .map(|index| {
                entries
                    .item(index)
                    .unwrap()
                    .dyn_into::<HtmlElement>()
                    .unwrap()
            })
            .collect();
        for (_, label) in names {
            assert!(
                links
                    .iter()
                    .any(|link| link.inner_text() == format!("{label} · file"))
            );
            links
                .iter()
                .find(|link| link.inner_text() == format!("{label} · staged"))
                .expect("distinct staged source link")
                .click();
            next_tick().await;
            let tab = tabs
                .query_selector(".tab[aria-selected=true] .tab-label")
                .unwrap()
                .expect("staged diff tab")
                .dyn_into::<HtmlElement>()
                .unwrap();
            assert_eq!(tab.inner_text(), format!("{label} (staged)"));
        }
        drop(tabs_mount);
    }

    #[wasm_bindgen_test]
    async fn comments_surface_file_navigation_uses_its_own_project() {
        let container = make_container();
        let mut review = make_review();
        let mut regular = comment_at_line(2, "regular");
        regular.location.target = protocol::ReviewTarget::RegularFile {
            revision: "file-revision".to_owned(),
        };
        review.comments.push(regular);
        let holder = mount_comments_surface(container.clone(), review, false);

        next_tick().await;
        let state = holder.borrow().clone().unwrap();
        let expected_key = crate::state::FileResourceKey {
            host_id: "h1".to_owned(),
            project_id: ProjectId("proj-1".to_owned()),
            path: protocol::ProjectPath {
                root: root_path(),
                relative_path: "src/foo.rs".to_owned(),
            },
        };
        state.open_files.update(|files| {
            files.insert(
                expected_key.clone(),
                crate::state::OpenFile {
                    path: expected_key.path.clone(),
                    version: protocol::ProjectFileVersion(1),
                    contents: Some("line one\nline two\n".to_owned()),
                    is_binary: false,
                    missing: false,
                },
            );
        });
        state
            .active_project
            .set(Some(crate::state::ActiveProjectRef {
                host_id: "other-host".to_owned(),
                project_id: ProjectId("other-project".to_owned()),
            }));
        container
            .query_selector("[data-test=\"review-comments-open-full\"]")
            .unwrap()
            .expect("file source navigation renders")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;

        let opened = state.center_zone.with_untracked(|zone| {
            zone.all_tabs().any(
                |(_, tab)| matches!(&tab.content, TabContent::File { key } if key == &expected_key),
            )
        });
        assert!(
            opened,
            "regular-file navigation must keep the review tab's explicit project"
        );
    }

    /// The surface renders exactly one bounded entry per distinct anchored
    /// location that carries a comment or a *pending* suggestion. Rejected
    /// suggestions do not create their own entry, and the entry shows a small
    /// diff snippet pulled from the project diff cache — not from review.diffs,
    /// and not the whole file.
    #[wasm_bindgen_test]
    async fn comments_surface_one_entry_per_location_excludes_rejected() {
        ensure_styles_loaded();
        let container = make_container();
        let mut review = make_review();
        review.comments.push(comment_at_line(2, "a"));
        review.comments.push(comment_at_line(3, "b"));
        review
            .suggestions
            .push(pending_suggestion_at_line(4, "pending"));
        // A rejected suggestion at a location with no other feedback must not
        // produce an entry.
        review
            .suggestions
            .push(rejected_suggestion_at_line(5, "rejected"));
        let _mounted = mount_comments_surface(container.clone(), review, true);

        next_tick().await;
        next_tick().await;

        let entries = container
            .query_selector_all("[data-test=\"review-comments-entry\"]")
            .unwrap();
        assert_eq!(
            entries.length(),
            3,
            "one entry per distinct location for the two comments and the \
             pending suggestion; the rejected-only location is excluded"
        );

        // The snippet around the L2 comment is present and bounded to the
        // anchored region (not the unrelated src/bar.rs file).
        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "snippet around the comment anchor must render; got: {text}"
        );
        assert!(
            !text.contains("bar();"),
            "an unrelated file's diff must not appear in the comments surface; got: {text}"
        );
    }

    #[wasm_bindgen_test]
    async fn comments_surface_keeps_regular_file_revisions_in_separate_rows() {
        let container = make_container();
        let mut review = make_review();
        let mut first = comment_at_line(2, "first snapshot comment");
        first.location.target = protocol::ReviewTarget::RegularFile {
            revision: "revision-one".to_owned(),
        };
        let mut second = comment_at_line(2, "second snapshot comment");
        second.location.target = protocol::ReviewTarget::RegularFile {
            revision: "revision-two".to_owned(),
        };
        review.comments.extend([first, second]);
        let _mounted = mount_comments_surface(container.clone(), review, false);

        next_tick().await;
        next_tick().await;

        let entries = container
            .query_selector_all("[data-test=\"review-comments-entry\"]")
            .unwrap();
        assert_eq!(entries.length(), 2, "each immutable snapshot needs one row");
        for index in 0..entries.length() {
            let text = entries
                .item(index)
                .expect("entry")
                .dyn_into::<Element>()
                .unwrap()
                .text_content()
                .unwrap_or_default();
            let first_visible = text.contains("first snapshot comment");
            let second_visible = text.contains("second snapshot comment");
            assert_ne!(
                first_visible, second_visible,
                "an aggregate row must render only its exact file revision: {text}"
            );
        }
    }

    /// NEW: the workspace comments surface groups entries by root — a review
    /// with comments in two roots renders one group per root, each tagged with
    /// its `data-root`, and the entries land under their own root's group.
    #[wasm_bindgen_test]
    async fn comments_surface_groups_by_root() {
        ensure_styles_loaded();
        let container = make_container();
        let mut review = make_review();
        // One comment in the default root (/repo)...
        review.comments.push(comment_at_line(2, "in repo"));
        // ...and one in a second root.
        let mut other = comment_at_line(3, "in other");
        other.id = ReviewCommentId("c-other".to_owned());
        other.location.root = ProjectRootPath("/other".to_owned());
        other.location.relative_path = "src/other.rs".to_owned();
        review.comments.push(other);
        let _mounted = mount_comments_surface(container.clone(), review, true);

        next_tick().await;
        next_tick().await;

        let groups = container
            .query_selector_all("[data-test=\"review-comments-root-group\"]")
            .unwrap();
        assert_eq!(
            groups.length(),
            2,
            "a review spanning two roots must render one group per root"
        );
        let roots: Vec<String> = (0..groups.length())
            .filter_map(|i| groups.item(i))
            .filter_map(|el| {
                el.dyn_into::<Element>()
                    .ok()
                    .and_then(|e| e.get_attribute("data-root"))
            })
            .collect();
        assert!(
            roots.iter().any(|r| r == "/repo") && roots.iter().any(|r| r == "/other"),
            "both roots must have a group; got: {roots:?}"
        );
    }

    /// Recording bridge: captures the serialized envelope `line` of every
    /// `send_host_line` invoke into `window.__sent_lines` so a test can assert
    /// on the exact frame payloads that went out.
    fn record_bridge() {
        let _ = js_sys::eval(
            "(function(){ \
               window.__sent_lines = []; \
               window.__TAURI__ = window.__TAURI__ || {}; \
               window.__TAURI__.core = window.__TAURI__.core || {}; \
               window.__TAURI__.core.invoke = function(cmd, args){ \
                 console.debug('Review fixture invoke', cmd, Boolean(args && args.line)); \
                 try { \
                   if (cmd === 'send_host_line' && args) { \
                     var line = (args.line !== undefined) ? args.line \
                       : (args.get ? args.get('line') : undefined); \
                     if (line !== undefined) { window.__sent_lines.push(line); } \
                   } \
                 } catch (e) {} \
                 return Promise.resolve(); }; \
               window.__TAURI__.event = window.__TAURI__.event || {}; \
               window.__TAURI__.event.listen = function(){ return Promise.resolve(function(){}); }; \
             })();",
        );
    }

    fn sent_lines_joined() -> String {
        js_sys::eval("(window.__sent_lines||[]).join('\\n')")
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default()
    }

    fn seed_host_settings(
        state: &AppState,
        default: Option<BackendKind>,
        enabled: Vec<BackendKind>,
    ) {
        state.selected_host_id.set(Some("h1".to_owned()));
        state.host_streams.update(|hosts| {
            hosts.insert("h1".to_owned(), StreamPath("/host/h1".to_owned()));
        });
        state.host_settings_by_host.update(|m| {
            m.insert(
                "h1".to_owned(),
                settings_model::HostSettings {
                    workbenches: Default::default(),
                    resume_previous_agents: settings_model::default_resume_previous_agents(),
                    pause_swarms_on_restart: false,
                    review: Default::default(),
                    self_improvement: Default::default(),
                    enabled_backends: enabled,
                    default_backend: default,
                    default_launch_profile_id: None,
                    enable_mobile_connections: false,

                    mobile_direct_hosting_enabled: false,
                    mobile_direct_bind_addr: None,
                    mobile_direct_public_origin: None,
                    mobile_direct_bundle_dir: None,
                    tyde_debug_mcp_enabled: false,
                    tyde_agent_control_mcp_enabled: false,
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

    /// The comments surface subscribes lightweight: the `ReviewSubscribe`
    /// frame carries `include_diffs:false` so bootstrap/snapshots omit the
    /// redundant review diffs.
    #[wasm_bindgen_test]
    async fn comments_surface_subscribes_lightweight() {
        record_bridge();
        let container = make_container();
        // Summary only (no full record yet) + connected host ⇒ the surface
        // actually sends a ReviewSubscribe.
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            state.review_summaries.update(|m| {
                m.insert(
                    ProjectId("proj-1".to_owned()),
                    vec![protocol::ReviewSummary {
                        id: ReviewId("rev-1".to_owned()),
                        scope: protocol::ReviewSummaryScope::Workspace,
                        status: ReviewStatus::Draft,
                        origin_session_id: SessionId("s".to_owned()),
                        origin_agent_id: AgentId("a".to_owned()),
                        created_at_ms: 0,
                        updated_at_ms: 1,
                        user_comment_count: 0,
                        pending_suggestion_count: 0,
                        file_comment_counts: vec![],
                    }],
                );
            });
            provide_context(state);
            view! {
                <ReviewCommentsSurface
                    host_id="h1".to_owned()
                    project_id=ProjectId("proj-1".to_owned())
                />
            }
        });

        next_tick().await;
        next_tick().await;

        let sent = sent_lines_joined();
        assert!(
            sent.contains("\"include_diffs\":false"),
            "ReviewSubscribe must request include_diffs:false; sent: {sent}"
        );
    }

    /// When a commented file's diff is not cached, the surface fetches just
    /// that file's unstaged diff (path-scoped), not the whole root.
    #[wasm_bindgen_test]
    async fn comments_surface_fetches_missing_commented_file_diff() {
        record_bridge();
        let container = make_container();
        let mut review = make_review();
        review.comments.push(comment_at_line(2, "a"));
        // seed_diff = false ⇒ no cached project diff, so a fetch must fire.
        let _mounted = mount_comments_surface(container.clone(), review, false);

        next_tick().await;
        next_tick().await;

        let sent = sent_lines_joined();
        assert!(
            sent.contains("\"path\":\"src/foo.rs\""),
            "a path-scoped ProjectReadDiff for the commented file must be sent; \
             sent: {sent}"
        );
        // The lightweight surface must never request the whole-root diff
        // (path=None serializes as `\"path\":null`); only the missing
        // commented files are fetched.
        assert!(
            !sent.contains("\"path\":null"),
            "comments surface must not request a whole-root diff; sent: {sent}"
        );
    }

    /// Regression: a row created before its path-scoped diff arrives must show
    /// the snippet once the response lands — the snippet is reactive, not
    /// captured at row-creation time under a stable `<For>` key.
    #[wasm_bindgen_test]
    async fn comments_surface_snippet_appears_after_path_diff_response() {
        ensure_styles_loaded();
        record_bridge();
        let container = make_container();
        let mut review = make_review();
        review.comments.push(comment_at_line(2, "a"));
        // seed_diff = false ⇒ the row is created with no cached diff yet.
        let holder = mount_comments_surface(container.clone(), review, false);

        next_tick().await;
        next_tick().await;

        assert!(
            container
                .query_selector("[data-test=\"review-comments-entry\"]")
                .unwrap()
                .is_some(),
            "the entry row must render even before its diff loads"
        );
        assert!(
            container
                .query_selector(".review-comments-snippet")
                .unwrap()
                .is_none(),
            "no snippet should render before the path diff response lands"
        );

        // Inject the path-scoped diff response exactly as dispatch would store
        // it, under the per-file cache key.
        let state = holder.borrow().clone().unwrap();
        let key = DiffKey::new(
            "h1",
            ProjectId("proj-1".to_owned()),
            root_path(),
            ProjectDiffScope::Unstaged,
            "src/foo.rs",
        );
        state.diff_contents.update(|m| {
            m.insert(
                key,
                DiffViewState {
                    root: root_path(),
                    scope: ProjectDiffScope::Unstaged,
                    path: Some("src/foo.rs".to_owned()),
                    context_mode: DiffContextMode::Hunks,
                    pending: false,
                    files: diff_payload().files,
                },
            );
        });
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "snippet must appear once the path diff response lands; got: {text}"
        );
    }

    /// Boundary case for blocker #2: a top-of-hunk replacement (`-old` / `+new`)
    /// with no preceding context, anchored on New L1, must keep the `-old`
    /// line. The selected-side span starts at the `+new` line, so the adjacent
    /// removed line is pulled in by the opposite-side adjacency extension.
    #[wasm_bindgen_test]
    fn snippet_keeps_removed_line_at_hunk_top() {
        let files = vec![protocol::ProjectGitDiffFile {
            relative_path: "src/foo.rs".to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![protocol::ProjectGitDiffHunk {
                hunk_id: "h1".to_owned(),
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
                lines: vec![
                    // No preceding context: the removed line is the very first.
                    protocol::ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Removed,
                        text: "old top".to_owned(),
                        old_line_number: Some(1),
                        new_line_number: None,
                    },
                    protocol::ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Added,
                        text: "new top".to_owned(),
                        old_line_number: None,
                        new_line_number: Some(1),
                    },
                ],
            }],
        }];
        let anchor = ReviewAnchor::LineRange {
            side: ReviewDiffSide::New,
            start_line: 1,
            end_line: 1,
        };
        let snippet = snippet_for_anchor(&files, "src/foo.rs", &anchor);
        assert!(
            snippet
                .iter()
                .any(|l| l.marker == '-' && l.text == "old top"),
            "the top-of-hunk removed line must be kept; got: {snippet:?}"
        );
        assert!(
            snippet
                .iter()
                .any(|l| l.marker == '+' && l.text == "new top"),
            "the added line at the anchor must be present; got: {snippet:?}"
        );
    }

    /// A New-side LineRange snippet keeps interleaved removed (`-`) lines in
    /// the window — they carry no new line number but sit positionally inside
    /// the anchored region, so dropping them would lose context.
    #[wasm_bindgen_test]
    fn snippet_keeps_removed_lines_around_new_anchor() {
        let files = vec![protocol::ProjectGitDiffFile {
            relative_path: "src/foo.rs".to_owned(),
            change_kind: None,
            is_binary: false,
            unmerged: false,
            hunks: vec![protocol::ProjectGitDiffHunk {
                hunk_id: "h1".to_owned(),
                old_start: 1,
                old_count: 2,
                new_start: 1,
                new_count: 2,
                lines: vec![
                    protocol::ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Context,
                        text: "fn f()".to_owned(),
                        old_line_number: Some(1),
                        new_line_number: Some(1),
                    },
                    protocol::ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Removed,
                        text: "old body".to_owned(),
                        old_line_number: Some(2),
                        new_line_number: None,
                    },
                    protocol::ProjectGitDiffLine {
                        kind: ProjectGitDiffLineKind::Added,
                        text: "new body".to_owned(),
                        old_line_number: None,
                        new_line_number: Some(2),
                    },
                ],
            }],
        }];
        let anchor = ReviewAnchor::LineRange {
            side: ReviewDiffSide::New,
            start_line: 2,
            end_line: 2,
        };
        let snippet = snippet_for_anchor(&files, "src/foo.rs", &anchor);
        assert!(
            snippet.iter().any(|l| l.marker == '-'),
            "the removed line interleaved at the anchor must be kept"
        );
        assert!(
            snippet
                .iter()
                .any(|l| l.marker == '+' && l.text == "new body"),
            "the added line at the anchor must be present"
        );
    }

    /// Entry ordering is numeric by line, not lexicographic over the Debug
    /// string (which would sort L10 before L2).
    #[wasm_bindgen_test]
    fn anchor_sort_key_orders_numerically() {
        let loc = |line: u32| ReviewLocation {
            root: root_path(),
            relative_path: "src/foo.rs".to_owned(),
            target: protocol::ReviewTarget::UnstagedDiff,
            anchor: ReviewAnchor::LineRange {
                side: ReviewDiffSide::New,
                start_line: line,
                end_line: line,
            },
        };
        assert!(
            anchor_sort_key(&loc(2)) < anchor_sort_key(&loc(10)),
            "line 2 must sort before line 10"
        );
    }

    pub(crate) fn publish_default_review_plan(state: &AppState, host: &str, review: &ReviewId) {
        let settings = state.host_settings_untracked(host).unwrap();
        let plan = protocol::ReviewPlan {
            mode: settings.review.default_mode,
            configuration: settings.review,
            default_backend: settings.default_backend,
            enabled_backends: settings.enabled_backends,
            author_agent_id: None,
            layout: protocol::ReviewTeamLayout::PerReviewer,
            layout_counts: vec![
                protocol::ReviewLayoutCount {
                    layout: protocol::ReviewTeamLayout::PerAspect,
                    agent_count: 0,
                },
                protocol::ReviewLayoutCount {
                    layout: protocol::ReviewTeamLayout::PerReviewer,
                    agent_count: 1,
                },
                protocol::ReviewLayoutCount {
                    layout: protocol::ReviewTeamLayout::EveryCombination,
                    agent_count: 0,
                },
            ],
            fork_capability: protocol::ReviewForkCapability::Unsupported {
                reason: "Choose the authoring agent".to_owned(),
            },
            assignments: vec![protocol::ReviewAssignment {
                reviewer_id: protocol::ReviewReviewerId("default".to_owned()),
                name: "AI Review".to_owned(),
                target: protocol::ReviewReviewerTarget::Default,
                backend_kind: settings.default_backend.unwrap(),
                session_settings: Default::default(),
                aspects: Vec::new(),
                fork_from_session_id: None,
            }],
            aspects: Vec::new(),
            unavailable_reason: None,
        };
        publish_review_plan(state, host, review, plan);
    }

    fn publish_review_plan(
        state: &AppState,
        host: &str,
        review: &ReviewId,
        plan: protocol::ReviewPlan,
    ) {
        let event = protocol::Envelope::from_payload(
            protocol::StreamPath(format!("/review/{}", review.0)),
            protocol::FrameKind::ReviewEvent,
            0,
            &protocol::ReviewEventPayload::Plan { plan },
        )
        .unwrap();
        crate::dispatch::clear_stream_seq_for_tests(host, &event.stream);
        crate::dispatch::dispatch_envelope(state, host, event);
    }

    #[wasm_bindgen_test]
    async fn review_dialog_uses_server_preview_and_rejects_stale_configuration() {
        ensure_styles_loaded();
        record_bridge();
        let container = make_container();
        let holder = mount_sidebar(container.clone(), make_review());
        let state = holder.borrow().clone().unwrap();
        seed_host_settings(&state, Some(BackendKind::Codex), vec![BackendKind::Codex]);
        next_tick().await;
        find_button_by_text(&container, "Run AI reviewer")
            .unwrap()
            .click();
        next_tick().await;
        assert!(sent_lines_joined().contains("\"kind\":\"preview\""));
        assert!(
            !sent_lines_joined().contains("start_ai_review"),
            "Opening configuration must not launch reviewers"
        );
        let start = find_button_by_text(&container, "Start review").unwrap();
        assert!(
            start.has_attribute("disabled"),
            "No schedule is invented before the server preview"
        );
        publish_default_review_plan(&state, "h1", &make_review().id);
        next_tick().await;
        assert!(!start.has_attribute("disabled"));
        state
            .host_settings_by_host
            .update(|hosts| hosts.get_mut("h1").unwrap().default_backend = None);
        next_tick().await;
        assert!(
            start.has_attribute("disabled"),
            "A host default change must invalidate its resolved source preview"
        );
        state.host_settings_by_host.update(|hosts| {
            hosts.get_mut("h1").unwrap().default_backend = Some(BackendKind::Codex)
        });
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("0 aspects · 1 agents")
        );
        start.click();
        next_tick().await;
        let sent = sent_lines_joined();
        assert!(sent.contains("start_ai_review") && sent.contains("\"expected_plan\""));
        let lines: Vec<protocol::Envelope> = sent
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let action: protocol::ReviewActionPayload = lines
            .iter()
            .rev()
            .find(|line| line.kind == FrameKind::ReviewAction)
            .unwrap()
            .parse_payload()
            .unwrap();
        assert!(
            matches!(
                action,
                protocol::ReviewActionPayload::StartAiReview {
                    backend_kind: None,
                    mode: Some(protocol::ReviewMode::ReviewTeam),
                    expected_plan: Some(_),
                    ..
                }
            ),
            "Start must preserve the server-owned sources, not override a backend"
        );
        state
            .review_action_pending
            .update(|pending| pending.clear());
        state.host_settings_by_host.update(|hosts| {
            hosts.get_mut("h1").unwrap().review.default_mode = protocol::ReviewMode::SingleReviewer
        });
        next_tick().await;
        find_button_by_text(&container, "Run AI reviewer")
            .unwrap()
            .click();
        next_tick().await;
        let start = find_button_by_text(&container, "Start review").unwrap();
        assert!(
            start.has_attribute("disabled"),
            "Changing mode invalidates the previous preview"
        );
        let mut plan = state.review_plans.get_untracked()[&make_review().id].clone();
        plan.mode = protocol::ReviewMode::SingleReviewer;
        plan.configuration = state.host_settings_untracked("h1").unwrap().review;
        plan.assignments.clear();
        plan.unavailable_reason = Some(
            "This backend cannot fork a native context. Use Inline or an explicit team source."
                .to_owned(),
        );
        publish_review_plan(&state, "h1", &make_review().id, plan.clone());
        next_tick().await;
        assert!(start.has_attribute("disabled"));
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Use Inline or an explicit team source")
        );
        assert!(
            container
                .query_selector("[aria-label='Reviewer source']")
                .unwrap()
                .is_none(),
            "Single reviewer has no separate model/source picker"
        );
        find_button_by_text(&container, "Cancel").unwrap().click();
        next_tick().await;
        state.host_settings_by_host.update(|hosts| {
            hosts.get_mut("h1").unwrap().review.default_mode = protocol::ReviewMode::Inline
        });
        next_tick().await;
        find_button_by_text(&container, "Run AI reviewer")
            .unwrap()
            .click();
        next_tick().await;
        plan.mode = protocol::ReviewMode::Inline;
        plan.configuration = state.host_settings_untracked("h1").unwrap().review;
        plan.unavailable_reason = None;
        publish_review_plan(&state, "h1", &make_review().id, plan);
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("No reviewer agents or panel findings")
        );

        find_button_by_text(&container, "+ Add aspect")
            .unwrap()
            .click();
        next_tick().await;
        let editor = container
            .query_selector("[aria-label='Close review editor']")
            .unwrap()
            .unwrap()
            .closest("[role='dialog']")
            .unwrap()
            .unwrap();
        let name: web_sys::HtmlInputElement = editor
            .query_selector("input")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        name.set_value("Trust boundaries");
        name.dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        let guidance: web_sys::HtmlTextAreaElement = editor
            .query_selector("textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        guidance.set_value("Inspect each privilege boundary");
        guidance
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        find_button_by_text(&container, "Save aspect")
            .unwrap()
            .click();
        next_tick().await;
        let writes: Vec<protocol::Envelope> = sent_lines_joined()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|e: &protocol::Envelope| e.kind == FrameKind::SettingsWrite)
            .collect();
        let write: serde_json::Value =
            serde_json::to_value(&writes.last().unwrap().payload).unwrap();
        let op = &write["ops"][0];
        let path = op["path"].as_str().unwrap();
        let id = path.strip_prefix("/review/aspects/").unwrap().to_owned();
        let aspect: protocol::ReviewAspectConfig =
            serde_json::from_value(op["value"].clone()).unwrap();
        assert_eq!(aspect.instructions, "Inspect each privilege boundary");
        state.host_settings_by_host.update(|hosts| {
            hosts
                .get_mut("h1")
                .unwrap()
                .review
                .aspects
                .insert(id.clone(), aspect);
        });
        next_tick().await;
        let edit: web_sys::HtmlElement = container
            .query_selector("[aria-label='Edit Trust boundaries']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        edit.focus().unwrap();
        edit.click();
        next_tick().await;
        let editor = container
            .query_selector("[aria-label='Close review editor']")
            .unwrap()
            .unwrap()
            .closest("[role='dialog']")
            .unwrap()
            .unwrap();
        let name: web_sys::HtmlInputElement = editor
            .query_selector("input")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(name.value(), "Trust boundaries");
        assert!(
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element()
                .unwrap()
                .is_same_node(Some(&name))
        );
        name.set_value("Security");
        name.dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        let guidance: web_sys::HtmlTextAreaElement = editor
            .query_selector("textarea")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(guidance.value(), "Inspect each privilege boundary");
        guidance.set_value("Inspect authentication and authorization");
        guidance
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        find_button_by_text(&container, "Save aspect")
            .unwrap()
            .click();
        next_tick().await;
        let writes: Vec<protocol::Envelope> = sent_lines_joined()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|e: &protocol::Envelope| e.kind == FrameKind::SettingsWrite)
            .collect();
        let write: serde_json::Value =
            serde_json::to_value(&writes.last().unwrap().payload).unwrap();
        assert_eq!(
            write["ops"][0]["path"], path,
            "Editing retains the canonical aspect identity"
        );
        assert_eq!(
            write["ops"][0]["value"]["instructions"],
            "Inspect authentication and authorization"
        );
    }

    // Per-run provider overrides now contradict the configured reviewer lists.
    // Keep the host-default-versus-explicit-choice regression by checking that
    // this surface cannot replace the server's mode configuration at launch.
    #[wasm_bindgen_test]
    async fn run_ai_preserves_configured_reviewers_without_backend_override() {
        ensure_styles_loaded();
        record_bridge();
        let container = make_container();
        let holder = mount_sidebar(container.clone(), make_review());
        seed_host_settings(
            &holder.borrow().clone().unwrap(),
            Some(BackendKind::Antigravity),
            vec![BackendKind::Codex, BackendKind::Antigravity],
        );
        next_tick().await;
        next_tick().await;
        assert!(
            container
                .query_selector("[aria-label='Review backend']")
                .unwrap()
                .is_none(),
            "Backend choices belong to the independent mode lists, not this launch form"
        );
        find_button_by_text(&container, "Run AI reviewer")
            .unwrap()
            .click();
        next_tick().await;
        let dialog = container
            .query_selector("[role='dialog']")
            .unwrap()
            .unwrap();
        let text = dialog.text_content().unwrap();
        assert!(
            text.contains("Inline")
                && text.contains("Single reviewer")
                && text.contains("Review team")
        );
        assert!(
            text.contains("Per aspect")
                && text.contains("Per reviewer")
                && text.contains("Every combination")
        );
        let state = holder.borrow().clone().unwrap();
        publish_default_review_plan(&state, "h1", &make_review().id);
        next_tick().await;
        find_button_by_text(&container, "Start review")
            .unwrap()
            .click();
        next_tick().await;
        assert!(sent_lines_joined().contains("start_ai_review"));
    }

    /// Helper: locate a button whose visible text contains `needle`.
    /// Used so assertions live in user-perceived land (visible text)
    /// rather than internal class names.
    fn find_button_by_text(root: &HtmlElement, needle: &str) -> Option<HtmlElement> {
        let buttons = root.query_selector_all("button").ok()?;
        for i in 0..buttons.length() {
            let btn = buttons.item(i)?;
            let el: HtmlElement = btn.dyn_into().ok()?;
            if el.text_content().unwrap_or_default().contains(needle) {
                return Some(el);
            }
        }
        None
    }

    // Preserve the existing dispatch and clean-workspace gating tests on the
    // main review surface: those actions were moved out of the Git card after
    // its twelve-finding regression measured a 22,616px-tall sidebar card.
    fn mount_review_actions_surface(
        container: HtmlElement,
        roots: Vec<protocol::ProjectRootGitStatus>,
        review: Review,
    ) -> Mounted<std::rc::Rc<std::cell::RefCell<Option<AppState>>>> {
        let holder: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let holder_for_mount = holder.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            let review = review.clone();
            let rid = review.id.clone();
            let pid = review.project_id.clone();
            state
                .active_project
                .set(Some(crate::state::ActiveProjectRef {
                    host_id: "h1".to_owned(),
                    project_id: pid.clone(),
                }));
            state.connection_statuses.update(|m| {
                m.insert("h1".to_owned(), crate::state::ConnectionStatus::Connected);
            });
            state.git_status.update(|m| {
                m.insert(pid.clone(), roots.clone());
            });
            state.review_summaries.update(|m| {
                m.insert(
                    pid.clone(),
                    vec![protocol::ReviewSummary {
                        id: rid.clone(),
                        scope: protocol::ReviewSummaryScope::Workspace,
                        status: ReviewStatus::Draft,
                        origin_session_id: SessionId("s".to_owned()),
                        origin_agent_id: AgentId("a".to_owned()),
                        created_at_ms: 0,
                        updated_at_ms: 1,
                        user_comment_count: 0,
                        pending_suggestion_count: 0,
                        file_comment_counts: vec![],
                    }],
                );
            });
            state.reviews.update(|m| {
                m.insert(rid.clone(), review.clone());
            });
            seed_host_settings(&state, Some(BackendKind::Codex), vec![BackendKind::Codex]);
            *holder_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state.clone());
            view! { <ReviewCommentsSurface host_id="h1".to_owned() project_id=pid /> }
        });
        Mounted::new(handle, holder)
    }

    fn dirty_root(path: &str) -> protocol::ProjectRootGitStatus {
        root_status(
            path,
            None,
            Some(protocol::ProjectGitChangeKind::Modified),
            false,
        )
    }

    /// The main review surface hosts the AI reviewer: with a draft, a
    /// backend, and a reviewable change in any root, Run sends
    /// `StartAiReview` on the single workspace review stream regardless of
    /// how many roots there are.
    #[wasm_bindgen_test]
    async fn main_review_actions_run_ai_targets_workspace_review() {
        record_bridge();
        let container = make_container();
        let holder = mount_review_actions_surface(
            container.clone(),
            vec![dirty_root("/repo-a"), dirty_root("/repo-b")],
            make_review(),
        );
        next_tick().await;
        next_tick().await;

        container
            .query_selector("[data-test=review-actions-toggle]")
            .unwrap()
            .expect("Review actions disclosure")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;

        let btn = container
            .query_selector("[data-test=\"review-run-ai\"]")
            .unwrap()
            .expect("Run AI button must render in the main review actions");
        let btn: HtmlElement = btn.dyn_into().unwrap();
        assert!(
            !btn.has_attribute("disabled"),
            "Run AI must enable with a draft review, a backend, and a reviewable change"
        );
        btn.click();
        next_tick().await;

        let state = holder.borrow().clone().unwrap();
        publish_default_review_plan(&state, "h1", &make_review().id);
        next_tick().await;
        find_button_by_text(&container, "Start review")
            .unwrap()
            .click();
        next_tick().await;
        let sent = sent_lines_joined();
        assert!(
            sent.contains("start_ai_review"),
            "Confirmed review must send StartAiReview on the workspace stream"
        );
        let expected_stream = format!("/review/{}", make_review().id.0);
        assert!(
            sent.contains(&expected_stream),
            "StartAiReview must target the workspace review stream {expected_stream}; sent: {sent}"
        );
    }

    /// With a draft but a clean tree there is nothing for the reviewer to
    /// read, so Run is disabled and a click sends nothing; it enables
    /// reactively once a root gains an unstaged change.
    #[wasm_bindgen_test]
    async fn main_review_actions_run_ai_disabled_without_reviewable_changes() {
        record_bridge();
        let container = make_container();
        let mut review = make_review();
        review.comments.push(comment_at_line(2, "already reviewed"));
        let holder = mount_review_actions_surface(
            container.clone(),
            vec![root_status("/repo", None, None, false)],
            review,
        );
        next_tick().await;
        next_tick().await;

        container
            .query_selector("[data-test=review-actions-toggle]")
            .unwrap()
            .expect("Review actions disclosure")
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;

        let btn = container
            .query_selector("[data-test=\"review-run-ai\"]")
            .unwrap()
            .expect("Run AI button must render while a draft exists");
        let btn: HtmlElement = btn.dyn_into().unwrap();
        assert!(
            btn.has_attribute("disabled"),
            "Run AI must be disabled with no reviewable changes"
        );
        btn.click();
        next_tick().await;
        assert!(
            !sent_lines_joined().contains("start_ai_review"),
            "a clean workspace must not be able to dispatch StartAiReview"
        );

        let state = holder.borrow().clone().unwrap();
        state.git_status.update(|m| {
            m.insert(make_review().project_id.clone(), vec![dirty_root("/repo")]);
        });
        next_tick().await;
        let btn = container
            .query_selector("[data-test=\"review-run-ai\"]")
            .unwrap()
            .expect("Run AI button still present");
        let btn: HtmlElement = btn.dyn_into().unwrap();
        assert!(
            !btn.has_attribute("disabled"),
            "Run AI must enable once a root has a reviewable change"
        );
    }

    /// A comment on a committed range fetches that range's diff (not the
    /// working tree's) for its snippet, and renders the snippet once the
    /// committed response lands under the revision-pinned cache key.
    #[wasm_bindgen_test]
    async fn comments_surface_fetches_committed_diff_for_committed_comment() {
        ensure_styles_loaded();
        record_bridge();
        let container = make_container();
        let mut review = make_review();
        let mut comment = comment_at_line(2, "committed note");
        comment.location.target = protocol::ReviewTarget::CommittedDiff {
            base_oid: "1111111111111111111111111111111111111111".to_owned(),
            tip_oid: "2222222222222222222222222222222222222222".to_owned(),
        };
        review.comments.push(comment);
        let holder = mount_comments_surface(container.clone(), review, false);
        next_tick().await;
        next_tick().await;

        let sent = sent_lines_joined();
        assert!(
            sent.contains("\"kind\":\"committed_range\"")
                && sent.contains("2222222222222222222222222222222222222222")
                && sent.contains("\"path\":\"src/foo.rs\""),
            "the committed comment must fetch its range's path diff; sent: {sent}"
        );
        let labels = container.text_content().unwrap_or_default();
        assert!(
            labels.contains("committed"),
            "the entry names its committed source; got: {labels}"
        );
        assert!(
            container
                .query_selector(".review-comments-snippet")
                .unwrap()
                .is_none(),
            "no snippet before the committed diff lands"
        );

        let state = holder.borrow().clone().unwrap();
        let key = DiffKey::with_revision(
            "h1",
            ProjectId("proj-1".to_owned()),
            root_path(),
            ProjectDiffScope::Uncommitted,
            protocol::ProjectDiffRevision::CommittedRange {
                base_oid: "1111111111111111111111111111111111111111".to_owned(),
                tip_oid: "2222222222222222222222222222222222222222".to_owned(),
            },
            "src/foo.rs",
        );
        state.diff_contents.update(|m| {
            m.insert(
                key,
                DiffViewState {
                    root: root_path(),
                    scope: ProjectDiffScope::Uncommitted,
                    path: Some("src/foo.rs".to_owned()),
                    context_mode: DiffContextMode::Hunks,
                    pending: false,
                    files: diff_payload().files,
                },
            );
        });
        next_tick().await;
        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("let x = 1;"),
            "the committed snippet renders from the revision-pinned diff; got: {text}"
        );
    }
}

#[component]
pub(crate) fn ReviewDialog(
    host_id: String,
    review_id: ReviewId,
    on_start: Callback<protocol::ReviewPlan>,
    on_close: Callback<()>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let project_state = state.clone();
    let project_review = review_id.clone();
    let project = Memo::new(move |_| {
        project_state
            .reviews
            .with(|reviews| reviews.get(&project_review).map(|r| r.project_id.clone()))
    });
    let author = RwSignal::new(
        state
            .active_agent
            .get_untracked()
            .filter(|a| {
                a.host_id == host_id
                    && state.agents.with_untracked(|agents| {
                        agents.iter().any(|agent| {
                            agent.agent_id == a.agent_id
                                && agent.project_id == project.get_untracked()
                        })
                    })
            })
            .map(|a| a.agent_id),
    );
    let settings_state = state.clone();
    let settings_host = host_id.clone();
    let configuration = Memo::new(move |_| {
        settings_state
            .host_settings_by_host
            .with(|hosts| hosts.get(&settings_host).map(|s| s.review.clone()))
    });
    let environment_state = state.clone();
    let environment_host = host_id.clone();
    let launch_environment = Memo::new(move |_| {
        environment_state.host_settings_by_host.with(|hosts| {
            hosts
                .get(&environment_host)
                .map(|settings| (settings.default_backend, settings.enabled_backends.clone()))
        })
    });
    let plan_state = state.clone();
    let plan_review = review_id.clone();
    let context_state = state.clone();
    let context_host = host_id.clone();
    let author_context = Memo::new(move |_| {
        author.get().and_then(|id| {
            context_state.agents.with(|agents| {
                agents
                    .iter()
                    .find(|agent| agent.host_id == context_host && agent.agent_id == id)
                    .map(|agent| {
                        (
                            agent.session_id.clone(),
                            agent.backend_kind,
                            context_state
                                .agent_session_settings
                                .with(|settings| settings.get(&id).cloned()),
                        )
                    })
            })
        })
    });
    let plan = Memo::new(move |_| {
        plan_state.review_plans.with(|plans| {
            plans
                .get(&plan_review)
                .filter(|p| {
                    Some(&p.configuration) == configuration.get().as_ref()
                        && Some((p.default_backend, p.enabled_backends.clone()))
                            == launch_environment.get()
                        && p.author_agent_id == author.get()
                        && match (&p.fork_capability, author_context.get()) {
                            (
                                protocol::ReviewForkCapability::Supported {
                                    session_id,
                                    backend_kind,
                                    session_settings,
                                },
                                Some((session, backend, settings)),
                            ) => {
                                session.as_ref() == Some(session_id)
                                    && backend == *backend_kind
                                    && settings
                                        .as_ref()
                                        .is_none_or(|settings| settings == session_settings)
                            }
                            _ => true,
                        }
                })
                .cloned()
        })
    });
    let preview_host = host_id.clone();
    let preview_review = review_id.clone();
    Effect::new(move |_| {
        let Some(configuration) = configuration.get() else {
            return;
        };
        let author_agent_id = author.get();
        author_context.track();
        launch_environment.track();
        let host = preview_host.clone();
        let review = preview_review.clone();
        spawn_local(async move {
            if let Err(error) = send_review_action_inner(
                &host,
                review,
                ReviewActionPayload::Preview {
                    mode: configuration.default_mode,
                    author_agent_id,
                },
            )
            .await
            {
                log::error!("Could not request review preview: {error}");
            }
        });
    });
    let selection_state = state.clone();
    let selected_host = host_id.clone();
    let host_matches =
        Memo::new(move |_| selection_state.selected_host_id.get().as_ref() == Some(&selected_host));
    let author_state = state.clone();
    let author_host = host_id.clone();
    let modal = NodeRef::<leptos::html::Div>::new();
    let cancel = NodeRef::<leptos::html::Button>::new();
    let opener: StoredValue<Option<web_sys::HtmlElement>, LocalStorage> = StoredValue::new_local(
        web_sys::window()
            .and_then(|w| w.document())
            .and_then(|d| d.active_element())
            .and_then(|e| e.dyn_into().ok()),
    );
    Effect::new(move |_| {
        if let Some(button) = cancel.get() {
            let _ = button.focus();
        }
    });
    on_cleanup(move || {
        if let Some(opener) = opener.get_value() {
            let _ = opener.focus();
        }
    });
    let on_key = move |ev: web_sys::KeyboardEvent| {
        let Some(dialog) = modal.get() else {
            return;
        };
        // Nested aspect/source editors own their own focus and Escape handling.
        if ev
            .target()
            .and_then(|e| e.dyn_into::<web_sys::Element>().ok())
            .and_then(|e| e.closest("[role='dialog']").ok().flatten())
            .is_some_and(|e| !e.is_same_node(Some(&dialog)))
        {
            return;
        }
        if ev.key() == "Escape" {
            ev.prevent_default();
            ev.stop_propagation();
            on_close.run(());
        }
        if ev.key() == "Tab" {
            let Ok(nodes) = dialog.query_selector_all("button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled])") else { return; };
            let first = nodes
                .item(0)
                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
            let last = nodes
                .item(nodes.length().saturating_sub(1))
                .and_then(|e| e.dyn_into::<web_sys::HtmlElement>().ok());
            let active = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.active_element());
            if let (Some(first), Some(last), Some(active)) = (first, last, active) {
                if ev.shift_key() && active.is_same_node(Some(&first)) {
                    ev.prevent_default();
                    let _ = last.focus();
                } else if !ev.shift_key() && active.is_same_node(Some(&last)) {
                    ev.prevent_default();
                    let _ = first.focus();
                }
            }
        }
    };
    view! {
        <div class="settings-confirm-overlay">
            <div class="review-dialog" role="dialog" aria-modal="true" aria-label="Review" node_ref=modal on:keydown=on_key>
                <header><h2>"Review"</h2><button type="button" class="settings-btn" aria-label="Close review" on:click=move |_| on_close.run(())>"×"</button></header>
                <div class="review-dialog-body">
                    <crate::notices::InlineNotices scopes=vec![crate::notices::NoticeScope::Review(host_id.clone(), review_id.clone())] />
                    <label class="review-author-picker"><span>"Authoring agent"</span><select class="settings-select" aria-label="Authoring agent" prop:value=move || author.get().map(|id| id.0).unwrap_or_default()
                        on:change=move |ev| { let id = event_target_value(&ev); author.set((!id.is_empty()).then_some(protocol::AgentId(id))); }>
                        <option value="">"Choose author (required for Inline / forks)"</option>
                        {move || author_state.agents.get().into_iter().filter(|a| a.host_id == author_host && project.get().is_some() && a.project_id == project.get()).map(|a| view! { <option value=a.agent_id.0>{a.name}</option> }).collect_view()}
                    </select></label>
                    <Show when=move || host_matches.get() fallback=|| view! { <p role="alert">"Select this review’s host before editing its configuration."</p> }>
                        <crate::components::settings_panel::ReviewConfigurationFields compact=true plan=Signal::derive(move || plan.get()) />
                    </Show>
                    <section class="review-team-preview" aria-label="Team preview">
                        <h3>"Team preview"</h3>
                        {move || plan.get().map(|p| {
                            if p.mode == protocol::ReviewMode::Inline {
                                view! { <p>"Self-review in the author’s existing context. No reviewer agents or panel findings."</p> }.into_any()
                            } else {
                                p.assignments.into_iter().map(|assignment| {
                                    let aspects = assignment.aspects.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
                                    let actual_source = crate::components::settings_panel::review_source_label(&protocol::ReviewReviewerTarget::Explicit { backend_kind: assignment.backend_kind, session_settings: assignment.session_settings });
                                    let source = if assignment.fork_from_session_id.is_some() { format!("Fork current agent · {actual_source}") } else if assignment.target == protocol::ReviewReviewerTarget::ForkCurrentAgent { format!("Fresh reviewer · {actual_source}") } else { actual_source };
                                    view! { <div class="review-preview-row"><span>{if aspects.is_empty() { "General review".to_owned() } else { aspects }}</span><span>{source}</span></div> }
                                }).collect_view().into_any()
                            }
                        })}
                        <p role="status">{move || plan.get().and_then(|p| p.unavailable_reason).unwrap_or_else(|| if plan.get().is_none() { "Updating preview…".to_owned() } else { String::new() })}</p>
                    </section>
                </div>
                <footer><span>{move || plan.get().map(|p| format!("{} aspects · {} agents", p.aspects.len(), p.assignments.len()))}</span>
                    <button type="button" class="settings-btn" node_ref=cancel on:click=move |_| on_close.run(())>"Cancel"</button>
                    <button type="button" class="settings-btn settings-btn-primary" disabled=move || !host_matches.get() || plan.get().is_none_or(|p| p.unavailable_reason.is_some()) on:click=move |_| {
                        if let Some(plan) = plan.get_untracked().filter(|p| p.unavailable_reason.is_none()) { on_start.run(plan); on_close.run(()); }
                    }>"Start review"</button>
                </footer>
            </div>
        </div>
    }
}
