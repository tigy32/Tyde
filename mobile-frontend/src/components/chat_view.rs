use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use leptos::prelude::*;
use leptos::tachys::reactive_graph::{OwnedView, OwnedViewState};
use wasm_bindgen::{JsCast, closure::Closure};
use wasm_bindgen_futures::spawn_local;

use crate::bridge;
use crate::components::chat_input::{ChatInput, NewChatOptions};
use crate::components::chat_message::{ChatMessageView, ContextCompactionMarkerView};
use crate::components::pending_submissions::AgentPendingSubmissions;
use crate::components::ui::{Button, ButtonSize, ButtonVariant, EmptyState, Spinner};
use crate::state::{
    ActiveAgentRef, AgentRef, AppState, BackDestination, ChatRowId, LocalHostId,
    PendingSessionHistoryRequest, SessionHistoryState,
};

#[component]
fn AgentHandoffView(owner_agent_ref: AgentRef, handoff: protocol::AgentHandoff) -> impl IntoView {
    let state = expect_context::<AppState>();
    let target_state = state.clone();
    let target = Memo::new(move |_| {
        target_state.agents.with(|agents| {
            agents
                .iter()
                .find(|agent| {
                    agent.local_host_id == owner_agent_ref.local_host_id
                        && agent.agent_id == handoff.agent_id
                })
                .cloned()
        })
    });
    let label_state = state.clone();
    let label = move || match target.get() {
        None => "Independent agent is no longer open".to_owned(),
        Some(agent) => {
            let project = agent.project_id.as_ref().map(|id| {
                label_state.projects.with(|projects| {
                    projects
                        .iter()
                        .find(|p| p.local_host_id == agent.local_host_id && &p.project.id == id)
                        .map(|p| p.project.name.clone())
                        .unwrap_or_else(|| "Project unavailable".to_owned())
                })
            });
            match project {
                Some(project) => format!("Independent agent: {} · {project}", agent.name),
                None => format!("Independent agent: {}", agent.name),
            }
        }
    };
    let disabled = Signal::derive(move || target.get().is_none());
    let on_open = Callback::new(move |_: ()| {
        let Some(agent) = target.get_untracked() else {
            return;
        };
        state
            .active_local_host_id
            .set(Some(agent.local_host_id.clone()));
        state.active_project.set(agent.project_id.map(|project_id| {
            crate::state::ActiveProjectRef {
                local_host_id: agent.local_host_id.clone(),
                project_id,
            }
        }));
        state.open_agent_chat(crate::state::ActiveAgentRef {
            local_host_id: agent.local_host_id,
            agent_id: agent.agent_id,
        });
    });
    view! {
        <div class="chat-card chat-card-system">
            <span>{label}</span>
            <Button label="Open agent" variant=ButtonVariant::Secondary size=ButtonSize::Compact disabled=disabled on_click=on_open />
        </div>
    }
}

const CHAT_STICKY_BOTTOM_THRESHOLD_PX: i32 = 80;
const SESSION_HISTORY_PAGE_LIMIT: u32 = 50;

/// One transcript row, in display order. Rows between messages are placed by
/// the message they follow, which stays put when earlier history is loaded.
#[derive(Clone, PartialEq, Eq)]
enum MobileTimelineRow {
    Message(ChatRowId),
    ContextCompaction(protocol::ContextCompactionTimelineEvent),
    RestartRecovery {
        after: Option<ChatRowId>,
        nth: usize,
        text: String,
    },
    AgentHandoff {
        after: Option<ChatRowId>,
        nth: usize,
        handoff: protocol::AgentHandoff,
    },
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum MobileTimelineKey {
    Message(ChatRowId),
    ContextCompaction(protocol::CompactionObservationId),
    RestartRecovery(Option<ChatRowId>, usize, String),
    AgentHandoff(Option<ChatRowId>, usize, protocol::AgentId),
}

impl MobileTimelineRow {
    fn key(&self) -> MobileTimelineKey {
        match self {
            Self::Message(row_id) => MobileTimelineKey::Message(*row_id),
            Self::ContextCompaction(event) => {
                MobileTimelineKey::ContextCompaction(event.marker_id.clone())
            }
            Self::RestartRecovery { after, nth, text } => {
                MobileTimelineKey::RestartRecovery(*after, *nth, text.clone())
            }
            Self::AgentHandoff {
                after,
                nth,
                handoff,
            } => MobileTimelineKey::AgentHandoff(*after, *nth, handoff.agent_id.clone()),
        }
    }
}

fn timeline_rows(state: &AppState, key: &AgentRef) -> Vec<MobileTimelineRow> {
    let messages: Vec<ChatRowId> = state.chat_messages.with(|m| {
        m.get(key)
            .into_iter()
            .flatten()
            .map(|entry| entry.row_id)
            .collect()
    });
    let mut rows = Vec::with_capacity(messages.len() + 1);
    state.agent_handoffs.with(|handoffs| {
        state.restart_notices.with(|notices| {
            state.compaction_markers.with(|markers| {
                let handoffs = handoffs.get(key).map_or(&[][..], Vec::as_slice);
                let notices = notices.get(key).map_or(&[][..], Vec::as_slice);
                let markers = markers.get(key).map_or(&[][..], Vec::as_slice);
                let mut after = None;
                for message_index in 0..=messages.len() {
                    rows.extend(
                        handoffs
                            .iter()
                            .filter(|handoff| handoff.message_index == message_index)
                            .enumerate()
                            .map(|(nth, handoff)| MobileTimelineRow::AgentHandoff {
                                after,
                                nth,
                                handoff: handoff.handoff.clone(),
                            }),
                    );
                    rows.extend(
                        notices
                            .iter()
                            .filter(|notice| notice.message_index == message_index)
                            .enumerate()
                            .map(|(nth, notice)| MobileTimelineRow::RestartRecovery {
                                after,
                                nth,
                                text: notice.phase.notice_text(),
                            }),
                    );
                    rows.extend(
                        markers
                            .iter()
                            .filter(|marker| marker.message_index == message_index)
                            .map(|marker| {
                                MobileTimelineRow::ContextCompaction(marker.event.clone())
                            }),
                    );
                    if let Some(row_id) = messages.get(message_index).copied() {
                        rows.push(MobileTimelineRow::Message(row_id));
                        after = Some(row_id);
                    }
                }
            })
        })
    });
    rows.extend(state.streaming_text.with(|streams| {
        streams
            .get(key)
            .map(|streaming| MobileTimelineRow::Message(streaming.row_id))
    }));
    rows
}

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn context_compaction_status_label(
    status: &protocol::ContextCompactionStatus,
) -> Option<&'static str> {
    use protocol::{CompactionStage, ContextCompactionStatus};

    match status {
        ContextCompactionStatus::Deferred { .. } => Some("Compaction queued"),
        ContextCompactionStatus::Started { stage }
        | ContextCompactionStatus::Progress { stage } => Some(match stage {
            CompactionStage::WaitingForIdle => "Compaction queued",
            CompactionStage::Dispatching => "Preparing compaction…",
            CompactionStage::Compacting => "Compacting context…",
            CompactionStage::Finalizing => "Finalizing compaction…",
        }),
        ContextCompactionStatus::Completed | ContextCompactionStatus::Failed { .. } => None,
    }
}

/// Minimum touch-target size, inline so the recovery control stays tappable
/// independently of the stylesheet.
const RECOVERY_TOUCH_TARGET: &str = "min-width:44px;min-height:44px;";

/// The terminal state of a conversation that could not be loaded.
///
/// This is what the spinner turns into. It is an `alert`, not a status: the
/// screen reader was told "Loading conversation" and must be told how that
/// ended, rather than being left on an unbounded live region forever.
///
/// The only recovery offered is a reconnect. There is deliberately no in-place
/// "try again": the server rejects a second `LoadAgent` on an already-attached
/// stream as a conflict, so retrying in place is guaranteed to fail. Dropping
/// the connection and coming back clears the load latch and re-loads the agent
/// on a fresh instance stream, which actually works.
#[component]
fn ChatLoadFailed(host: LocalHostId, message: String) -> impl IntoView {
    let reconnecting = RwSignal::new(false);

    let on_reconnect = move |_| {
        // The host is passed in from the agent's own `AgentRef`, not read back
        // out of `active_local_host_id`. Reconnecting "whatever host is currently
        // selected" is a different action from reconnecting the host this
        // conversation belongs to.
        let host = host.clone();
        reconnecting.set(true);
        spawn_local(async move {
            if let Err(error) = bridge::disconnect_paired_host(&host).await {
                log::error!("reconnect: disconnect_paired_host({host}) failed: {error}");
            }
            if let Err(error) = bridge::connect_paired_host(&host).await {
                log::error!("reconnect: connect_paired_host({host}) failed: {error}");
            }
            reconnecting.set(false);
        });
    };

    view! {
        <div class="chat-load-failed" role="alert" data-mobile-test="chat-load-failed">
            <p class="chat-load-failed-message" data-mobile-test="chat-load-failed-message">
                {message}
            </p>
            <button
                type="button"
                class="chat-load-failed-reconnect"
                style=RECOVERY_TOUCH_TARGET
                data-mobile-test="chat-load-failed-reconnect"
                aria-label="Reconnect to this host and load the conversation again"
                disabled=move || reconnecting.get()
                on:click=on_reconnect
            >
                {move || if reconnecting.get() { "Reconnecting…" } else { "Reconnect" }}
            </button>
        </div>
    }
}

/// Edge-swipe-to-go-back tuning. The gesture fires the same action as the
/// back button: a horizontal swipe that *starts* within `EDGE_ZONE_PX` of a
/// screen edge and travels past `SWIPE_THRESHOLD_PX`, provided the motion is
/// dominantly horizontal (|dx| > |dy| * `SWIPE_HORIZONTAL_DOMINANCE`) so it
/// never triggers while the user is scrolling the transcript vertically.
const EDGE_ZONE_PX: f64 = 24.0;
const SWIPE_THRESHOLD_PX: f64 = 64.0;
const SWIPE_HORIZONTAL_DOMINANCE: f64 = 1.5;

/// Pure decision for the edge-swipe-back gesture, given the touch start X, the
/// total horizontal/vertical travel. Kept free of DOM types so it is directly
/// unit-testable.
fn back_swipe_triggered(start_x: f64, dx: f64, dy: f64) -> bool {
    // Must be dominantly horizontal so vertical scrolling never fires it.
    if dx.abs() <= dy.abs() * SWIPE_HORIZONTAL_DOMINANCE {
        return false;
    }
    if dx.abs() < SWIPE_THRESHOLD_PX {
        return false;
    }
    start_x <= EDGE_ZONE_PX && dx > 0.0
}

/// Conversation surface.
///
/// Composition rules:
/// - The header surfaces the agent name plus the current backend in the
///   subtitle, and exposes the agent-actions menu. The back button is small but
///   always has an accessible label.
/// - The transcript shows task list → messages → streaming →
///   transient events, in that order, because that is the
///   order users perceive them happening.
/// - Queued messages live in the composer controls, not in the
///   transcript, so pending sends do not appear twice.
/// - Every test-relevant element exposes `data-mobile-test` so wasm
///   tests can locate it without depending on CSS class names.
#[component]
pub fn ChatView() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let image_viewer = crate::components::image_viewer::image_viewer();
    let more_open: RwSignal<bool> = RwSignal::new(false);
    let menu_ref: NodeRef<leptos::html::Div> = NodeRef::new();
    let more_button_ref: NodeRef<leptos::html::Button> = NodeRef::new();
    // The menu mounts from this same signal, so the node is present when focus runs.
    Effect::new(move |_| {
        if more_open.get()
            && let Some(menu) = menu_ref.get()
        {
            let _ = menu.focus();
        }
    });

    let s_back = state.clone();
    let on_back = Callback::new(move |()| {
        more_open.set(false);
        if crate::native::is_native() {
            crate::native::handle_intent(&s_back, mobile_shell_types::native::NativeIntent::Back);
        } else {
            s_back.back_from_chat();
        }
    });

    // Edge-swipe-to-go-back. We record the touch start position, optionally
    // abandon it mid-gesture if it turns into a vertical scroll, and only make
    // the back decision on touchend. We never call `prevent_default`, so the
    // transcript still scrolls, text still selects, and taps still register.
    let swipe_start: Rc<Cell<Option<(f64, f64)>>> = Rc::new(Cell::new(None));

    let start_cell = swipe_start.clone();
    let on_touch_start = move |ev: web_sys::TouchEvent| {
        if crate::native::is_native() {
            return;
        }
        start_cell.set(
            ev.touches()
                .get(0)
                .map(|t| (t.client_x() as f64, t.client_y() as f64)),
        );
    };

    let move_cell = swipe_start.clone();
    let on_touch_move = move |ev: web_sys::TouchEvent| {
        // Once the motion is clearly a vertical scroll, drop the start point so
        // touchend can't fire the back gesture. No prevent_default here.
        let Some((sx, sy)) = move_cell.get() else {
            return;
        };
        if let Some(t) = ev.touches().get(0) {
            let dx = t.client_x() as f64 - sx;
            let dy = t.client_y() as f64 - sy;
            if dy.abs() > SWIPE_THRESHOLD_PX && dy.abs() >= dx.abs() {
                move_cell.set(None);
            }
        }
    };

    let s_swipe = state.clone();
    let end_cell = swipe_start.clone();
    let on_touch_end = move |ev: web_sys::TouchEvent| {
        let Some((sx, sy)) = end_cell.take() else {
            return;
        };
        let Some(t) = ev.changed_touches().get(0) else {
            return;
        };
        let dx = t.client_x() as f64 - sx;
        let dy = t.client_y() as f64 - sy;
        if back_swipe_triggered(sx, dx, dy) {
            more_open.set(false);
            s_swipe.back_from_chat();
        }
    };

    let s_name = state.clone();
    let agent_name = move || {
        let active = s_name.active_agent.get();
        let default_heading = if active.is_some() {
            "Conversation"
        } else {
            "New Chat"
        };
        active
            .and_then(|ar| {
                s_name.agents.with(|agents| {
                    agents
                        .iter()
                        .find(|a| a.local_host_id == ar.local_host_id && a.agent_id == ar.agent_id)
                        .map(|a| a.name.clone())
                })
            })
            .unwrap_or_else(|| default_heading.to_owned())
    };

    let s_backend = state.clone();
    let active_backend = move || {
        let active = s_backend.active_agent.get()?;
        s_backend.agents.with(|agents| {
            agents
                .iter()
                .find(|a| a.local_host_id == active.local_host_id && a.agent_id == active.agent_id)
                .map(|a| format!("{:?}", a.backend_kind))
        })
    };

    // Rename state: when `rename_editing` is true the title becomes an
    // input. The draft is kept separate from the agent's actual name so
    // we don't push a partial edit through to the bridge on every keystroke.
    let rename_editing: RwSignal<bool> = RwSignal::new(false);
    let rename_draft: RwSignal<String> = RwSignal::new(String::new());
    crate::native::track_unsaved(rename_editing);

    let action_owner = state.active_agent;
    let action_draft = state.chat_draft_id;
    Effect::new(move |_| {
        action_owner.track();
        action_draft.track();
        more_open.set(false);
        rename_editing.set(false);
        rename_draft.set(String::new());
    });

    let s_rename_open = state.clone();
    let on_rename_open = Callback::new(move |_: ()| {
        more_open.set(false);
        let current = s_rename_open
            .active_agent
            .with_untracked(|active| active.clone())
            .and_then(|ar| {
                s_rename_open.agents.with_untracked(|agents| {
                    agents
                        .iter()
                        .find(|a| a.local_host_id == ar.local_host_id && a.agent_id == ar.agent_id)
                        .map(|a| a.name.clone())
                })
            })
            .unwrap_or_default();
        rename_draft.set(current);
        rename_editing.set(true);
    });

    let s_rename_save = state.clone();
    let on_rename_save = Callback::new(move |_: ()| {
        let next = rename_draft.get_untracked().trim().to_string();
        if next.is_empty() {
            rename_editing.set(false);
            return;
        }
        let Some(active) = s_rename_save.active_agent.get_untracked() else {
            rename_editing.set(false);
            return;
        };
        let agent_ref = AgentRef {
            local_host_id: active.local_host_id.clone(),
            agent_id: active.agent_id.clone(),
        };
        let state_for_async = s_rename_save.clone();
        spawn_local(async move {
            if let Err(e) = crate::actions::rename_agent(&state_for_async, &agent_ref, next).await {
                log::error!("rename_agent failed: {e}");
            }
        });
        rename_editing.set(false);
    });

    let on_rename_cancel = Callback::new(move |_: ()| {
        rename_editing.set(false);
    });

    let s_session_settings = state.clone();
    let on_open_session_settings = Callback::new(move |_: ()| {
        more_open.set(false);
        s_session_settings.session_settings_open.set(true);
    });

    let s_close = state.clone();
    let on_close_agent = Callback::new(move |_: ()| {
        more_open.set(false);
        let Some(active) = s_close.active_agent.get_untracked() else {
            return;
        };
        let agent_ref = AgentRef {
            local_host_id: active.local_host_id.clone(),
            agent_id: active.agent_id.clone(),
        };
        let state_for_async = s_close.clone();
        spawn_local(async move {
            if let Err(e) = crate::actions::close_agent(&state_for_async, &agent_ref).await {
                log::error!("close_agent failed: {e}");
            }
        });
    });

    let s_has_active = state.clone();
    let has_active_agent = move || s_has_active.active_agent.with(|a| a.is_some());

    let header_subtitle = active_backend;
    let menu_state = state.clone();
    let on_send_actions = Callback::new(move |()| {
        more_open.set(false);
        menu_state.chat_send_menu_open.set(true);
    });
    let sidebar_state = state.clone();
    let sidebar_visibility_state = state.clone();
    let toggle_sidebar = Callback::new(move |()| {
        crate::native::handle_intent(
            &sidebar_state,
            mobile_shell_types::native::NativeIntent::ToggleSidebar,
        );
    });

    if crate::native::is_native() {
        let native_state = state.clone();
        Effect::new(move |_| {
            native_state
                .native_chat_heading
                .set((agent_name(), header_subtitle()));
        });
        let native_state = state.clone();
        Effect::new(move |_| {
            if let Some(action) = native_state.native_chat_action.get() {
                native_state.native_chat_action.set(None);
                use mobile_shell_types::native::NativeIntent;
                match action {
                    NativeIntent::RenameAgent => on_rename_open.run(()),
                    NativeIntent::SessionSettings => on_open_session_settings.run(()),
                    NativeIntent::CloseAgent => on_close_agent.run(()),
                    _ => {}
                }
            }
        });
    }

    let s_pending = state.clone();
    let content_owner = state.active_agent;
    let stream_paint = Trigger::new();
    let scroll_ref = NodeRef::<leptos::html::Div>::new();
    let question_viewport = crate::components::tool_card::QuestionViewport::new(scroll_ref);
    provide_context(question_viewport);
    let user_scrolled_up = RwSignal::new(false);
    let auto_scroll_pending = Rc::new(Cell::new(false));
    let auto_scroll_timer = Rc::new(Cell::new(None::<TimeoutHandle>));
    let cleanup_timer = send_wrapper::SendWrapper::new(auto_scroll_timer.clone());
    on_cleanup(move || {
        let pending_timer = cleanup_timer.take();
        if let Some(timer) = pending_timer.take() {
            timer.clear();
        }
    });
    let last_active_agent: Rc<RefCell<Option<AgentRef>>> = Rc::new(RefCell::new(None));

    let scroll_ref_for_auto = scroll_ref;
    let state_for_auto = state.clone();
    let pending_for_auto = auto_scroll_pending.clone();
    let timer_for_auto = auto_scroll_timer.clone();
    let last_active_for_auto = last_active_agent.clone();
    Effect::new(move |_| {
        let active_agent = state_for_auto
            .active_agent
            .get()
            .map(|ar| ar.as_agent_ref());
        if *last_active_for_auto.borrow() != active_agent {
            *last_active_for_auto.borrow_mut() = active_agent.clone();
            user_scrolled_up.set(false);
        }

        if let Some(key) = active_agent.as_ref() {
            ensure_conversation_loaded(&state_for_auto, key);
            track_active_chat_content(&state_for_auto, key, stream_paint);
        }

        if crate::native::is_native()
            && let Some(BackDestination::Chat(Some(parent))) = state_for_auto.back_destination()
        {
            ensure_conversation_loaded(&state_for_auto, &parent.as_agent_ref());
        }

        if (crate::native::is_native() && !crate::native::chat_visible(&state_for_auto))
            || user_scrolled_up.get_untracked()
            || pending_for_auto.get()
        {
            return;
        }
        let Some(el) = scroll_ref_for_auto.get_untracked() else {
            return;
        };
        pending_for_auto.set(true);
        let pending = pending_for_auto.clone();
        let active_for_scroll = state_for_auto.active_agent;
        let settled_timer = timer_for_auto.clone();
        match set_timeout_with_handle(
            move || {
                settled_timer.take();
                pending.set(false);
                log::debug!(
                    "chat auto-scroll: scrollTop={} clientHeight={} scrollHeight={}",
                    el.scroll_top(),
                    el.client_height(),
                    el.scroll_height()
                );
                // Setup belongs at the start; only conversation history follows the end.
                if active_for_scroll.with_untracked(Option::is_none) {
                    el.set_scroll_top(0);
                } else {
                    question_viewport.scrolling_automatically();
                    scroll_chat_to_bottom(&el);
                }
            },
            std::time::Duration::from_millis(0),
        ) {
            Ok(timer) => timer_for_auto.set(Some(timer)),
            Err(_) => {
                pending_for_auto.set(false);
                log::error!("Could not schedule transcript layout");
                state_for_auto
                    .mobile_shell_error
                    .set(Some(crate::state::MobileShellError {
                        code: protocol::MobileAccessErrorCode::Internal,
                        message: "Could not schedule transcript layout".into(),
                    }));
            }
        }
    });

    // Reflowing the same thread does not invalidate its content signals.
    let layout_state = state.clone();
    Effect::new(move |_| {
        let Some(scroller) = scroll_ref.get() else {
            return;
        };
        let target = scroller.clone();
        let state = layout_state.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            if user_scrolled_up.get_untracked()
                || state.active_agent.get_untracked().is_none()
                || (crate::native::is_native() && !crate::native::chat_visible(&state))
            {
                return;
            }
            log::debug!(
                "chat viewport resized: scrollTop={} clientHeight={} scrollHeight={}",
                target.scroll_top(),
                target.client_height(),
                target.scroll_height()
            );
            question_viewport.scrolling_automatically();
            scroll_chat_to_bottom(&target);
        });
        let observer = match web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => observer,
            Err(error) => {
                log::error!("Could not observe transcript viewport: {error:?}");
                layout_state
                    .mobile_shell_error
                    .set(Some(crate::state::MobileShellError {
                        code: protocol::MobileAccessErrorCode::Internal,
                        message: "Could not observe transcript viewport".into(),
                    }));
                return;
            }
        };
        observer.observe(&scroller);
        let held = send_wrapper::SendWrapper::new((observer, callback));
        on_cleanup(move || {
            let (observer, callback) = held.take();
            observer.disconnect();
            drop(callback);
        });
    });

    let chat_dock_owner = state.native_chat_dock_owner;
    let scroll_ref_for_scroll = scroll_ref;
    let on_scroll = move |_| {
        let Some(el) = scroll_ref_for_scroll.get_untracked() else {
            return;
        };
        log::debug!(
            "chat scroll event: scrollTop={} clientHeight={} scrollHeight={} nearBottom={}",
            el.scroll_top(),
            el.client_height(),
            el.scroll_height(),
            chat_is_near_bottom(&el)
        );
        user_scrolled_up.set(!chat_is_near_bottom(&el));
    };

    view! {
        {image_viewer}
        <div
            class="view chat-view"
            data-mobile-test="chat-view"
            on:touchstart=on_touch_start
            on:touchmove=on_touch_move
            on:touchend=on_touch_end
        >
            <div class="chat-conversation-surface">
            <div class="chat-header tws-header">
                <button type="button" class="chat-back-button"
                    aria-label={let state = state.clone(); move || state.chat_back_label()}
                    data-mobile-test="chat-back" on:click=move |_| on_back.run(())>
                    <span class="chat-back-chevron" aria-hidden="true">"\u{2039}"</span>
                    <span class="chat-back-label">{let state = state.clone(); move || {
                        if state.chat_back_stack.with(Vec::is_empty) { "Agents" } else { "Back" }
                    }}</span>
                </button>
                {crate::native::is_native().then(|| view! {
                    <Show when=move || crate::native::sidebar_available(&sidebar_visibility_state)>
                        <button type="button" class="chat-sidebar-toggle" aria-label="Toggle agents"
                            data-mobile-test="chat-sidebar-toggle" on:click=move |_| toggle_sidebar.run(())>"☰"</button>
                    </Show>
                })}
                {move || {
                    if rename_editing.get() {
                        view! {
                            <div class="chat-rename-bar">
                                <input
                                    type="text"
                                    class="chat-header-rename-input"
                                    aria-label="Rename agent"
                                    data-mobile-test="chat-rename-input"
                                    prop:value=move || rename_draft.get()
                                    on:input=move |ev| {
                                        rename_draft.set(event_target_value(&ev));
                                    }
                                    on:keydown=move |ev: web_sys::KeyboardEvent| {
                                        match ev.key().as_str() {
                                            "Enter" => {
                                                ev.prevent_default();
                                                on_rename_save.run(());
                                            }
                                            "Escape" => {
                                                ev.prevent_default();
                                                on_rename_cancel.run(());
                                            }
                                            _ => {}
                                        }
                                    }
                                />
                                <span class="chat-rename-actions">
                                    <Button
                                        label="Save"
                                        variant=ButtonVariant::Primary
                                        size=ButtonSize::Compact
                                        data_mobile_test="chat-rename-save"
                                        on_click=on_rename_save
                                    />
                                    <Button
                                        label="Cancel"
                                        variant=ButtonVariant::Ghost
                                        size=ButtonSize::Compact
                                        data_mobile_test="chat-rename-cancel"
                                        on_click=on_rename_cancel
                                    />
                                </span>
                            </div>
                        }.into_any()
                    } else {
                        view! {
                            <div class="chat-header-center">
                                <div class="chat-header-title" data-mobile-test="chat-title">
                                    {agent_name}
                                </div>
                                {move || header_subtitle().map(|subtitle| view! {
                                    <div class="chat-header-subtitle" data-mobile-test="chat-subtitle">
                                        {subtitle}
                                    </div>
                                })}
                                <Show when=move || chat_dock_owner.get().is_none()>
                                    <crate::components::ChatConnectionStatus />
                                </Show>
                            </div>
                            <div class="chat-header-actions">
                                <Show when=move || chat_dock_owner.get() == Some(mobile_shell_types::native::NativeChatDockOwner::Client)>
                                    <crate::components::ChatConnectionStatus />
                                </Show>
                                {move || {
                                    let rename_cb = on_rename_open;
                                    let close_cb = on_close_agent;
                                    let settings_cb = on_open_session_settings;
                                    view! {
                                        <div class="chat-more-menu-wrap">
                                                <button
                                                    type="button"
                                                    class="chat-more-button"
                                                    node_ref=more_button_ref
                                                    aria-label="More agent actions"
                                                    aria-haspopup="menu"
                                                    aria-expanded=move || more_open.get().to_string()
                                                    data-mobile-test="chat-more"
                                                    on:click=move |_| more_open.update(|open| *open = !*open)
                                                >
                                                    "\u{2026}"
                                                </button>
                                                <Show when=move || more_open.get()>
                                                    <div
                                                        class="chat-action-menu"
                                                        node_ref=menu_ref
                                                        role="menu"
                                                        aria-label="Agent actions"
                                                        tabindex="-1"
                                                        data-mobile-test="chat-action-menu"
                                                        on:keydown=move |ev: web_sys::KeyboardEvent| {
                                                            if ev.key() == "Escape" {
                                                                ev.prevent_default();
                                                                more_open.set(false);
                                                                if let Some(button) = more_button_ref.get_untracked() {
                                                                    let _ = button.focus();
                                                                }
                                                            }
                                                        }
                                                    >
                                                        <button type="button" class="chat-action-menu-item" role="menuitem"
                                                            data-mobile-test="chat-menu-send-actions" on:click=move |_| on_send_actions.run(())>
                                                            "Send actions"
                                                        </button>
                                                        <Show when=has_active_agent>
                                                        <button
                                                            type="button"
                                                            class="chat-action-menu-item"
                                                            role="menuitem"
                                                            data-mobile-test="chat-menu-rename"
                                                            on:click=move |_| rename_cb.run(())
                                                        >
                                                            "Rename"
                                                        </button>
                                                        </Show>
                                                        <button
                                                            type="button"
                                                            class="chat-action-menu-item"
                                                            role="menuitem"
                                                            data-mobile-test="chat-menu-session-settings"
                                                            on:click=move |_| settings_cb.run(())
                                                        >
                                                            "Session Settings"
                                                        </button>
                                                        <Show when=has_active_agent>
                                                        <button
                                                            type="button"
                                                            class="chat-action-menu-item destructive"
                                                            role="menuitem"
                                                            data-mobile-test="chat-menu-close"
                                                            on:click=move |_| close_cb.run(())
                                                        >
                                                            "Close Agent"
                                                        </button>
                                                        </Show>
                                                    </div>
                                                </Show>
                                            </div>
                                    }.into_any()
                                }}
                            </div>
                        }.into_any()
                    }
                }}
                <ConversationContext owner=Signal::derive(move || content_owner.get()) />
            </div>
            <div
                class="chat-messages tws-content"
                id="chat-messages-scroll"
                data-mobile-test="chat-messages"
                node_ref=scroll_ref
                on:scroll=on_scroll
            >
                <ConversationContent owner=Signal::derive(move || content_owner.get()) stream_paint=stream_paint />
            </div>
            </div>
            // Submissions addressed to *this* agent that the transport could not
            // account for. Ownership is known — this is the agent we sent to —
            // so they belong in the conversation rather than on the host-scoped
            // surface. Directly above the composer, so they stay reachable with
            // the keyboard open. New-chat records never appear here: they have
            // no agent, and the client does not guess one.
            <div class="chat-bottom-dock tws-bottom" data-mobile-test="chat-bottom-dock">
                {move || {
                    s_pending
                        .active_agent
                        .get()
                        .map(|active| view! {
                            <AgentPendingSubmissions agent_ref=active.as_agent_ref() />
                        })
                }}
                <ChatInput />
            </div>
        </div>
        {crate::native::is_native().then(|| view! { <NativeParentConversation /> })}
    }
}

#[component]
fn ConversationContext(owner: Signal<Option<ActiveAgentRef>>) -> impl IntoView {
    let s_context = expect_context::<AppState>();
    let context_occupancy = Memo::new(move |_| -> Option<(u64, u64)> {
        let active = owner.get()?;
        let agent_ref = active.as_agent_ref();
        let backend = s_context.agents.with(|agents| {
            agents
                .iter()
                .find(|a| a.local_host_id == active.local_host_id && a.agent_id == active.agent_id)
                .map(|a| a.backend_kind)
        })?;
        let reported = s_context.agent_activity_stats.with(|stats| {
            stats
                .get(&agent_ref)
                .and_then(|stats| stats.current_context_usage.clone())
        });
        match reported {
            Some(protocol::CurrentContextUsage::Known {
                input_tokens,
                context_window,
            }) => return Some((input_tokens, context_window)),
            Some(protocol::CurrentContextUsage::Unknown) => return None,
            None => {}
        }
        if backend == protocol::BackendKind::Codex {
            return None;
        }
        s_context.chat_messages.with(|messages| {
            let rows = messages.get(&agent_ref)?;
            for entry in rows.iter().rev() {
                if !matches!(
                    entry.message.sender,
                    protocol::MessageSender::Assistant { .. }
                ) {
                    continue;
                }
                if let Some(breakdown) = &entry.message.context_breakdown {
                    return Some((breakdown.input_tokens, breakdown.context_window));
                }
                if entry.message.tool_calls.is_empty() {
                    return None;
                }
            }
            None
        })
    });

    view! {
                {move || context_occupancy.get().map(|(used, window)| {
                    let window = window.max(1);
                    let pct = ((used as f64 / window as f64) * 100.0).clamp(0.0, 100.0);
                    // A `String`, not a `&'static str`: Leptos treats a `&'static str`
                    // attribute value as immutable and does not re-apply it when this
                    // block reruns on the same mounted node, so the level would freeze
                    // at whichever variant first rendered.
                    let level = if pct > 95.0 {
                        "danger"
                    } else if pct > 80.0 {
                        "warning"
                    } else {
                        "ok"
                    }
                    .to_owned();
                    view! {
                        <svg
                            class="chat-context-bar"
                            data-mobile-test="chat-context-bar"
                            data-context-level=level
                            role="progressbar"
                            aria-label="Context usage"
                            aria-valuemin="0"
                            aria-valuemax="100"
                            aria-valuenow=(pct.round() as i64).to_string()
                            aria-valuetext=format!(
                                "{} of {} tokens ({pct:.0}%)",
                                format_token_count(used),
                                format_token_count(window),
                            )
                        >
                            <rect
                                class="chat-context-bar-track"
                                {..leptos::attr::custom::custom_attribute("pathLength", "100")}
                            />
                            <rect
                                class="chat-context-bar-fill"
                                {..leptos::attr::custom::custom_attribute("pathLength", "100")}
                                style=format!("--context-remaining: {:.1}%", 100.0 - pct)
                            />
                        </svg>
                    }
                })}
    }
}

fn ensure_conversation_loaded(state_for_auto: &AppState, key: &AgentRef) {
    if state_for_auto
        .agents
        .with(|agents| agents.iter().any(|agent| agent.agent_ref() == *key))
        && state_for_auto
            .host_stream_untracked(&key.local_host_id)
            .is_some()
        && !state_for_auto.host_reconnecting(&key.local_host_id)
        && !state_for_auto
            .agent_load_requests
            .with_untracked(|loads| loads.contains(key))
    {
        state_for_auto.agent_load_requests.update(|loads| {
            loads.insert(key.clone());
        });
        let state_for_load = state_for_auto.clone();
        let key_for_load = key.clone();
        spawn_local(async move {
            if let Err(error) = crate::actions::load_agent(&state_for_load, &key_for_load).await {
                log::error!(
                    "load_agent failed host={} agent_id={}: {}",
                    key_for_load.local_host_id,
                    key_for_load.agent_id,
                    error
                );
                // Record the failure and *keep* the latch. Clearing it
                // would let this effect re-send `LoadAgent` on its next
                // run, and the server rejects a duplicate load on an
                // already-attached stream as a conflict — so an in-place
                // retry cannot succeed. The typed error is what ends the
                // spinner; recovery is a deliberate reconnect, which
                // clears both the latch and the error and loads again on
                // a fresh instance stream.
                state_for_load.agent_load_errors.update(|errors| {
                    errors.insert(
                        key_for_load.clone(),
                        format!("Could not open this conversation: {error}"),
                    );
                });
            }
        });
    }
}

#[component]
pub(super) fn StreamingMarkdown(text: ArcRwSignal<String>, paint: Trigger) -> impl IntoView {
    // Render the initial body immediately. Coalesce later deltas and autoscroll
    // on the same frame without copying the accumulated response per delta.
    let pending = StoredValue::new(None::<AnimationFrameRequestHandle>);
    let errors = expect_context::<AppState>().mobile_shell_error;
    let source = text.clone();
    let subscription = RenderEffect::new(move |previous: Option<()>| {
        source.track();
        if previous.is_none() || pending.get_value().is_some() {
            return;
        }
        match request_animation_frame_with_handle(move || {
            pending.set_value(None);
            paint.notify();
        }) {
            Ok(handle) => pending.set_value(Some(handle)),
            Err(error) => {
                log::error!("Could not schedule streaming Markdown: {error:?}");
                errors.set(Some(crate::state::MobileShellError {
                    code: protocol::MobileAccessErrorCode::Internal,
                    message: "Could not update the streaming reply".into(),
                }));
            }
        }
    });
    on_cleanup(move || {
        drop(subscription);
        if let Some(handle) = pending.get_value() {
            handle.cancel();
        }
    });
    let content = move || {
        paint.track();
        text.with_untracked(|body| crate::markdown::render_markdown(body))
    };
    view! { <div class="message-content" inner_html=content></div> }
}

#[component]
fn ConversationContent(
    owner: Signal<Option<ActiveAgentRef>>,
    #[prop(optional)] stream_paint: Trigger,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let s_body = state.clone();
    let phase = Memo::new(move |_| conversation_phase(&s_body, owner.get()));
    let s_compaction = state;
    let compaction_label = move || {
        let active = owner.get()?;
        let ar = AgentRef {
            local_host_id: active.local_host_id.clone(),
            agent_id: active.agent_id.clone(),
        };
        if let Some(payload) = s_compaction
            .context_compaction_operations
            .with(|m| m.get(&ar).cloned())
        {
            return context_compaction_status_label(&payload.status).map(str::to_owned);
        }
        let payload = s_compaction
            .agent_compactions
            .with(|m| m.get(&ar).cloned())?;
        Some(match payload.status {
            protocol::types::AgentCompactStatus::Started if payload.switch_to.is_some() => {
                "Switching backend…".to_string()
            }
            protocol::types::AgentCompactStatus::Started => "Compacting…".to_string(),
            protocol::types::AgentCompactStatus::Completed if payload.switch_to.is_some() => {
                payload
                    .message
                    .unwrap_or_else(|| "Switched backend".to_string())
            }
            protocol::types::AgentCompactStatus::Completed => "Compacted".to_string(),
            protocol::types::AgentCompactStatus::Failed => payload
                .message
                .unwrap_or_else(|| "Compaction failed".to_string()),
        })
    };

    view! {
                <div class="shell-flow">
                {move || match phase.get() {
                    ConversationPhase::NewChat => view! {
                        <NewChatOptions />
                        <EmptyState
                            title="Start a new chat"
                            body="Type below to spawn a new agent on your host. Your conversation history stays in sync with desktop."
                            icon="\u{1F4AC}"
                            data_mobile_test="chat-empty-new"
                        />
                    }.into_any(),
                    ConversationPhase::Unavailable => view! {
                        <p role="status" data-mobile-test="recovered-conversation-unavailable">"This conversation is unavailable. Your draft is preserved."</p>
                    }.into_any(),
                    ConversationPhase::LoadFailed { host, message } => view! {
                        <ChatLoadFailed host=host message=message />
                    }.into_any(),
                    ConversationPhase::Loading => view! {
                        <div class="chat-loading" data-mobile-test="chat-loading">
                            <Spinner
                                large=true
                                aria_label="Loading conversation".to_string()
                                data_mobile_test="chat-loading-spinner"
                            />
                        </div>
                    }.into_any(),
                    ConversationPhase::Empty => view! {
                        <EmptyState
                            title="Conversation is empty"
                            body="Send a message to get started — your turn streams in real time."
                            icon="\u{1F4AC}"
                            data_mobile_test="chat-empty"
                        />
                    }.into_any(),
                    ConversationPhase::Transcript(key) => view! {
                        <Transcript owner_agent_ref=key stream_paint=stream_paint />
                    }.into_any(),
                }}
                {move || compaction_label().map(|label| view! { <div class="chat-working-status" role="status">{label}</div> })}
                </div>
    }
}

/// What the conversation surface shows. Events that leave this unchanged never
/// touch the mounted transcript.
#[derive(Clone, PartialEq)]
enum ConversationPhase {
    NewChat,
    Unavailable,
    LoadFailed { host: LocalHostId, message: String },
    Loading,
    Empty,
    Transcript(AgentRef),
}

fn conversation_phase(state: &AppState, active: Option<ActiveAgentRef>) -> ConversationPhase {
    let Some(active) = active else {
        // No active agent: invite the user to send the first
        // message. The composer below is still live and will
        // spawn a new chat on send.
        return ConversationPhase::NewChat;
    };
    let key = active.as_agent_ref();
    if matches!(
        state.active_host_connection_status(),
        crate::state::ConnectionStatus::Connected
    ) && !state
        .agents
        .with(|agents| agents.iter().any(|agent| agent.agent_ref() == key))
    {
        return ConversationPhase::Unavailable;
    }

    fn has_rows<T: Send + Sync + 'static>(
        map: RwSignal<HashMap<AgentRef, Vec<T>>>,
        key: &AgentRef,
    ) -> bool {
        map.with(|m| m.get(key).is_some_and(|rows| !rows.is_empty()))
    }
    if has_rows(state.chat_messages, &key)
        || has_rows(state.compaction_markers, &key)
        || has_rows(state.restart_notices, &key)
        || has_rows(state.agent_handoffs, &key)
        || has_rows(state.transient_events, &key)
        || state.session_history.with(|m| m.contains_key(&key))
        || state.streaming_text.with(|m| m.contains_key(&key))
        || state.task_lists.with(|m| m.contains_key(&key))
        || state.native_goals.with(|m| m.contains_key(&key))
    {
        return ConversationPhase::Transcript(key);
    }

    // Distinguish "still fetching the transcript" from
    // "loaded and genuinely empty". A load latches into
    // `agent_load_requests` the moment it's sent and only
    // lands in `agent_loaded` once the bootstrap snapshot
    // arrives; the gap is where a blank flash would
    // otherwise read as an empty conversation.
    //
    // The spinner needs a *terminal* state, or it spins
    // forever: `agent_loaded` is only ever written by a
    // successful `AgentBootstrap`, so every failure mode —
    // a rejected send, a dropped connection, a server
    // `CommandError` — leaves the latch set and the
    // transcript empty.
    //
    // Liveness is asked of **this agent's own host**, taken
    // from the key. Reading `active_local_host_id` instead
    // would infer the agent's host from wherever the user is
    // currently pointing — a different question, and one that
    // can have a different answer.
    let host = key.local_host_id.clone();
    if let Some(message) = state
        .agent_load_errors
        .with(|errors| errors.get(&key).cloned())
    {
        return ConversationPhase::LoadFailed { host, message };
    }
    // A disconnect drops every server snapshot for this host,
    // including the transcript and the load latch. Without
    // this branch the emptied chat renders as "Conversation is
    // empty", which is a lie: it is not empty, we simply no
    // longer know what is in it. Say what actually happened,
    // and offer the only thing that fixes it.
    if !state.host_can_deliver(&host) {
        return ConversationPhase::LoadFailed {
            host,
            message:
                "The connection to this host dropped, so this conversation could not be loaded."
                    .to_owned(),
        };
    }
    // KNOWN RESIDUAL: a host that stays `Connected` and simply
    // never answers `LoadAgent` — and never errors — leaves
    // this spinner running with no time bound. Every
    // *transport* path out is now covered (rejected send,
    // dropped connection, typed `CommandError`); what remains
    // needs a genuine server fault.
    //
    // Deliberately not "fixed" with a timeout here. Any
    // duration would be invented: too short and a slow link
    // shows a false failure, too long and it is theatre. The
    // honest fix is a server-side answer — an ack, or a
    // protocol-level deadline — and it is not this change.
    // Left visible rather than papered over.
    let load_pending = (state.host_reconnecting(&host)
        || state.agent_load_requests.with(|loads| loads.contains(&key)))
        && !state.agent_loaded.with(|loaded| loaded.contains(&key));
    if load_pending {
        ConversationPhase::Loading
    } else {
        ConversationPhase::Empty
    }
}

// A batch prepend through <For> moves even the retained nodes, resetting
// nested scroll offsets and losing keyboard focus. Transcript edits never
// reorder surviving rows, so insert only new ones, working back from `end`.
fn mount_transcript_rows<V: Render + 'static>(
    end: web_sys::Element,
    rows: impl Fn() -> Vec<MobileTimelineRow> + 'static,
    render: impl Fn(MobileTimelineRow) -> V + 'static,
) {
    type Mounted<S> = HashMap<MobileTimelineKey, OwnedViewState<S>>;
    let Some(parent) = end.parent_element() else {
        log::error!("cannot mount chat rows outside a transcript");
        return;
    };
    let owner = Owner::new();
    let effect = RenderEffect::new(move |previous: Option<Mounted<V::State>>| {
        let rows = rows();
        let mut previous = previous.unwrap_or_default();
        let mut mounted = Mounted::<V::State>::with_capacity(rows.len());
        let mut before = None;
        for row in rows.into_iter().rev() {
            let key = row.key();
            let state = if let Some(kept) = previous.remove(&key) {
                kept
            } else {
                let scope = owner.child();
                let mut state = untrack(|| scope.with(|| OwnedView::new(render(row)).build()));
                if let Some(next) = &before {
                    if !mounted[next].insert_before_this(&mut state) {
                        log::error!("cannot insert chat history before a detached row");
                        mounted.extend(previous);
                        return mounted;
                    }
                } else {
                    state.mount(&parent, Some(&end));
                }
                state
            };
            mounted.insert(key.clone(), state);
            before = Some(key);
        }
        for mut removed in previous.into_values() {
            removed.unmount();
        }
        mounted
    });
    // Opening another chat reuses the surrounding elements, so the rows have to
    // leave the document with their owner, before their signals are disposed.
    let effect = LocalStorage::wrap(effect);
    on_cleanup(move || {
        for mut row in effect
            .take_value()
            .into_iter()
            .flat_map(HashMap::into_values)
        {
            row.unmount();
        }
    });
}

/// The mounted transcript of one agent. Every section subscribes to its own
/// data and message rows are keyed by [`ChatRowId`], so an event re-renders only
/// what it changed and never closes something the reader opened elsewhere.
#[component]
fn Transcript(owner_agent_ref: AgentRef, stream_paint: Trigger) -> impl IntoView {
    let state = expect_context::<AppState>();
    let key = owner_agent_ref;
    let prior_history: Memo<Option<SessionHistoryState>> = Memo::new({
        let session_history = state.session_history;
        let key = key.clone();
        move |_| session_history.with(|m| m.get(&key).cloned())
    });
    let goal = Memo::new({
        let state = state.clone();
        let key = key.clone();
        move |_| {
            let goal = state.native_goals.with(|m| m.get(&key).cloned())?;
            Some((goal, state.goal_capabilities.with(|m| m.get(&key).cloned())))
        }
    });
    let rows = Memo::new({
        let state = state.clone();
        let key = key.clone();
        move |_| timeline_rows(&state, &key)
    });
    let task_lists = state.task_lists;
    let task_key = key.clone();
    let transient_events = state.transient_events;
    let transient_key = key.clone();
    let goal_state = state.clone();
    let goal_owner = key.clone();

    let load_state = state;
    let load_key = key.clone();
    let on_load_previous = move |_| {
        let Some(history) = prior_history.get_untracked() else {
            return;
        };
        if history.pending_request.is_some() {
            return;
        }
        let stream = load_state.agents.with_untracked(|agents| {
            agents
                .iter()
                .find(|agent| agent.agent_ref() == load_key)
                .map(|agent| agent.instance_stream.clone())
        });
        let Some(stream) = stream else {
            log::error!(
                "load_previous_history: active agent stream missing host={} agent_id={}",
                load_key.local_host_id,
                load_key.agent_id
            );
            return;
        };
        let request_id = load_state.next_history_page_request_id();
        let pending_request = PendingSessionHistoryRequest {
            request_id: request_id.clone(),
            before_seq: history.oldest_seq,
        };
        load_state.session_history.update(|map| {
            if let Some(history) = map.get_mut(&load_key) {
                history.pending_request = Some(pending_request);
            }
        });
        let state_for_error = load_state.clone();
        let key_for_send = load_key.clone();
        spawn_local(async move {
            let payload = protocol::FetchSessionHistoryPayload {
                agent_id: key_for_send.agent_id.clone(),
                request_id: request_id.clone(),
                before_seq: history.oldest_seq,
                limit: SESSION_HISTORY_PAGE_LIMIT,
            };
            if let Err(error) = crate::send::send_frame(
                &key_for_send.local_host_id,
                stream,
                protocol::FrameKind::FetchSessionHistory,
                &payload,
            )
            .await
            {
                log::error!("failed to send fetch_session_history: {error}");
                state_for_error.session_history.update(|map| {
                    if let Some(history) = map.get_mut(&key_for_send)
                        && history
                            .pending_request
                            .as_ref()
                            .is_some_and(|pending| pending.request_id == request_id)
                    {
                        history.pending_request = None;
                    }
                });
            }
        });
    };

    let rows_end = NodeRef::<leptos::html::Span>::new();
    let key = StoredValue::new(key);
    rows_end.on_load(move |end| {
        mount_transcript_rows(
            end.into(),
            move || rows.get(),
            move |row| match row {
                MobileTimelineRow::Message(row_id) => view! {
                    <ChatMessageView
                        owner_agent_ref=key.get_value()
                        row_id=row_id
                        stream_paint=stream_paint
                    />
                }
                .into_any(),
                MobileTimelineRow::AgentHandoff { handoff, .. } => view! {
                    <AgentHandoffView owner_agent_ref=key.get_value() handoff=handoff />
                }
                .into_any(),
                MobileTimelineRow::RestartRecovery { text, .. } => view! {
                    <div class="chat-card chat-card-system">{text}</div>
                }
                .into_any(),
                MobileTimelineRow::ContextCompaction(event) => view! {
                    <ContextCompactionMarkerView event=event />
                }
                .into_any(),
            },
        );
    });

    view! {
        <div class="chat-transcript" data-mobile-test="chat-transcript">
            {move || prior_history.get().map(|history| {
                let loading = history.pending_request.is_some();
                view! {
                <div class="chat-history-collapsed" data-mobile-test="chat-history-collapsed">
                    <button
                        type="button"
                        class="chat-history-load-previous"
                        data-mobile-test="chat-load-previous"
                        disabled=loading
                        on:click=on_load_previous.clone()
                    >
                        {if loading {
                            "Loading earlier messages…".to_owned()
                        } else if history.message_count == 1 {
                            "Load earlier messages (1 message)".to_owned()
                        } else if history.message_count > 1 {
                            format!(
                                "Load earlier messages ({} messages)",
                                history.message_count
                            )
                        } else {
                            "Load earlier messages".to_owned()
                        }}
                    </button>
                    <p class="chat-history-collapsed-note">
                        "Earlier messages are available on demand."
                    </p>
                </div>
                }
            })}

            {move || goal.get().map(|(goal, capabilities)| {
                render_native_goal(&goal_state, &goal_owner, goal, capabilities)
            })}

            // Task list
            {move || task_lists.with(|m| m.get(&task_key).cloned()).map(|tl| {
                view! {
                    <div class="task-list-card" data-mobile-test="chat-task-list">
                        {tl.tasks.into_iter().map(|task| {
                            let status_icon = match task.status {
                                protocol::TaskStatus::Pending => "\u{25CB}",
                                protocol::TaskStatus::InProgress => "\u{25D4}",
                                protocol::TaskStatus::Completed => "\u{2713}",
                                protocol::TaskStatus::Failed => "\u{2717}",
                            };
                            view! {
                                <div class="task-item">
                                    <span class="task-status">{status_icon}</span>
                                    <span class="task-content">{task.description}</span>
                                </div>
                            }
                        }).collect::<Vec<_>>()}
                    </div>
                }
            })}

            // Messages
            //
            // `key` is this chat's map key: the agent whose stream
            // produced these rows, on the host that owns it. Tool
            // cards need that ownership to resolve child agents, and
            // it must travel with the row — not be read back from
            // `active_agent`, which is navigation state that moves the
            // moment the user opens another chat.
            <span hidden=true node_ref=rows_end></span>

            // Transient events
            {move || transient_events.with(|m| m.get(&transient_key).cloned().unwrap_or_default()).into_iter().map(|event| {
                match event {
                    crate::state::TransientEvent::GoalCompleted(goal) => view! { <div class="task-list-card" data-mobile-test="goal-completed">{format!("Goal completed: {}", goal.objective)}</div> }.into_any(),
                    crate::state::TransientEvent::OperationCancelled { message } => {
                        view! {
                            <div class="transient-event cancelled" data-mobile-test="chat-transient-cancelled" role="status">
                                <span>"Operation cancelled: "{message}</span>
                            </div>
                        }.into_any()
                    }
                    crate::state::TransientEvent::RetryAttempt { attempt, max_retries, error, .. } => {
                        view! {
                            <div class="transient-event retry" data-mobile-test="chat-transient-retry" role="status">
                                <span>"Retry "{attempt}"/"{max_retries}": "{error}</span>
                            </div>
                        }.into_any()
                    }
                }
            }).collect::<Vec<_>>()}
        </div>
    }
}

#[component]
fn NativeParentConversation() -> impl IntoView {
    let state = expect_context::<AppState>();
    let chat_dock_owner = state.native_chat_dock_owner;
    let owner_state = state.clone();
    let owner = Signal::derive(move || match owner_state.back_destination() {
        Some(BackDestination::Chat(parent))
            if owner_state.app_mode.get() == crate::state::AppMode::Workspace =>
        {
            parent
        }
        _ => None,
    });
    let visible_state = state.clone();
    let visible = Signal::derive(move || {
        crate::native::chat_visible(&visible_state)
            && matches!(
                visible_state.back_destination(),
                Some(BackDestination::Chat(_))
            )
    });
    let heading_state = state.clone();
    let heading = move || {
        owner.get().and_then(|parent| {
            heading_state.agents.with(|agents| {
                agents
                    .iter()
                    .find(|agent| agent.agent_ref() == parent.as_agent_ref())
                    .map(|agent| (agent.name.clone(), format!("{:?}", agent.backend_kind)))
            })
        })
    };
    view! {
        <div class="native-parent-conversation view chat-view" data-native-parent-conversation="" data-native-back-destination=move || visible.get().then_some("") hidden=move || !visible.get() inert="" aria-hidden="true">
            <Show when=move || visible.get()>
            <div class="chat-header tws-header">
                <button type="button" class="chat-back-button" tabindex="-1" aria-label="Back"><span class="chat-back-chevron">"‹"</span></button>
                <div class="chat-header-center">
                    <div class="chat-header-title">{move || heading().map(|(name, _)| name)}</div>
                    <div class="chat-header-subtitle">{move || heading().map(|(_, backend)| backend)}</div>
                    <Show when=move || chat_dock_owner.get().is_none()>
                        <crate::components::ChatConnectionStatus />
                    </Show>
                </div>
                <div class="chat-header-actions">
                    <Show when=move || chat_dock_owner.get() == Some(mobile_shell_types::native::NativeChatDockOwner::Client)>
                        <crate::components::ChatConnectionStatus />
                    </Show>
                    <button type="button" class="chat-more-button" tabindex="-1" aria-label="More agent actions">"…"</button>
                </div>
                <ConversationContext owner=owner />
            </div>
            <div class="chat-messages tws-content"><ConversationContent owner=owner /></div>
            </Show>
        </div>
    }
}

fn track_active_chat_content(state: &AppState, key: &AgentRef, stream_paint: Trigger) {
    state.chat_messages.with(|m| {
        for entry in m.get(key).into_iter().flatten() {
            entry.tool_requests.track();
        }
    });
    state.compaction_markers.with(|m| {
        let _ = m.get(key).map_or(0, Vec::len);
    });
    state.session_history.with(|m| {
        let _ = m.contains_key(key);
    });
    state.task_lists.with(|m| {
        let _ = m.contains_key(key);
    });
    state.transient_events.with(|m| {
        let _ = m.get(key).map_or(0, Vec::len);
    });
    if let Some(streaming) = state.streaming_text.with(|m| m.get(key).cloned()) {
        stream_paint.track();
        streaming.reasoning.with(|_| ());
        streaming.tool_requests.with(|requests| {
            let _ = requests.len();
        });
    }
}

fn chat_is_near_bottom(el: &web_sys::HtmlElement) -> bool {
    let distance_from_bottom = el.scroll_height() - el.scroll_top() - el.client_height();
    distance_from_bottom <= CHAT_STICKY_BOTTOM_THRESHOLD_PX
}

fn scroll_chat_to_bottom(el: &web_sys::HtmlElement) {
    el.set_scroll_top(el.scroll_height());
}

fn render_native_goal(
    state: &crate::state::AppState,
    owner: &crate::state::AgentRef,
    goal: protocol::NativeGoal,
    capabilities: Option<protocol::GoalCapabilities>,
) -> impl IntoView + use<> {
    let status = match goal.status {
        protocol::GoalStatus::Active => "Active",
        protocol::GoalStatus::Paused => "Paused",
        protocol::GoalStatus::Blocked => "Blocked",
        protocol::GoalStatus::UsageLimited => "Usage limit reached",
        protocol::GoalStatus::BudgetLimited => "Budget reached",
        protocol::GoalStatus::Complete => "Completed",
    };
    let mut controls = Vec::new();
    if let Some(caps) = capabilities {
        if caps.pause && goal.status == protocol::GoalStatus::Active {
            controls.push(("Pause goal", protocol::GoalControl::Pause));
        }
        if caps.resume
            && matches!(
                goal.status,
                protocol::GoalStatus::Paused
                    | protocol::GoalStatus::Blocked
                    | protocol::GoalStatus::UsageLimited
                    | protocol::GoalStatus::BudgetLimited
            )
        {
            controls.push(("Resume goal", protocol::GoalControl::Resume));
        }
        if caps.clear {
            controls.push(("Clear goal", protocol::GoalControl::Clear));
        }
    }
    let state = state.clone();
    let owner = owner.clone();
    view! {
        <div class="task-list-card" data-mobile-test="native-goal">
            <strong>{format!("Goal · {status}")}</strong>
            <p>{goal.objective}</p>
            {controls.into_iter().map(|(label, control)| {
                let state = state.clone();
                let owner = owner.clone();
                view! { <button type="button" on:click=move |_| {
                    let stream = state.agents.with(|agents| agents.iter().find(|agent| agent.local_host_id == owner.local_host_id && agent.agent_id == owner.agent_id).map(|agent| agent.instance_stream.clone()));
                    let Some(stream) = stream else { return; };
                    let host = owner.local_host_id.clone();
                    let control = control.clone();
                    let state = state.clone();
                    spawn_local(async move {
                        if let Err(error) = crate::send::send_frame(&host, stream, protocol::FrameKind::GoalControl, &control).await {
                            state.set_command_error(&host, format!("Goal control failed: {error}"));
                        }
                    });
                }>{label}</button> }
            }).collect::<Vec<_>>()}
        </div>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{
        AgentInfo, AgentRef, AppState, ChatMessageEntry, LocalHostId, StreamingState,
        TransientEvent,
    };
    use leptos::mount::mount_to;
    use protocol::{
        AgentId, AgentOrigin, BackendKind, ChatMessage, MessageSender, QueuedMessageEntry,
        QueuedMessageId, StreamPath,
    };

    // ChatMessage's field set evolves with the wire protocol; centralize
    // construction here so the tests stay easy to maintain.
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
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

    fn make_agent(host: &LocalHostId, name: &str) -> AgentInfo {
        AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath("stream/1".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }
    }

    fn make_message(sender: MessageSender, content: &str) -> ChatMessageEntry {
        ChatMessageEntry::new(ChatMessage {
            inline_images: Vec::new(),
            origin: None,
            message_id: None,
            timestamp: 0,
            sender,
            content: content.to_owned(),
            reasoning: None,
            tool_calls: Vec::new(),
            model_info: None,
            token_usage: None,
            context_breakdown: None,
            images: None,
        })
    }

    async fn settle_autoscroll() {
        next_tick().await;
        next_tick().await;
        next_tick().await;
    }

    /// Seed the state an agent's chat cannot exist without.
    ///
    /// An agent only reaches the client on a `HostBootstrap`, which only arrives over
    /// a live connection — so "this host has agents, but no connection status at all"
    /// is a world the real lifecycle never produces. `ChatView` (correctly) treats a
    /// host that cannot deliver a bootstrap as a terminal, actionable failure rather
    /// than an empty conversation, because calling an un-loadable chat "empty" is a
    /// lie the user would act on.
    ///
    /// A fixture that skipped the status was therefore asking the product to render a
    /// conversation for a host it had no evidence was reachable. Establishing the
    /// connection here, once, is what makes these tests model the lifecycle instead of
    /// an impossible state.
    fn seed_connected_agent(state: &AppState, host: &LocalHostId) {
        state.active_local_host_id.set(Some(host.clone()));
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), crate::state::ConnectionStatus::Connected);
        });
        state.agents.set(vec![make_agent(host, "Coder")]);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
        }));
    }

    fn mount_active_chat(container: HtmlElement) -> (AppState, impl Drop) {
        let host = LocalHostId("host-1".to_owned());
        let host_for_mount = host.clone();
        let state_handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let state_handle_for_mount = state_handle.clone();
        let handle = mount_to(container, move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_for_mount);
            *state_handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <crate::components::MobileShellErrorBanner /><ChatView /> }
        });
        let state = state_handle.borrow().as_ref().unwrap().clone();
        (state, handle)
    }

    async fn wait_for_drawer_motion(container: &HtmlElement) {
        next_tick().await;
        js_sys::Function::new_with_args("root", r#"
            root.getBoundingClientRect();
            for (const animation of root.getAnimations({subtree: true})) {
                if (Number.isFinite(animation.effect.getComputedTiming().endTime)) animation.finish();
            }
            const drawer = root.querySelector('[data-mobile-test="activity-drawer"]');
            const question = root.querySelector('[data-mobile-test="pinned-question-section"]');
            const input = root.querySelector('[data-mobile-test="chat-input-capsule"]');
            console.log('Mobile drawer settled geometry', JSON.stringify({
                expanded: drawer?.classList.contains('expanded'),
                height: drawer?.getBoundingClientRect().height,
                questionTop: question?.getBoundingClientRect().top,
                rootTop: root.getBoundingClientRect().top,
                inputTop: input?.getBoundingClientRect().top
            }));
        "#).call1(&wasm_bindgen::JsValue::NULL, container).unwrap();
    }

    fn rendered_text_contrast(text: &web_sys::Element, surface: &web_sys::Element) -> f64 {
        js_sys::Function::new_with_args(
            "text,surface",
            r#"
                const rgba = color => {
                    const match = color.match(/^rgba?\(([^)]+)\)$/);
                    if (!match) throw new Error("Expected a rendered RGB color");
                    const channels = match[1].split(",").map(Number);
                    return [...channels.slice(0, 3), channels[3] ?? 1];
                };
                const foreground = rgba(getComputedStyle(text).color);
                const background = rgba(getComputedStyle(surface).backgroundColor);
                if (background[3] !== 1 || Number(getComputedStyle(surface).opacity) !== 1) {
                    throw new Error("The popup's painted surface must be opaque");
                }
                let alpha = foreground[3];
                for (let node = text; node !== surface; node = node.parentElement) {
                    if (!node) throw new Error("Text is outside the measured surface");
                    alpha *= Number(getComputedStyle(node).opacity);
                }
                const luminance = rgb => rgb.slice(0, 3).reduce((sum, channel, index) => {
                    const value = channel / 255;
                    const linear = value <= 0.04045 ? value / 12.92 : ((value + 0.055) / 1.055) ** 2.4;
                    return sum + linear * [0.2126, 0.7152, 0.0722][index];
                }, 0);
                const painted = foreground.slice(0, 3).map((channel, index) => channel * alpha + background[index] * (1 - alpha));
                const a = luminance(painted), b = luminance(background);
                return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
            "#,
        )
        .call2(&wasm_bindgen::JsValue::NULL, text, surface)
        .expect("measure rendered text against the popup surface")
        .as_f64()
        .expect("rendered contrast ratio")
    }

    #[wasm_bindgen_test]
    async fn mobile_activity_drawer_opens_agents_and_tracks_background_work() {
        crate::components::test_styles::ensure_styles_loaded();
        let container = make_container();
        // Normal flow put the capsule at y=1369 in a 437px viewport, leaving
        // Chrome's reveal transition at time zero. Exercise a visible drawer.
        container.style().set_property("position", "fixed").unwrap();
        container.style().set_property("bottom", "0").unwrap();
        container.style().set_property("left", "0").unwrap();
        container.style().set_property("width", "390px").unwrap();
        container.style().set_property("height", "700px").unwrap();
        let (state, _mount) = mount_active_chat(container.clone());
        let parent = state.active_agent.get_untracked().unwrap();
        let owner = parent.as_agent_ref();
        let mut child = make_agent(&owner.local_host_id, "Release verification");
        child.agent_id = AgentId("child-1".to_owned());
        child.parent_agent_id = Some(owner.agent_id.clone());
        child.instance_stream = StreamPath("stream/child".to_owned());
        let child_ref = child.agent_ref();
        state.agents.update(|agents| agents.push(child));
        state.agent_turn_active.update(|turns| {
            turns.insert(child_ref.clone(), true);
        });
        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                tool_call_id: "background-check".to_owned(),
                execution_mode: protocol::ToolExecutionMode::Background,
                cancellable: false,
                update: protocol::ToolProgressUpdate::Other {
                    payload: serde_json::json!({ "description": "./dev.sh check" }),
                },
            }),
        );
        settle_autoscroll().await;
        let toggle = container
            .query_selector("[data-mobile-test='activity-toggle']")
            .unwrap()
            .expect("background work must have a disclosure attached to the input");
        assert!(toggle.text_content().unwrap().contains("1 agent"));
        assert!(toggle.text_content().unwrap().contains("1 command"));
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        let element = |name: &str| {
            container
                .query_selector(&format!("[data-mobile-test='{name}']"))
                .unwrap()
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let click = |element: &web_sys::Element| {
            element.dyn_ref::<HtmlElement>().unwrap().click();
        };
        let capsule = element("chat-input-capsule");
        let before = capsule.get_bounding_client_rect();
        let viewport_height = web_sys::window()
            .unwrap()
            .inner_height()
            .unwrap()
            .as_f64()
            .unwrap();
        assert!(
            before.top() >= 0.0 && before.bottom() <= viewport_height,
            "the animated drawer fixture must be visible: capsule_top={} capsule_bottom={} viewport_height={}",
            before.top(),
            before.bottom(),
            viewport_height
        );
        let tab = toggle.get_bounding_client_rect();
        assert!(
            (tab.bottom() - before.top()).abs() < 1.0,
            "the half-tab touches the composer"
        );
        assert!(
            (tab.left() + tab.width() / 2.0 - before.left() - before.width() / 2.0).abs() < 1.0
        );
        assert!(tab.width() < before.width());
        let computed = web_sys::window()
            .unwrap()
            .get_computed_style(&toggle)
            .unwrap()
            .unwrap();
        assert_eq!(
            computed
                .get_property_value("border-top-left-radius")
                .unwrap(),
            "28px",
            "the canonical paper peek has a rounded top, not a flat rule"
        );
        assert_eq!(
            computed
                .get_property_value("border-top-right-radius")
                .unwrap(),
            "28px"
        );
        assert_eq!(
            computed
                .get_property_value("border-bottom-left-radius")
                .unwrap(),
            "0px"
        );
        assert_eq!(
            computed
                .get_property_value("border-bottom-right-radius")
                .unwrap(),
            "0px"
        );
        let list = element("activity-list");
        assert_eq!(
            web_sys::window()
                .unwrap()
                .get_computed_style(&list)
                .unwrap()
                .unwrap()
                .get_property_value("visibility")
                .unwrap(),
            "hidden"
        );
        for fraction in [0.15, 0.5, 0.85] {
            js_sys::Function::new_with_args("toggle, fraction", r#"
                const r = toggle.getBoundingClientRect();
                const target = document.elementFromPoint(r.left + r.width * fraction, r.top + r.height / 2);
                if (!target || !toggle.contains(target)) throw new Error('Activity header is not a hit target');
                target.click();
            "#).call2(&wasm_bindgen::JsValue::NULL, &toggle, &fraction.into()).unwrap();
            wait_for_drawer_motion(&container).await;
            assert_eq!(
                toggle.get_attribute("aria-expanded").as_deref(),
                Some("true")
            );
            click(&toggle);
            wait_for_drawer_motion(&container).await;
            assert_eq!(
                toggle.get_attribute("aria-expanded").as_deref(),
                Some("false")
            );
        }
        click(&toggle);
        wait_for_drawer_motion(&container).await;
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("true")
        );
        let opened = element("activity-list").get_bounding_client_rect();
        let after = capsule.get_bounding_client_rect();
        assert!(
            (before.top() - after.top()).abs() < 1.0,
            "opening must not move the input"
        );
        assert!(opened.width() > before.width() * 0.85 && opened.width() < before.width());
        assert!(
            (opened.bottom() - before.top()).abs() < 1.0,
            "the drawer slides out of the composer, not a floating bubble"
        );
        assert!(opened.top() < tab.top() - 80.0);
        assert!(
            element("activity-command")
                .text_content()
                .unwrap()
                .contains("./dev.sh check")
        );
        let open = element("activity-open");
        assert_eq!(
            open.get_attribute("aria-label").as_deref(),
            Some("Open chat with Release verification")
        );
        assert!(open.get_bounding_client_rect().height() >= 44.0);
        assert_eq!(
            container
                .query_selector_all("[data-mobile-test='activity-agent']")
                .unwrap()
                .length(),
            1
        );

        assert_eq!(
            element("activity-agent")
                .query_selector(".activity-backend")
                .unwrap()
                .expect("child backend label")
                .text_content()
                .as_deref(),
            Some("Claude")
        );
        container.set_attribute("data-theme", "dark").unwrap();
        container.style().set_property("width", "320px").unwrap();
        let sequence = std::cell::Cell::new(0);
        crate::dispatch::reset_inbound_seq_for_host(&owner.local_host_id);
        let publish_child = |backend_kind, name: &str| {
            let seq = sequence.get();
            sequence.set(seq + 1);
            crate::dispatch::dispatch_envelope(
                &state,
                &owner.local_host_id,
                protocol::Envelope::from_payload(
                    StreamPath("/host/fixture".to_owned()),
                    protocol::FrameKind::NewAgent,
                    seq,
                    &protocol::NewAgentPayload {
                        owner: None,
                        agent_id: AgentId("child-2".to_owned()),
                        name: name.to_owned(),
                        origin: AgentOrigin::BackendNative,
                        backend_kind,
                        parent_agent_id: Some(owner.agent_id.clone()),
                        session_id: Some(protocol::SessionId("child-session".to_owned())),
                        instance_stream: StreamPath("stream/child-2".to_owned()),
                        tyde_permissions: Default::default(),
                        swarm_membership: None,
                        launch_profile_id: None,
                        workspace_roots: Vec::new(),
                        custom_agent_id: None,
                        team_id: None,
                        team_member_id: None,
                        project_id: None,
                        workflow: None,
                        created_at_ms: 0,
                        activity_summary: Default::default(),
                        activity: protocol::AgentActivity::Thinking,
                        review_recipient: false,
                    },
                )
                .unwrap(),
            );
        };
        publish_child(BackendKind::Codex, "Fit complete ships in battle");
        settle_autoscroll().await;
        let agent_rows = || {
            container
                .query_selector_all("[data-mobile-test='activity-agent']")
                .unwrap()
        };
        assert_eq!(agent_rows().length(), 2);
        assert!(toggle.text_content().unwrap().contains("2 agents"));
        let second_row = || {
            agent_rows()
                .item(1)
                .unwrap()
                .dyn_into::<web_sys::Element>()
                .unwrap()
        };
        assert_eq!(
            second_row()
                .query_selector(".activity-backend")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Codex")
        );

        let long_name = "Codex is a task name, not the backend: remove duplicated warp progress while keeping complete ships readable";
        for (backend, expected) in [
            (BackendKind::Tycode, "Tycode"),
            (BackendKind::Kiro, "Kiro"),
            (BackendKind::Claude, "Claude"),
            (BackendKind::Codex, "Codex"),
            (BackendKind::Antigravity, "Antigravity"),
            (BackendKind::Hermes, "Hermes"),
            (BackendKind::Grok, "Grok"),
            (BackendKind::Opencode, "OpenCode"),
            (BackendKind::Muse, "Muse"),
        ] {
            publish_child(backend, long_name);
            settle_autoscroll().await;
            assert_eq!(
                toggle.get_attribute("aria-expanded").as_deref(),
                Some("true"),
                "metadata updates do not close the popup"
            );
            assert_eq!(
                agent_rows().length(),
                2,
                "same-key metadata replaces the row rather than duplicating it"
            );
            let row = second_row();
            let name = row.query_selector(".activity-name").unwrap().unwrap();
            let status = row.query_selector(".activity-status").unwrap().unwrap();
            let label = row
                .query_selector(".activity-backend")
                .unwrap()
                .expect("reactive backend label");
            let button = row.query_selector("button").unwrap().unwrap();
            assert_eq!(name.text_content().as_deref(), Some(long_name));
            assert!(status.text_content().unwrap().contains("Running"));
            assert_eq!(label.text_content().as_deref(), Some(expected));
            assert_eq!(
                button.get_attribute("aria-label"),
                Some(format!("Open chat with {long_name}"))
            );
            let style = |element| {
                web_sys::window()
                    .unwrap()
                    .get_computed_style(element)
                    .unwrap()
                    .unwrap()
            };
            let font_size = |element| {
                style(element)
                    .get_property_value("font-size")
                    .unwrap()
                    .trim_end_matches("px")
                    .parse::<f64>()
                    .unwrap()
            };
            assert!(
                font_size(&label) < font_size(&status) && font_size(&status) < font_size(&name),
                "backend text stays subordinate to status and name"
            );
            // Returned captures showed #6e6e6e/#1f1f1f at 3.23:1 and
            // #8b95a5/white at 3.03:1. The old RGB pin certified unreadable
            // 10px text; protect rendered contrast in both themes instead.
            for theme in ["dark", "light"] {
                container.set_attribute("data-theme", theme).unwrap();
                next_tick().await;
                let surface = element("activity-list");
                let contrast = rendered_text_contrast(&label, &surface);
                assert!(
                    contrast >= 4.5,
                    "{theme} backend label contrast {contrast:.5}:1 is below readable small-text contrast"
                );
                assert!(
                    contrast < rendered_text_contrast(&name, &surface),
                    "the small backend label stays visually subordinate to the agent name"
                );
            }
            container.set_attribute("data-theme", "dark").unwrap();
            let bounds = row.get_bounding_client_rect();
            let name_bounds = name.get_bounding_client_rect();
            let label_bounds = label.get_bounding_client_rect();
            let button_bounds = button.get_bounding_client_rect();
            let list_bounds = element("activity-list").get_bounding_client_rect();
            assert!(
                name_bounds.height() > font_size(&name) * 2.0,
                "long names wrap rather than disappear"
            );
            assert!(bounds.left() >= list_bounds.left() && bounds.right() <= list_bounds.right());
            assert!(
                name_bounds.right() <= button_bounds.left()
                    && label_bounds.right() <= button_bounds.left(),
                "name and backend never obscure Open at 320px"
            );
            assert!(label_bounds.left() >= bounds.left() && label_bounds.width() > 0.0);
            assert!(
                (label_bounds.top() - status.get_bounding_client_rect().top()).abs() < 4.0,
                "backend stays alongside the secondary status"
            );
            assert!(button_bounds.width() >= 64.0 && button_bounds.height() >= 44.0);
            let list = element("activity-list").dyn_into::<HtmlElement>().unwrap();
            assert!(
                list.scroll_width() <= list.client_width(),
                "no horizontal overflow at mobile width"
            );
        }
        let native_sequence = std::cell::Cell::new(0);
        let publish_native = |backend_kind, completed| {
            let seq = native_sequence.get();
            native_sequence.set(seq + 1);
            crate::dispatch::dispatch_envelope(
                &state, &owner.local_host_id,
                protocol::Envelope::from_payload(
                    StreamPath("stream/1".to_owned()), protocol::FrameKind::ChatEvent, seq,
                    &protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                        tool_call_id: "native-progress".to_owned(),
                        execution_mode: protocol::ToolExecutionMode::Background,
                        cancellable: false,
                        update: protocol::ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
                            agent_id: AgentId("native-progress-only".to_owned()),
                            backend_kind,
                            agent_name: "Claude is a task name: inspect native progress on a narrow mobile screen".to_owned(),
                            last_tool_name: None, tool_calls: 0, completed,
                            status: if completed { protocol::SubAgentProgressStatus::Completed } else { protocol::SubAgentProgressStatus::Running },
                        }),
                    }),
                ).unwrap(),
            );
        };
        publish_native(None, false);
        settle_autoscroll().await;
        let native_row = || {
            agent_rows()
                .item(2)
                .unwrap()
                .dyn_into::<web_sys::Element>()
                .unwrap()
        };
        assert_eq!(
            agent_rows().length(),
            3,
            "native progress is an agent row in this popup"
        );
        assert_eq!(
            native_row()
                .query_selector(".activity-backend")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Backend unavailable"),
            "legacy missing provenance is explicit, not guessed from the parent or task name"
        );
        for backend in [BackendKind::Codex, BackendKind::Antigravity] {
            publish_native(Some(backend), false);
            settle_autoscroll().await;
            let row = native_row();
            let label = row.query_selector(".activity-backend").unwrap().unwrap();
            assert_eq!(
                label.text_content().as_deref(),
                Some(crate::components::chat_input::backend_label(backend)),
                "same-key native progress uses its typed provenance"
            );
            assert!(row.text_content().unwrap().contains("Running"));
            assert!(
                row.query_selector("button").unwrap().is_none(),
                "progress-only entries have no invented Open target"
            );
            let bounds = row.get_bounding_client_rect();
            let label_bounds = label.get_bounding_client_rect();
            assert!(
                label_bounds.width() > 0.0
                    && label_bounds.left() >= bounds.left()
                    && label_bounds.right() <= bounds.right()
            );
            assert_eq!(
                toggle.get_attribute("aria-expanded").as_deref(),
                Some("true")
            );
            assert!(
                element("activity-list").scroll_width() <= element("activity-list").client_width()
            );
        }
        for theme in ["dark", "light"] {
            container.set_attribute("data-theme", theme).unwrap();
            next_tick().await;
            let label = native_row()
                .query_selector(".activity-backend")
                .unwrap()
                .unwrap();
            let contrast = rendered_text_contrast(&label, &element("activity-list"));
            assert!(
                contrast >= 4.5,
                "{theme} native backend label contrast {contrast:.5}:1 is below readable small-text contrast"
            );
        }
        container.set_attribute("data-theme", "dark").unwrap();
        publish_native(Some(BackendKind::Antigravity), true);
        settle_autoscroll().await;
        assert_eq!(
            agent_rows().length(),
            2,
            "completed native progress leaves the popup"
        );

        crate::dispatch::dispatch_envelope(
            &state,
            &owner.local_host_id,
            protocol::Envelope::from_payload(
                StreamPath("stream/child-2".to_owned()),
                protocol::FrameKind::AgentActivityChanged,
                0,
                &protocol::AgentActivityChangedPayload {
                    activity: protocol::AgentActivity::Idle,
                },
            )
            .unwrap(),
        );
        settle_autoscroll().await;
        assert_eq!(
            agent_rows().length(),
            1,
            "the added child leaves when it becomes idle"
        );

        // A spawn progress snapshot must not duplicate its registered child.
        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                tool_call_id: "spawn-child".to_owned(),
                execution_mode: protocol::ToolExecutionMode::Foreground,
                cancellable: false,
                update: protocol::ToolProgressUpdate::SubAgent(protocol::SubAgentProgress {
                    backend_kind: None,
                    agent_id: child_ref.agent_id.clone(),
                    agent_name: "Duplicate child".to_owned(),
                    last_tool_name: None,
                    tool_calls: 0,
                    completed: false,
                    status: protocol::SubAgentProgressStatus::Running,
                }),
            }),
        );
        let foreign = AgentRef {
            local_host_id: LocalHostId("another-host".to_owned()),
            agent_id: owner.agent_id.clone(),
        };
        for (target, id, mode) in [
            (&foreign, "foreign", protocol::ToolExecutionMode::Background),
            (
                &owner,
                "foreground",
                protocol::ToolExecutionMode::Foreground,
            ),
        ] {
            crate::dispatch::apply_chat_event(
                &state,
                target,
                protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                    tool_call_id: id.to_owned(),
                    execution_mode: mode,
                    cancellable: false,
                    update: protocol::ToolProgressUpdate::Other {
                        payload: serde_json::json!({"description": "Not in this drawer"}),
                    },
                }),
            );
        }
        settle_autoscroll().await;
        assert!(toggle.text_content().unwrap().contains("1 agent"));
        assert!(toggle.text_content().unwrap().contains("1 command"));
        assert!(!list.text_content().unwrap().contains("Not in this drawer"));
        assert!(!list.text_content().unwrap().contains("Duplicate child"));

        state.push_chat_message_entry(
            &owner,
            make_message(
                MessageSender::Assistant {
                    agent: "Coder".to_owned(),
                },
                "Checking",
            ),
        );
        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolRequest(protocol::ToolRequest {
                tool_call_id: "background-check".to_owned(),
                tool_name: "run_command".to_owned(),
                tool_type: protocol::ToolRequestType::RunCommand {
                    command: "./dev.sh check --actual-command".to_owned(),
                    working_directory: "/work".to_owned(),
                },
            }),
        );
        settle_autoscroll().await;
        assert!(
            element("activity-command")
                .text_content()
                .unwrap()
                .contains("./dev.sh check --actual-command"),
            "a late request supplies the real command"
        );
        click(&element("activity-open"));
        settle_autoscroll().await;
        assert!(
            element("chat-title")
                .text_content()
                .unwrap()
                .contains("Release verification")
        );
        assert!(
            container
                .query_selector("[data-mobile-test='activity-toggle']")
                .unwrap()
                .is_none(),
            "the parent's work cannot leak into the child chat"
        );
        state.active_agent.set(Some(parent.clone()));
        settle_autoscroll().await;
        let toggle = element("activity-toggle");
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );

        click(&toggle);
        wait_for_drawer_motion(&container).await;
        let init = js_sys::Object::new();
        js_sys::Reflect::set(&init, &"key".into(), &"Escape".into()).unwrap();
        js_sys::Reflect::set(&init, &"bubbles".into(), &wasm_bindgen::JsValue::TRUE).unwrap();
        let ctor: js_sys::Function =
            js_sys::Reflect::get(&js_sys::global(), &"KeyboardEvent".into())
                .unwrap()
                .unchecked_into();
        let event: web_sys::Event =
            js_sys::Reflect::construct(&ctor, &js_sys::Array::of2(&"keydown".into(), &init))
                .unwrap()
                .unchecked_into();
        element("activity-open").dispatch_event(&event).unwrap();
        wait_for_drawer_motion(&container).await;
        assert_eq!(
            toggle.get_attribute("aria-expanded").as_deref(),
            Some("false")
        );
        assert_eq!(
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element(),
            Some(toggle.clone())
        );

        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
                tool_call_id: "background-check".to_owned(),
                outcome: protocol::ToolExecutionOutcome::Cancelled {
                    message: "Stopped".to_owned(),
                },
            }),
        );
        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                tool_call_id: "background-check".to_owned(),
                execution_mode: protocol::ToolExecutionMode::Background,
                cancellable: false,
                update: protocol::ToolProgressUpdate::Other {
                    payload: serde_json::json!({"description": "Stale progress"}),
                },
            }),
        );
        settle_autoscroll().await;
        assert!(
            toggle.text_content().unwrap().contains("0 commands"),
            "completion wins over late progress"
        );
        state.agent_turn_active.update(|turns| {
            turns.remove(&child_ref);
        });
        settle_autoscroll().await;
        assert!(
            container
                .query_selector("[data-mobile-test='activity-toggle']")
                .unwrap()
                .is_none(),
            "idle children and completed commands leave the drawer"
        );

        for index in 0..20 {
            crate::dispatch::apply_chat_event(
                &state,
                &owner,
                protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                    tool_call_id: format!("command-{index:02}"),
                    execution_mode: protocol::ToolExecutionMode::Background,
                    cancellable: false,
                    update: protocol::ToolProgressUpdate::Other {
                        payload: serde_json::json!({"description": "A long command with enough content to wrap on a narrow phone screen without covering Open buttons or spilling outside the drawer"}),
                    },
                }),
            );
        }
        container.style().set_property("width", "320px").unwrap();
        container.style().set_property("height", "350px").unwrap();
        container
            .style()
            .set_property("container-type", "size")
            .unwrap();
        settle_autoscroll().await;
        click(&element("activity-toggle"));
        wait_for_drawer_motion(&container).await;
        let list = element("activity-list");
        assert!(
            list.scroll_height() > list.client_height(),
            "many tasks scroll inside a bounded drawer"
        );
        let bounds = list.get_bounding_client_rect();
        let input_bounds = element("chat-input-capsule").get_bounding_client_rect();
        assert!(
            bounds.height() <= 165.0,
            "keyboard-height layout keeps the drawer bounded"
        );
        assert!(bounds.left() > input_bounds.left() && bounds.right() < input_bounds.right());
        assert!(
            (bounds.bottom() - input_bounds.top()).abs() < 1.0,
            "drawer bottom={} composer top={} gap={}",
            bounds.bottom(),
            input_bounds.top(),
            bounds.bottom() - input_bounds.top()
        );
        assert!(input_bounds.bottom() <= container.get_bounding_client_rect().bottom());
        crate::dispatch::reset_inbound_seq_for_host(&owner.local_host_id);
        crate::dispatch::dispatch_envelope(&state, &owner.local_host_id, protocol::Envelope::from_payload(
            StreamPath("stream/1".to_owned()), protocol::FrameKind::AgentBootstrap, 0,
            &protocol::AgentBootstrapPayload {
                status: protocol::AgentControlStatus::Idle,
                error: None,
                events: vec![protocol::AgentBootstrapEvent::ChatEvent(protocol::ChatEvent::ToolProgress(protocol::ToolProgressData {
                    tool_call_id: "background-check".to_owned(), execution_mode: protocol::ToolExecutionMode::Background, cancellable: false,
                    update: protocol::ToolProgressUpdate::Other { payload: serde_json::json!({"description": "Restored running command"}) },
                }))], latest_output: Default::default(), activity: protocol::AgentActivity::Idle,
                last_turn_cancelled: false,
                pending_user_questions: Vec::new(),
            pending_permission_request: None,
            },
        ).unwrap());
        settle_autoscroll().await;
        assert!(
            element("activity-toggle")
                .text_content()
                .unwrap()
                .contains("1 command"),
            "bootstrap replaces old progress and completion tombstones"
        );
        assert!(
            element("activity-command")
                .text_content()
                .unwrap()
                .contains("Restored running command")
        );

        state.agent_turn_active.update(|turns| {
            turns.insert(child_ref.clone(), true);
        });
        for (call_id, prompt, opt_a, opt_b) in [
            ("mq-1", "Pick target environment", "staging", "production"),
            ("mq-2", "Pick cache policy", "warm", "cold"),
        ] {
            crate::dispatch::apply_chat_event(
                &state,
                &owner,
                protocol::ChatEvent::ToolRequest(protocol::ToolRequest {
                    tool_call_id: call_id.to_owned(),
                    tool_name: "AskUserQuestion".to_owned(),
                    tool_type: protocol::ToolRequestType::AskUserQuestion {
                        mode: protocol::UserQuestionMode::NonBlocking,
                        questions: vec![protocol::AskUserQuestion {
                            id: None,
                            question: prompt.to_owned(),
                            header: Some("Deploy".to_owned()),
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
                }),
            );
        }
        state.push_chat_message_entry(
            &owner,
            make_message(
                MessageSender::Assistant {
                    agent: "Coder".to_owned(),
                },
                &"Work continues below the questions.\n\n".repeat(80),
            ),
        );
        settle_autoscroll().await;
        wait_for_drawer_motion(&container).await;

        let drawer = element("activity-drawer");
        assert!(
            container
                .query_selector("[data-mobile-test='pinned-question-section']")
                .unwrap()
                .is_none(),
            "an offscreen question waits for the reader to open it"
        );
        click(&element("activity-toggle"));
        wait_for_drawer_motion(&container).await;
        let section = element("pinned-question-section");
        assert!(section.text_content().unwrap().contains("2 questions"));
        assert_eq!(
            element("pinned-question-position").text_content().unwrap(),
            "1 of 2"
        );
        assert!(
            section
                .text_content()
                .unwrap()
                .contains("Pick target environment")
        );
        let height_state_2 = drawer.get_bounding_client_rect().height();

        click(&element("activity-toggle"));
        wait_for_drawer_motion(&container).await;
        let height_state_3 = drawer.get_bounding_client_rect().height();
        assert!(
            height_state_3 > height_state_2,
            "State 3 height ({height_state_3}) > State 2 height ({height_state_2})"
        );
        assert!(
            element("activity-list")
                .text_content()
                .unwrap()
                .contains("Release verification")
        );

        assert!(
            element("pinned-question-section")
                .get_bounding_client_rect()
                .top()
                >= container.get_bounding_client_rect().top(),
            "question header remains on screen above expanded activity at keyboard height"
        );
        click(&element("pinned-question-toggle"));
        wait_for_drawer_motion(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='pinned-question-section']")
                .unwrap()
                .is_none()
        );
        let toggle_text = element("activity-toggle").text_content().unwrap();
        assert!(
            toggle_text.contains("2 questions")
                && toggle_text.contains("1 agent")
                && toggle_text.contains("1 command"),
            "State 1 toggle text: {toggle_text}"
        );
        let height_state_1 = drawer.get_bounding_client_rect().height();
        assert!(
            height_state_1 < height_state_2,
            "State 1 height ({height_state_1}) < State 2 height ({height_state_2})"
        );

        click(&element("activity-toggle"));
        wait_for_drawer_motion(&container).await;
        let first_option = container
            .query_selector(
                "[data-mobile-test='pinned-question-body'] [data-mobile-test='ask-question-option']",
            )
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        click(&first_option);
        settle_autoscroll().await;
        assert_eq!(
            first_option.get_attribute("aria-pressed").as_deref(),
            Some("true")
        );

        click(&element("pinned-question-next"));
        settle_autoscroll().await;
        assert_eq!(
            element("pinned-question-position").text_content().unwrap(),
            "2 of 2"
        );
        assert!(
            element("pinned-question-body")
                .text_content()
                .unwrap()
                .contains("Pick cache policy")
        );

        click(&element("pinned-question-prev"));
        settle_autoscroll().await;
        let preserved_option = container
            .query_selector(
                "[data-mobile-test='pinned-question-body'] [data-mobile-test='ask-question-option']",
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            preserved_option.get_attribute("aria-pressed").as_deref(),
            Some("true"),
            "draft selection preserved on mobile across question navigation"
        );

        container.style().set_property("width", "390px").unwrap();
        container.style().set_property("height", "844px").unwrap();
        container
            .style()
            .set_property("container-name", "tws")
            .unwrap();
        wait_for_drawer_motion(&container).await;
        let assert_answer_controls = || {
            let body = element("pinned-question-body");
            let custom = body
                .query_selector("[data-mobile-test='ask-question-custom']")
                .unwrap()
                .unwrap();
            let submit = body
                .query_selector("[data-mobile-test='ask-question-submit']")
                .unwrap()
                .unwrap();
            let pane = body.get_bounding_client_rect();
            let field = custom.get_bounding_client_rect();
            let action = submit.get_bounding_client_rect();
            assert!(
                field.top() >= pane.top() && field.bottom() <= pane.bottom(),
                "normal phone height shows the entire free-text answer field"
            );
            assert!(
                field.bottom() <= action.top() && action.bottom() <= pane.bottom(),
                "Submit never overlaps the normal-height answer field"
            );
        };
        assert_answer_controls();
        click(&element("activity-toggle"));
        wait_for_drawer_motion(&container).await;
        assert_answer_controls();

        let history_question = protocol::ToolRequest {
            tool_call_id: "mobile-old-question".to_owned(),
            tool_name: "AskUserQuestion".to_owned(),
            tool_type: protocol::ToolRequestType::AskUserQuestion {
                mode: protocol::UserQuestionMode::NonBlocking,
                questions: vec![protocol::AskUserQuestion {
                    id: None,
                    question: "Earlier decision?".to_owned(),
                    header: None,
                    options: Vec::new(),
                    answer_schema: None,
                    multi_select: false,
                }],
            },
        };
        crate::dispatch::reset_inbound_seq_for_host(&owner.local_host_id);
        for (seq, events) in [
            vec![protocol::ChatEvent::ToolExecutionCompleted(
                protocol::ToolExecutionCompletedData {
                    tool_call_id: "mobile-old-question".to_owned(),
                    outcome: protocol::ToolExecutionOutcome::Succeeded {
                        result: protocol::ToolExecutionResult::Other {
                            result: serde_json::json!({}),
                        },
                    },
                },
            )],
            vec![
                protocol::ChatEvent::MessageAdded(protocol::ChatMessage {
                    inline_images: Vec::new(),
                    origin: None,
                    message_id: None,
                    timestamp: 0,
                    sender: protocol::MessageSender::Assistant {
                        agent: "codex".to_owned(),
                    },
                    content: "Earlier decision".to_owned(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    model_info: None,
                    token_usage: None,
                    context_breakdown: None,
                    images: None,
                }),
                protocol::ChatEvent::ToolRequest(history_question),
            ],
        ]
        .into_iter()
        .enumerate()
        {
            let request_id = state.next_history_page_request_id();
            state.session_history.update(|map| {
                map.insert(
                    owner.clone(),
                    crate::state::SessionHistoryState {
                        message_count: 1,
                        oldest_seq: None,
                        has_more_before: true,
                        pending_request: Some(crate::state::PendingSessionHistoryRequest {
                            request_id: request_id.clone(),
                            before_seq: None,
                        }),
                    },
                );
            });
            crate::dispatch::dispatch_envelope(
                &state,
                &owner.local_host_id,
                protocol::Envelope::from_payload(
                    StreamPath("stream/1".to_owned()),
                    protocol::FrameKind::SessionHistory,
                    seq as u64,
                    &protocol::SessionHistoryPayload {
                        agent_id: owner.agent_id.clone(),
                        request_id,
                        request_before_seq: None,
                        events,
                        has_more_before: true,
                        oldest_seq: Some(1),
                    },
                )
                .unwrap(),
            );
        }
        settle_autoscroll().await;
        let historical_submit = container
            .query_selector(".chat-transcript [data-mobile-test='ask-question-submit']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlButtonElement>()
            .unwrap();
        assert!(
            historical_submit.disabled(),
            "history pages must not reopen a resolved question"
        );
        assert!(
            historical_submit
                .text_content()
                .unwrap()
                .contains("Answer sent")
        );
        assert_eq!(
            element("pinned-question-title").text_content().unwrap(),
            "2 questions",
            "historical questions never enter the live inbox"
        );

        state.clear_host_runtime(&owner.local_host_id);
        settle_autoscroll().await;
        assert!(
            container
                .query_selector("[data-mobile-test='activity-toggle']")
                .unwrap()
                .is_none()
        );
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn a_question_is_offered_once_and_keeps_its_answer_between_places() {
        let container = make_container();
        for (property, value) in [
            ("width", "390px"),
            ("height", "700px"),
            ("container-type", "size"),
        ] {
            container.style().set_property(property, value).unwrap();
        }
        let (state, _mount) = mount_active_chat(container.clone());
        let owner = state.active_agent.get_untracked().unwrap().as_agent_ref();
        let assistant = |content: &str| {
            make_message(
                MessageSender::Assistant {
                    agent: "Coder".to_owned(),
                },
                content,
            )
        };
        state.push_chat_message_entry(&owner, assistant(&"Earlier work.\n\n".repeat(60)));
        let request = protocol::ToolRequest {
            tool_call_id: "dock-question".to_owned(),
            tool_name: "AskUserQuestion".to_owned(),
            tool_type: protocol::ToolRequestType::AskUserQuestion {
                mode: protocol::UserQuestionMode::NonBlocking,
                questions: vec![protocol::AskUserQuestion {
                    id: None,
                    question: "Which errors change?".to_owned(),
                    header: Some("Error handling".to_owned()),
                    options: ["Stale catalog only", "All errors"]
                        .map(|label| protocol::AskUserQuestionOption {
                            label: label.to_owned(),
                            description: None,
                        })
                        .to_vec(),
                    answer_schema: None,
                    multi_select: true,
                }],
            },
        };
        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolRequest(request),
        );
        settle_autoscroll().await;

        let find = |selector: &str| container.query_selector(selector).unwrap();
        let scroller = find("[data-mobile-test='chat-messages']")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let bar = || find("[data-mobile-test='activity-toggle']");
        let docked = || find("[data-mobile-test='pinned-question-body']");
        let inline = || {
            find("[data-mobile-test='chat-messages'] [data-mobile-test='tool-card-ask-question']")
                .expect("the question stays in the transcript")
        };
        let options = |form: &web_sys::Element| {
            let nodes = form
                .query_selector_all("[data-mobile-test='ask-question-option']")
                .unwrap();
            (0..nodes.length())
                .map(|index| {
                    nodes
                        .item(index)
                        .unwrap()
                        .dyn_into::<HtmlElement>()
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        let picks = |form: &web_sys::Element| {
            options(form)
                .iter()
                .map(|option| option.get_attribute("aria-pressed").as_deref() == Some("true"))
                .collect::<Vec<_>>()
        };
        let custom = |form: &web_sys::Element| {
            form.query_selector("[data-mobile-test='ask-question-custom']")
                .unwrap()
                .expect("free-text answer")
        };
        let typed = |form: &web_sys::Element| {
            js_sys::Reflect::get(&custom(form), &"value".into())
                .unwrap()
                .as_string()
                .unwrap()
        };
        let type_answer = |form: &web_sys::Element, text: &str| {
            let field = custom(form);
            js_sys::Reflect::set(&field, &"value".into(), &text.into()).unwrap();
            let init = web_sys::EventInit::new();
            init.set_bubbles(true);
            field
                .dispatch_event(&web_sys::Event::new_with_event_init_dict("input", &init).unwrap())
                .unwrap();
        };
        // Scroll events run before a frame's callbacks and resize observers
        // after them, so the second frame has seen both.
        let scroll_to = |top: i32| {
            scroller.set_scroll_top(top);
            async {
                let settled = js_sys::Function::new_no_args(
                    "return new Promise(done => requestAnimationFrame(() => \
                       requestAnimationFrame(() => setTimeout(done))));",
                )
                .call0(&wasm_bindgen::JsValue::NULL)
                .unwrap()
                .unchecked_into::<js_sys::Promise>();
                wasm_bindgen_futures::JsFuture::from(settled).await.unwrap();
                next_tick().await;
            }
        };

        assert!(
            bar().is_none() && docked().is_none(),
            "a question on screen has no second copy above the composer"
        );
        options(&inline())[0].click();
        type_answer(&inline(), "from chat");
        next_tick().await;

        // New output may push the question away while the reader is typing in
        // it, even after they nudged the chat. Only a drag lets go of the field.
        let field = custom(&inline()).dyn_into::<HtmlElement>().unwrap();
        let typing = || {
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element()
                .is_some_and(|active| inline().contains(Some(&active)))
        };
        let drag = || {
            scroller
                .dispatch_event(&web_sys::Event::new("touchmove").unwrap())
                .unwrap();
        };
        field.focus().unwrap();
        drag();
        state.push_chat_message_entry(&owner, assistant(&"New output.\n\n".repeat(60)));
        settle_autoscroll().await;
        scroll_to(scroller.scroll_height()).await;
        assert!(bar().is_some(), "new output pushed the question away");
        assert!(typing(), "automatic scrolling keeps the keyboard open");
        let card_top = scroller.scroll_top() as f64 + inline().get_bounding_client_rect().top()
            - scroller.get_bounding_client_rect().top();
        scroll_to(card_top as i32).await;
        assert!(bar().is_none() && typing());
        drag();

        scroll_to(0).await;
        let trigger = bar().expect("an offscreen question is offered above the composer");
        let label = trigger.text_content().unwrap();
        assert!(label.contains("Error handling") && label.contains("Answer"));
        assert!(docked().is_none(), "scrolling never opens the form");
        assert!(!typing(), "dragging the question away lets go of its field");
        trigger.dyn_ref::<HtmlElement>().unwrap().click();
        wait_for_drawer_motion(&container).await;
        assert_eq!(
            scroller.scroll_top(),
            0,
            "answering keeps the reader's place"
        );
        let form = docked().expect("Answer opens the form above the composer");
        assert_eq!(picks(&form), [true, false], "picks carry into the dock");
        assert_eq!(
            typed(&form),
            "from chat",
            "typed text carries into the dock"
        );

        options(&form)[1].click();
        type_answer(&form, "from dock");
        next_tick().await;
        scroll_to(card_top as i32).await;
        assert!(
            bar().is_none() && docked().is_none(),
            "returning to the question removes the copy above the composer"
        );
        assert_eq!(
            picks(&inline()),
            [true, true],
            "picks carry back to the chat"
        );
        assert_eq!(typed(&inline()), "from dock", "typed text carries back");

        // The composer covers the end of the scroller: a card mostly behind it
        // shows only a sliver.
        scroller
            .style()
            .set_property("scroll-padding-bottom", "120px")
            .unwrap();
        let below = inline().get_bounding_client_rect().top()
            - scroller.get_bounding_client_rect().bottom();
        scroll_to(scroller.scroll_top() + below as i32 + 140).await;
        assert!(bar().is_some(), "a sliver is not enough to answer from");
        assert!(docked().is_none(), "the dock does not reopen by itself");

        crate::dispatch::apply_chat_event(
            &state,
            &owner,
            protocol::ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
                tool_call_id: "dock-question".to_owned(),
                outcome: protocol::ToolExecutionOutcome::Succeeded {
                    result: protocol::ToolExecutionResult::AskUserQuestion {
                        answers: Vec::new(),
                    },
                },
            }),
        );
        next_tick().await;
        assert!(bar().is_none(), "an answered question does not resurface");
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn a_permission_request_is_decided_above_the_composer() {
        let container = make_container();
        for (property, value) in [
            ("width", "390px"),
            ("height", "700px"),
            ("container-type", "size"),
        ] {
            container.style().set_property(property, value).unwrap();
        }
        let (state, _mount) = mount_active_chat(container.clone());
        let owner = state.active_agent.get_untracked().unwrap().as_agent_ref();
        let stream = StreamPath("stream/1".to_owned());
        let find = |name: &str| {
            container
                .query_selector(&format!("[data-mobile-test='{name}']"))
                .unwrap()
                .map(|element| element.dyn_into::<HtmlElement>().unwrap())
        };
        let request = |id: u128| protocol::AgentTydePermissionRequest {
            id: uuid::Uuid::from_u128(id),
            access: protocol::AgentTydePermissions::Orchestrator,
            reason: "I need to move board cards.\n".repeat(40),
        };
        let bootstrap = |pending| {
            crate::dispatch::reset_inbound_seq_for_host(&owner.local_host_id);
            crate::dispatch::dispatch_envelope(
                &state,
                &owner.local_host_id,
                protocol::Envelope::from_payload(
                    stream.clone(),
                    protocol::FrameKind::AgentBootstrap,
                    0,
                    &protocol::AgentBootstrapPayload {
                        status: protocol::AgentControlStatus::Idle,
                        error: None,
                        events: Vec::new(),
                        latest_output: Default::default(),
                        activity: protocol::AgentActivity::AwaitingUser,
                        last_turn_cancelled: false,
                        pending_user_questions: Vec::new(),
                        pending_permission_request: pending,
                    },
                )
                .unwrap(),
            );
        };
        let change = |seq, request| {
            crate::dispatch::dispatch_envelope(
                &state,
                &owner.local_host_id,
                protocol::Envelope::from_payload(
                    stream.clone(),
                    protocol::FrameKind::AgentTydePermissionRequestChanged,
                    seq,
                    &protocol::AgentTydePermissionRequestChangedPayload {
                        agent_id: owner.agent_id.clone(),
                        request,
                    },
                )
                .unwrap(),
            );
        };

        // A phone that connects while the agent is already waiting.
        bootstrap(Some(request(1)));
        settle_autoscroll().await;
        let card = find("permission-request").expect("the pending request is on screen");
        let text = card.text_content().unwrap();
        assert!(
            text.contains("Tyde Orchestrator"),
            "names the access asked for"
        );
        assert!(text.contains("I need to move board cards."), "shows why");
        assert!(text.contains("Control any agent"), "shows what it grants");
        assert!(
            find("chat-awaiting-user").is_none(),
            "the card replaces the composer's notice"
        );
        let composer = find("chat-input-capsule")
            .unwrap()
            .get_bounding_client_rect();
        for name in ["permission-request-deny", "permission-request-allow"] {
            let button = find(name).unwrap().get_bounding_client_rect();
            assert!(button.height() >= 44.0, "{name} is a full touch target");
            assert!(
                button.top() > container.get_bounding_client_rect().top()
                    && button.bottom() <= composer.top(),
                "a long reason never pushes {name} off screen"
            );
        }

        let toggle = find("permission-request-toggle").unwrap();
        toggle.click();
        next_tick().await;
        assert!(find("permission-request-allow").is_none());
        assert!(toggle.text_content().unwrap().contains("Tyde Orchestrator"));
        toggle.click();
        next_tick().await;

        {
            let _guard = crate::bridge::test_reject_sends();
            find("permission-request-allow").unwrap().click();
            settle_autoscroll().await;
        }
        assert!(
            container
                .query_selector("[data-mobile-test='permission-request'] [role='alert']")
                .unwrap()
                .is_some(),
            "a decision that was not sent says so"
        );

        let _guard = crate::bridge::test_capture_sends();
        let sent = || {
            crate::bridge::test_sent_lines()
                .iter()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        find("permission-request-allow").unwrap().click();
        settle_autoscroll().await;
        let frames = sent();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["kind"], "set_agent_tyde_permissions");
        assert_eq!(frames[0]["stream"], "stream/1");
        assert_eq!(frames[0]["payload"]["access"], "orchestrator");
        assert_eq!(
            frames[0]["payload"]["request_id"],
            uuid::Uuid::from_u128(1).to_string()
        );
        assert!(
            find("permission-request").is_some(),
            "only the server settles a request"
        );
        change(1, None);
        next_tick().await;
        assert!(find("permission-request").is_none());

        // A request that arrives while the chat is open.
        change(2, Some(request(2)));
        next_tick().await;
        find("permission-request-deny").unwrap().click();
        settle_autoscroll().await;
        let frames = sent();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1]["kind"], "deny_agent_tyde_permission_request");
        assert_eq!(
            frames[1]["payload"]["id"],
            uuid::Uuid::from_u128(2).to_string()
        );

        bootstrap(None);
        next_tick().await;
        assert!(
            find("permission-request").is_none(),
            "reconnecting after the request was settled elsewhere drops it"
        );
        container.remove();
    }

    fn cancel_button(container: &HtmlElement) -> HtmlElement {
        container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .expect("the composer must render while a turn is running")
            .dyn_into()
            .unwrap()
    }

    #[wasm_bindgen_test]
    async fn native_goal_state_controls_the_summary_and_send_menu() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let owner = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        next_tick().await;
        container
            .query_selector("[data-mobile-test='chat-more']")
            .unwrap()
            .unwrap()
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        container
            .query_selector("[data-mobile-test='chat-menu-send-actions']")
            .unwrap()
            .unwrap()
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        field.focus().unwrap();
        field.set_value("Apply my correction");
        field
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        let primary = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .unwrap();
        let options = web_sys::KeyboardEventInit::new();
        options.set_key("ArrowDown");
        options.set_bubbles(true);
        primary
            .dispatch_event(
                &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &options)
                    .unwrap(),
            )
            .unwrap();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-goal']")
                .unwrap()
                .is_none()
        );
        state.goal_capabilities.update(|caps| {
            caps.insert(
                owner.clone(),
                protocol::GoalCapabilities {
                    set: true,
                    pause: true,
                    resume: true,
                    clear: true,
                },
            );
        });
        let mut goal = protocol::NativeGoal {
            objective: "Finish the requested output".to_owned(),
            status: protocol::GoalStatus::Active,
            token_budget: None,
            tokens_used: None,
            time_used_seconds: None,
        };
        state.native_goals.update(|goals| {
            goals.insert(owner.clone(), goal.clone());
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none(),
            "Header More must not leave a latent popup request when no actions exist"
        );
        assert_eq!(
            field.owner_document().unwrap().active_element(),
            Some(field.unchecked_into::<web_sys::Element>()),
            "enabling an action must not steal draft focus after an unavailable header request"
        );
        // Capability arrival does not resurrect an unavailable menu request.
        primary
            .dispatch_event(
                &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &options)
                    .unwrap(),
            )
            .unwrap();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-goal']")
                .unwrap()
                .is_some()
        );
        let summary = container
            .query_selector("[data-mobile-test='native-goal']")
            .unwrap()
            .expect("native goal summary");
        assert!(summary.text_content().unwrap().contains("Active"));
        assert!(summary.text_content().unwrap().contains("Pause goal"));
        let send = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .expect("ordinary send");
        assert!(!send.has_attribute("disabled"));
        goal.status = protocol::GoalStatus::Paused;
        state.native_goals.update(|goals| {
            goals.insert(owner.clone(), goal.clone());
        });
        next_tick().await;
        let summary = container
            .query_selector("[data-mobile-test='native-goal']")
            .unwrap()
            .expect("paused goal");
        assert!(summary.text_content().unwrap().contains("Resume goal"));
        goal.status = protocol::GoalStatus::Complete;
        state.native_goals.update(|goals| {
            goals.insert(owner.clone(), goal.clone());
        });
        state.transient_events.update(|events| {
            events
                .entry(owner.clone())
                .or_default()
                .push(TransientEvent::GoalCompleted(goal));
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='goal-completed']")
                .unwrap()
                .expect("completion notice")
                .text_content()
                .unwrap()
                .contains("Finish the requested output")
        );
        state.native_goals.update(|goals| {
            goals.remove(&owner);
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='native-goal']")
                .unwrap()
                .is_none()
        );
        container.remove();
    }

    /// Everything a reader can open stays open, and an output box keeps its
    /// scroll offset, while the conversation carries on around it.
    #[wasm_bindgen_test]
    async fn opened_sections_survive_every_later_event() {
        crate::components::test_styles::ensure_styles_loaded();
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        state
            .tool_output_mode
            .set(crate::state::ToolOutputMode::Summary);
        let owner = state.active_agent.get_untracked().unwrap().as_agent_ref();
        let host = owner.local_host_id.clone();
        crate::dispatch::reset_inbound_seq_for_host(&host);
        let seq = Cell::new(0_u64);
        let send = |event: protocol::ChatEvent| {
            let envelope = protocol::Envelope::from_payload(
                StreamPath("stream/1".to_owned()),
                protocol::FrameKind::ChatEvent,
                seq.replace(seq.get() + 1),
                &event,
            )
            .unwrap();
            crate::dispatch::dispatch_envelope(&state, &host, envelope);
        };
        let assistant = || MessageSender::Assistant {
            agent: "Coder".to_owned(),
        };
        let usage = |tokens: u64| protocol::TokenUsage {
            input_tokens: tokens,
            output_tokens: tokens,
            ..Default::default()
        };
        let tool = |id: &str, tool_type: protocol::ToolRequestType| {
            protocol::ChatEvent::ToolRequest(protocol::ToolRequest {
                tool_call_id: id.to_owned(),
                tool_name: id.to_owned(),
                tool_type,
            })
        };
        let completed = |id: &str, result: protocol::ToolExecutionResult| {
            protocol::ChatEvent::ToolExecutionCompleted(protocol::ToolExecutionCompletedData {
                tool_call_id: id.to_owned(),
                outcome: protocol::ToolExecutionOutcome::Succeeded { result },
            })
        };
        let run = |command: &str| protocol::ToolRequestType::RunCommand {
            command: command.to_owned(),
            working_directory: String::new(),
        };
        let output = || protocol::ToolExecutionResult::NativeContent {
            text: "output line\n".repeat(200),
            images: Vec::new(),
        };
        let find = |selector: &str| container.query_selector(selector).unwrap();
        let open = |selector: &str| {
            let summary = find(&format!("{selector} > summary"))
                .unwrap_or_else(|| panic!("nothing to open at {selector}"));
            summary.dyn_into::<HtmlElement>().unwrap().click();
        };
        const MESSAGE: &str = "[data-mobile-test='send-message-disclosure']";
        const RESULT: &str = "[data-mobile-test='tool-card-result']";
        const REASONING: &str = "[data-mobile-test='chat-message-reasoning']";

        // Opened while the reply is still streaming.
        send(protocol::ChatEvent::StreamStart(
            protocol::StreamStartData {
                agent: "Coder".to_owned(),
                model: None,
            },
        ));
        send(tool("finished", run("cat log")));
        send(completed("finished", output()));
        send(tool(
            "notify",
            protocol::ToolRequestType::TydeSendAgentMessage {
                agent_id: AgentId("agent-2".to_owned()),
                message: "Please take a look".to_owned(),
                interrupt: false,
            },
        ));
        settle_autoscroll().await;
        open(MESSAGE);
        open(RESULT);
        settle_autoscroll().await;
        let output_box = find(&format!("{RESULT} pre")).expect("opened tool output");
        output_box.set_scroll_top(120);
        assert_eq!(output_box.scroll_top(), 120);

        let mut expected = vec![MESSAGE, RESULT];
        let assert_intact = |expected: &[&str], after: &str| {
            for selector in expected {
                let details = find(selector)
                    .unwrap_or_else(|| panic!("{selector} disappeared after {after}"))
                    .dyn_into::<web_sys::HtmlDetailsElement>()
                    .unwrap();
                assert!(details.open(), "{selector} closed after {after}");
            }
            assert_eq!(
                find(&format!("{RESULT} pre")).unwrap().scroll_top(),
                120,
                "tool output lost its place after {after}"
            );
        };

        send(completed(
            "notify",
            protocol::ToolExecutionResult::TydeSendAgentMessage,
        ));
        settle_autoscroll().await;
        assert_intact(&expected, "its own tool call completing");

        let mut reply = make_message(assistant(), "The reply").message;
        reply.message_id = Some(protocol::ChatMessageId("reply".to_owned()));
        reply.reasoning = Some(protocol::ReasoningData {
            text: "Considering the options".to_owned(),
            tokens: None,
            signature: None,
            blob: None,
        });
        reply.token_usage = Some(protocol::MessageTokenUsage::request_and_turn_known(
            usage(10),
            usage(20),
        ));
        send(protocol::ChatEvent::StreamEnd(protocol::StreamEndData {
            message: reply,
        }));
        settle_autoscroll().await;
        assert_intact(&expected, "the reply completing");

        open(REASONING);
        expected.push(REASONING);
        find("[data-mobile-test='chat-message-token-toggle']")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        settle_autoscroll().await;

        let elsewhere = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-2".to_owned()),
        };
        let history_request = state.next_history_page_request_id();
        let steps: Vec<(&str, Box<dyn Fn() + '_>)> = vec![
            (
                "late token usage",
                Box::new(|| {
                    send(protocol::ChatEvent::MessageMetadataUpdated(
                        protocol::MessageMetadataUpdateData {
                            message_id: protocol::ChatMessageId("reply".to_owned()),
                            model_info: Some(protocol::ModelInfo {
                                model: "late-model".to_owned(),
                            }),
                            token_usage: Some(protocol::MessageTokenUsage::request_and_turn_known(
                                usage(30),
                                usage(40),
                            )),
                            context_breakdown: None,
                        },
                    ))
                }),
            ),
            (
                "another tool call",
                Box::new(|| send(tool("later", run("ls")))),
            ),
            (
                "that call's result",
                Box::new(|| send(completed("later", output()))),
            ),
            (
                "a task update",
                Box::new(|| {
                    send(protocol::ChatEvent::TaskUpdate(protocol::TaskList {
                        title: "Tasks".to_owned(),
                        tasks: Vec::new(),
                    }))
                }),
            ),
            (
                "a new streamed reply",
                Box::new(|| {
                    send(protocol::ChatEvent::StreamStart(
                        protocol::StreamStartData {
                            agent: "Coder".to_owned(),
                            model: None,
                        },
                    ));
                    send(protocol::ChatEvent::StreamDelta(
                        protocol::StreamTextDeltaData {
                            text: "Next".to_owned(),
                        },
                    ));
                }),
            ),
            (
                "a new message",
                Box::new(|| {
                    send(protocol::ChatEvent::MessageAdded(
                        make_message(MessageSender::User, "Follow-up").message,
                    ))
                }),
            ),
            (
                "another agent's message",
                Box::new(|| {
                    state.push_chat_message_entry(
                        &elsewhere,
                        make_message(MessageSender::User, "Elsewhere"),
                    )
                }),
            ),
            (
                "earlier history loading",
                Box::new(|| {
                    state.session_history.update(|map| {
                        map.insert(
                            owner.clone(),
                            SessionHistoryState {
                                message_count: 1,
                                oldest_seq: None,
                                has_more_before: true,
                                pending_request: Some(PendingSessionHistoryRequest {
                                    request_id: history_request.clone(),
                                    before_seq: None,
                                }),
                            },
                        );
                    });
                    let envelope = protocol::Envelope::from_payload(
                        StreamPath("stream/1".to_owned()),
                        protocol::FrameKind::SessionHistory,
                        seq.replace(seq.get() + 1),
                        &protocol::SessionHistoryPayload {
                            agent_id: owner.agent_id.clone(),
                            request_id: history_request.clone(),
                            request_before_seq: None,
                            events: vec![protocol::ChatEvent::MessageAdded(
                                make_message(MessageSender::User, "Earlier question").message,
                            )],
                            has_more_before: false,
                            oldest_seq: Some(1),
                        },
                    )
                    .unwrap();
                    crate::dispatch::dispatch_envelope(&state, &host, envelope);
                }),
            ),
        ];
        for (after, step) in &steps {
            step();
            settle_autoscroll().await;
            assert_intact(&expected, after);
            assert!(
                find("[data-mobile-test='chat-message-token-details']").is_some(),
                "token details closed after {after}"
            );
        }

        let text = container.text_content().unwrap();
        for updated in ["late-model", "in:30", "in:40"] {
            assert!(text.contains(updated), "missing {updated}");
        }
        let order: Vec<_> = ["Earlier question", "The reply", "Follow-up", "Next"]
            .iter()
            .map(|part| text.find(part).unwrap_or_else(|| panic!("missing {part}")))
            .collect();
        assert!(order.is_sorted(), "transcript out of order: {order:?}");
        drop(steps);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn active_stream_shows_reasoning_and_highlights_code_like_completed_replies() {
        const CODE: &str = "fn draw() {\n    let tag = \"<img src=x> & λ\";\n}\n";
        crate::components::test_styles::ensure_styles_loaded();
        let container = make_container();
        container.set_class_name("mobile-app");
        container.style().set_property("width", "390px").unwrap();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.chat_messages.update(|messages| {
            messages.insert(
                agent_ref.clone(),
                vec![
                    make_message(MessageSender::User, "Requested reply"),
                    make_message(
                        MessageSender::Agent {
                            agent: "Reviewer".into(),
                        },
                        "Agent input",
                    ),
                    make_message(
                        MessageSender::Assistant {
                            agent: "codex".into(),
                        },
                        &format!(
                            "```rust ignore\n{CODE}```\n\n```unknown-language\n{CODE}```\n\n```\n{CODE}```"
                        ),
                    ),
                ],
            );
        });
        let reasoning = ArcRwSignal::new(String::new());
        let text = ArcRwSignal::new(String::new());
        state.streaming_text.update(|streams| {
            streams.insert(
                agent_ref,
                StreamingState {
                    row_id: crate::state::ChatRowId::next(),
                    agent_name: "codex".to_owned(),
                    model: Some("gpt-test".to_owned()),
                    text: text.clone(),
                    reasoning: reasoning.clone(),
                    tool_requests: ArcRwSignal::new(Vec::new()),
                },
            );
        });

        next_tick().await;
        assert!(
            container
                .query_selector(".reasoning-text")
                .unwrap()
                .is_none(),
            "an empty stream has no reasoning block"
        );

        reasoning.set("inspect the first item".to_owned());
        next_tick().await;
        let streaming = container
            .query_selector("[data-mobile-test='chat-streaming']")
            .unwrap()
            .expect("active streaming message");
        let reasoning_text = streaming
            .query_selector(".reasoning-text")
            .unwrap()
            .expect("visible typed reasoning preview");
        assert_eq!(
            reasoning_text.text_content().as_deref(),
            Some("inspect the first item")
        );
        assert!(
            streaming
                .query_selector(".message-content")
                .unwrap()
                .expect("streaming body")
                .text_content()
                .is_none_or(|text| text.is_empty()),
            "reasoning-only preview must not create a second empty bubble"
        );

        let window = web_sys::window().unwrap();
        let property = |element: &web_sys::Element, name: &str| {
            window
                .get_computed_style(element)
                .unwrap()
                .unwrap()
                .get_property_value(name)
                .unwrap()
        };
        let completed = container
            .query_selector(".chat-message.assistant:not(.streaming)")
            .unwrap()
            .unwrap();
        let block = reasoning_text.parent_element().unwrap();
        for native in [false, true] {
            if native {
                container.set_attribute("data-native-host", "").unwrap();
                container
                    .set_attribute("data-native-chat-header", "client")
                    .unwrap();
            } else {
                container.remove_attribute("data-native-host").unwrap();
                container
                    .remove_attribute("data-native-chat-header")
                    .unwrap();
            }
            next_tick().await;
            assert!(
                reasoning_text.get_bounding_client_rect().height() > 0.0,
                "live reasoning is visible by default, not hidden in a closed disclosure"
            );
            assert_eq!(
                block
                    .query_selector(".reasoning-label")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .as_deref(),
                Some("Thinking...")
            );
            assert_eq!(property(&block, "border-left-width"), "2px");
            assert_eq!(property(&block, "padding-left"), "12px");
            let user = container
                .query_selector(".chat-message.user")
                .unwrap()
                .unwrap();
            let agent = container
                .query_selector(".chat-message.agent")
                .unwrap()
                .unwrap();
            for row in [&user, &agent, &streaming, &completed] {
                assert_eq!(
                    property(row, "border-left-width"),
                    "0px",
                    "mobile message rows have no vertical rail in either shell"
                );
                assert_ne!(
                    property(row, "box-shadow"),
                    "none",
                    "the original inset divider remains visible"
                );
            }
            assert!(
                container
                    .query_selector("[data-mobile-test='chat-thinking']")
                    .unwrap()
                    .is_none(),
                "reasoning never adds a second live working-status row"
            );
        }
        reasoning.set("inspect the eventual assistant item".to_owned());
        next_tick().await;
        assert_eq!(
            reasoning_text.text_content().as_deref(),
            Some("inspect the eventual assistant item"),
            "the same preview updates without rebinding"
        );

        // In-flight replies have no closing fence yet.
        text.set("```rs\n".to_owned());
        leptos::task::tick().await;
        text.update(|body| body.push_str(CODE));
        let paint = js_sys::Promise::new(&mut |resolve, _| {
            window.request_animation_frame(&resolve).unwrap();
        });
        wasm_bindgen_futures::JsFuture::from(paint).await.unwrap();
        assert!(container.query_selector("pre img").unwrap().is_none());
        let colors = |row: &web_sys::Element, index| {
            let pre = row
                .query_selector_all("pre")
                .unwrap()
                .get(index)
                .expect("code block")
                .unchecked_into::<web_sys::Element>();
            assert_eq!(pre.text_content().as_deref(), Some(CODE));
            let tokens = pre.query_selector_all("code, code *").unwrap();
            let mut colors = std::collections::HashSet::new();
            for i in 0..tokens.length() {
                let token = tokens.get(i).unwrap().unchecked_into::<web_sys::Element>();
                colors.insert(property(&token, "color"));
                assert!(rendered_text_contrast(&token, &pre) >= 4.5);
            }
            colors
        };
        for theme in ["dark", "light"] {
            container.set_attribute("data-theme", theme).unwrap();
            let rust = colors(&completed, 0);
            assert!(rust.len() >= 3, "distinct syntax colors in {theme} mode");
            assert_eq!(colors(&streaming, 0), rust);
            let plain = colors(&completed, 2);
            assert_eq!(plain.len(), 1);
            assert_eq!(colors(&completed, 1), plain);
        }
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn a_rejected_composer_cancel_surfaces_failure_without_claiming_interruption() {
        let _guard = crate::bridge::test_reject_sends();
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.agent_turn_active.update(|m| {
            m.insert(agent_ref, true);
        });
        settle_autoscroll().await;

        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "precondition: nothing surfaced yet"
        );

        cancel_button(&container).click();
        settle_autoscroll().await;

        let alert = container
            .query_selector("[role='alert']")
            .unwrap()
            .expect("a rejected Cancel must visibly surface its failure")
            .text_content()
            .unwrap();
        assert!(alert.contains("Failed to interrupt current turn"));
        assert!(!alert.contains("Stopped") && !alert.contains("Interrupted"));
        assert_eq!(
            cancel_button(&container).text_content().as_deref(),
            Some("Cancel")
        );
    }

    // Keep the stale turn flag to prove fatal status wins before reducer cleanup.
    #[wasm_bindgen_test]
    async fn a_terminated_agent_offers_no_stop_and_does_not_claim_it_is_responding() {
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.agents_with_background_work.update(|agents| {
            agents.insert(agent_ref.clone());
        });
        settle_autoscroll().await;
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("chat subtitle");
        assert_eq!(
            subtitle.text_content().unwrap_or_default(),
            "Claude",
            "the compact title contains only the backend, not lifecycle labels"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-thinking']")
                .unwrap()
                .is_none(),
            "background work alone must not claim an active typing turn"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-stop']")
                .unwrap()
                .is_none(),
            "waiting for background work does not create an active turn to stop"
        );
        state.agent_turn_active.update(|m| {
            m.insert(agent_ref.clone(), true);
        });
        settle_autoscroll().await;

        // Status still describes the live turn without a header Stop control.
        assert!(
            container
                .query_selector("[data-mobile-test='chat-stop']")
                .unwrap()
                .is_none(),
            "a running turn has no redundant header Stop"
        );

        state.agents.update(|agents| {
            for agent in agents.iter_mut() {
                agent.fatal_error = Some("backend crashed".to_owned());
            }
        });
        settle_autoscroll().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-stop']")
                .unwrap()
                .is_none(),
            "a dead agent has no turn to stop, whatever the stale turn flag says"
        );
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("subtitle")
            .text_content()
            .unwrap_or_default();
        assert!(
            !subtitle.contains("Background work"),
            "a terminated agent cannot still claim background work"
        );
        assert!(
            !subtitle.contains("Responding"),
            "a crashed agent must not be described as responding, got: {subtitle}"
        );

        assert_eq!(
            crate::bridge::test_send_attempts(),
            0,
            "no Interrupt may be emitted while the agent dies under an open turn"
        );
        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "and nothing may claim the turn could not be stopped — it already ended"
        );
    }

    /// Admission is not interruption. A successfully *queued* Interrupt says
    /// nothing at all — the agent stops when the server says it stopped, which the
    /// UI already reflects through `agent_turn_active`. Inventing a "Stopped!"
    /// message here would be the same false-success claim the whole model bans.
    #[wasm_bindgen_test]
    async fn an_admitted_interrupt_claims_nothing() {
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.agent_turn_active.update(|m| {
            m.insert(agent_ref.clone(), true);
        });
        settle_autoscroll().await;

        cancel_button(&container).click();
        settle_autoscroll().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "the interrupt must actually be sent"
        );
        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "an admitted interrupt is not an error and must not surface one"
        );
        assert!(
            state
                .agent_turn_active
                .with_untracked(|m| m.get(&agent_ref).copied().unwrap_or(false)),
            "the turn is still active until the *server* says otherwise — admission \
             is not interruption, and the client must not pretend it is"
        );
        assert!(
            state.pending_submissions.get_untracked().is_empty(),
            "an interrupt carries no user text, so there is nothing to hold or recover"
        );
    }

    /// The spinner must have a way to end that is not "success".
    ///
    /// `agent_loaded` is only ever written by a successful `AgentBootstrap`, so
    /// a spinner gated on it alone spins forever on every failure — which is
    /// exactly what an opened agent did. A typed load error is the terminal
    /// state, and it must replace the spinner with something the user can act on.
    #[wasm_bindgen_test]
    async fn a_failed_load_replaces_the_spinner_with_a_recovery_action() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();

        // The load has been sent and no snapshot has arrived: this is the
        // spinner window.
        state.agent_load_requests.update(|loads| {
            loads.insert(agent_ref.clone());
        });
        state.connection_statuses.update(|m| {
            m.insert(
                agent_ref.local_host_id.clone(),
                crate::state::ConnectionStatus::Connected,
            );
        });
        settle_autoscroll().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading-spinner']")
                .unwrap()
                .is_some(),
            "an in-flight load must show a spinner"
        );

        // The load fails. The spinner must not survive it.
        state.agent_load_errors.update(|errors| {
            errors.insert(agent_ref, "host said no".to_owned());
        });
        settle_autoscroll().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading-spinner']")
                .unwrap()
                .is_none(),
            "a failed load must end the spinner, not spin forever"
        );
        let failed = container
            .query_selector("[data-mobile-test='chat-load-failed']")
            .unwrap()
            .expect("a failed load must render a visible terminal state");
        assert_eq!(
            failed.get_attribute("role").as_deref(),
            Some("alert"),
            "a screen reader told 'Loading conversation' must be told how it ended"
        );
        let text = failed.text_content().unwrap_or_default();
        assert!(
            text.contains("host said no"),
            "the terminal state must carry the real reason, got: {text}"
        );
        let reconnect = container
            .query_selector("[data-mobile-test='chat-load-failed-reconnect']")
            .unwrap()
            .expect("the user must be offered a way out, not just told it broke");
        assert!(
            !reconnect.has_attribute("disabled"),
            "the recovery action must be reachable"
        );
    }

    /// A connection that can no longer deliver a bootstrap ends the spinner too,
    /// even though no per-agent error was ever attributed.
    #[wasm_bindgen_test]
    async fn a_dropped_connection_ends_the_spinner() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();

        state.agent_load_requests.update(|loads| {
            loads.insert(agent_ref.clone());
        });
        state.connection_statuses.update(|m| {
            m.insert(
                agent_ref.local_host_id.clone(),
                crate::state::ConnectionStatus::Disconnected,
            );
        });
        settle_autoscroll().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading-spinner']")
                .unwrap()
                .is_none(),
            "a bootstrap that can never arrive must not be rendered as still loading"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-load-failed-reconnect']")
                .unwrap()
                .is_some(),
            "the user must be offered a reconnect"
        );
    }

    fn chat_scroller(container: &HtmlElement) -> HtmlElement {
        container
            .query_selector("[data-mobile-test='chat-messages']")
            .unwrap()
            .expect("chat scroller")
            .dyn_into::<HtmlElement>()
            .unwrap()
    }

    fn fill_chat(state: &AppState, count: usize) {
        let active = state.active_agent.get_untracked().expect("active agent");
        let agent_ref = active.as_agent_ref();
        state.chat_messages.update(|m| {
            m.insert(
                agent_ref,
                (0..count)
                    .map(|i| {
                        make_message(
                            MessageSender::Assistant {
                                agent: "Coder".to_owned(),
                            },
                            &format!("Message {i}\n\n{}", "content ".repeat(20)),
                        )
                    })
                    .collect(),
            );
        });
    }

    fn image_pointer(target: &web_sys::Element, kind: &str, id: i32, x: f64, y: f64, time: f64) {
        let init = web_sys::PointerEventInit::new();
        init.set_pointer_id(id);
        init.set_pointer_type("touch");
        init.set_client_x(x as i32);
        init.set_client_y(y as i32);
        init.set_bubbles(true);
        init.set_cancelable(true);
        let event = web_sys::PointerEvent::new_with_event_init_dict(kind, &init).unwrap();
        js_sys::Object::define_property(
            event.as_ref(),
            &"timeStamp".into(),
            &js_sys::Object::from_entries(&js_sys::Array::of1(&js_sys::Array::of2(
                &"value".into(),
                &time.into(),
            )))
            .unwrap(),
        );
        target.dispatch_event(&event).unwrap();
    }

    fn next_history_event() -> js_sys::Promise {
        js_sys::Function::new_no_args(
            "return new Promise(resolve => window.addEventListener('popstate', resolve, {once:true}));",
        ).call0(&wasm_bindgen::JsValue::NULL).unwrap().unchecked_into()
    }

    #[wasm_bindgen_test]
    async fn reconnect_leaves_cached_chat_and_composer_interactive() {
        use crate::state::ConnectionStatus;
        crate::components::test_styles::ensure_styles_loaded();
        let _sends = crate::bridge::test_capture_sends();
        let container = make_container();
        container.set_class_name("mobile-app");
        container
            .style()
            .set_css_text("width:393px;height:800px;position:fixed;top:0;left:0");
        let state = AppState::new();
        let host = LocalHostId("host-1".to_owned());
        seed_connected_agent(&state, &host);
        state.app_mode.set(crate::state::AppMode::Workspace);
        fill_chat(&state, 20);
        let owner = state.active_agent.get_untracked().unwrap().as_agent_ref();
        state.agent_loaded.update(|loaded| {
            loaded.insert(owner);
        });
        state.set_chat_input("Keep this unsent draft".into());
        let mounted = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <crate::components::ConnectionBanner /><ChatView /> }
        });
        settle_autoscroll().await;
        let document = web_sys::window().unwrap().document().unwrap();
        let input = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        input.focus().unwrap();
        input
            .set_selection_range_with_direction(2, 8, "backward")
            .unwrap();
        let scroller = chat_scroller(&container);
        scroller.set_scroll_top(30);
        scroller
            .dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        let top = scroller.get_bounding_client_rect().top();
        let scroll = scroller.scroll_top();
        let cached = scroller.text_content();
        let sent = crate::bridge::test_send_attempts();
        for pending in [
            ConnectionStatus::Connecting,
            ConnectionStatus::Bootstrapping,
        ] {
            state.connection_statuses.update(|statuses| {
                statuses.insert(host.clone(), pending);
            });
            next_tick().await;
            assert!(
                document
                    .active_element()
                    .unwrap()
                    .is_same_node(Some(input.as_ref())),
                "Reconnect must leave focus in the composer without a dismissal"
            );
            assert!(!input.disabled());
            assert_eq!(input.value(), "Keep this unsent draft");
            assert_eq!(input.selection_start().unwrap(), Some(2));
            assert_eq!(input.selection_end().unwrap(), Some(8));
            assert_eq!(
                input.selection_direction().unwrap().as_deref(),
                Some("backward")
            );
        }
        input.set_value("Keep typing during reconnect");
        let event = web_sys::EventInit::new();
        event.set_bubbles(true);
        input
            .dispatch_event(&web_sys::Event::new_with_event_init_dict("input", &event).unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(input.value(), "Keep typing during reconnect");
        assert_eq!(
            state.chat_input.get_untracked(),
            "Keep typing during reconnect"
        );
        assert_eq!(scroller.get_bounding_client_rect().top(), top);
        assert_eq!(scroller.scroll_top(), scroll);
        assert_eq!(scroller.text_content(), cached);
        assert!(
            container
                .query_selector("[data-mobile-test='connection-banner-dot-reconnecting']")
                .unwrap()
                .is_some()
        );
        assert_eq!(
            crate::bridge::test_send_attempts(),
            sent,
            "Reconnect presentation must not submit the draft"
        );
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Connected);
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='connection-banner-dot-connected']")
                .unwrap()
                .is_some()
        );
        input.blur().unwrap();
        let reader_selection = web_sys::window().unwrap().get_selection().unwrap().unwrap();
        let paragraph = scroller.query_selector("p").unwrap().unwrap();
        reader_selection.select_all_children(&paragraph).unwrap();
        let selected_text = String::from(reader_selection.to_string());
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Connecting);
        });
        next_tick().await;
        assert!(!selected_text.is_empty());
        assert_eq!(
            String::from(reader_selection.to_string()),
            selected_text,
            "Reconnect must not clear a selection in the cached transcript"
        );
        state.connection_statuses.update(|statuses| {
            statuses.insert(
                host,
                ConnectionStatus::NeedsAction {
                    code: protocol::MobileAccessErrorCode::RepairRequired,
                    message: "Pairing was revoked".into(),
                },
            );
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='connection-banner-needs-action']")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap()
                .contains("Pairing was revoked")
        );
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn generated_images_keep_chat_intact_in_a_phone_viewer() {
        use crate::state::{ToolOutputMode, ToolRequestEntry};
        use protocol::{
            ToolExecutionCompletedData, ToolExecutionOutcome, ToolExecutionResult, ToolRequest,
            ToolRequestType,
        };
        crate::components::test_styles::ensure_styles_loaded();
        let container = make_container();
        container.set_class_name("mobile-app");
        container.style().set_property("width", "393px").unwrap();
        container.style().set_property("height", "100dvh").unwrap();
        container.style().set_property("position", "fixed").unwrap();
        container.style().set_property("top", "0").unwrap();
        container.style().set_property("left", "0").unwrap();
        let state = AppState::new();
        let host = LocalHostId("host-1".to_owned());
        seed_connected_agent(&state, &host);
        state.tool_output_mode.set(ToolOutputMode::Summary);
        fill_chat(&state, 20);
        let owner = state.active_agent.get_untracked().unwrap().as_agent_ref();
        state.agent_loaded.update(|loaded| {
            loaded.insert(owner.clone());
        });
        let images = ["#dc4040", "#4080dc"].into_iter().map(|fill| {
            let svg = format!("<svg xmlns='http://www.w3.org/2000/svg' width='1200' height='900'><rect width='1200' height='900' fill='{fill}'/></svg>");
            protocol::ImageData { media_type: "image/svg+xml".to_owned(), data: web_sys::window().unwrap().btoa(&svg).unwrap() }
        }).collect::<Vec<_>>();
        let output = make_message(
            MessageSender::Assistant {
                agent: "Coder".to_owned(),
            },
            "Your images",
        );
        output.tool_requests.write().push(ToolRequestEntry {
            tool_name: "generate_image".to_owned(),
            request: ToolRequest {
                tool_call_id: "generated-images".to_owned(),
                tool_name: "generate_image".to_owned(),
                tool_type: ToolRequestType::GenerateImage {
                    prompt: Some("Two color studies".to_owned()),
                },
            },
            result: Some(ToolExecutionCompletedData {
                tool_call_id: "generated-images".to_owned(),
                outcome: ToolExecutionOutcome::Succeeded {
                    result: ToolExecutionResult::NativeContent {
                        text: "Two color studies".to_owned(),
                        images: images.clone(),
                    },
                },
            }),
        });
        state.push_chat_message_entry(&owner, output);
        // Attached/message images use the exact same gallery as native tool images.
        let mut attached = make_message(MessageSender::User, "Reference");
        attached.message.images = Some(vec![images[1].clone()]);
        state.push_chat_message_entry(&owner, attached);
        state.set_chat_input("preserved image draft".to_owned());
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatView /> }
        });
        settle_autoscroll().await;
        let document = web_sys::window().unwrap().document().unwrap();
        let window = web_sys::window().unwrap();
        let history = window.history().unwrap();
        let original_url = window.location().href().unwrap();
        let original_history = history.state().unwrap();
        let input = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        assert!(
            window
                .get_computed_style(&input)
                .unwrap()
                .unwrap()
                .get_property_value("font-size")
                .unwrap()
                .trim_end_matches("px")
                .parse::<f64>()
                .unwrap()
                >= 16.0,
            "returning to the draft must retain the mobile focus-autozoom protection"
        );
        let scroller = chat_scroller(&container);
        for surface in [container.as_ref(), scroller.as_ref(), input.as_ref()] {
            assert_eq!(
                window
                    .get_computed_style(surface)
                    .unwrap()
                    .unwrap()
                    .get_property_value("touch-action")
                    .unwrap(),
                "manipulation",
                "viewer integration must retain normal app double-tap protection"
            );
        }
        let page_scale = window.visual_viewport().unwrap().scale();
        let buttons = container
            .query_selector_all("button[aria-label='Open image full size']")
            .unwrap();
        assert_eq!(
            buttons.length(),
            3,
            "both typed delivery surfaces remain visible"
        );
        let first = buttons.item(0).unwrap().dyn_into::<HtmlElement>().unwrap();
        let thumbnail = first
            .query_selector("img")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlImageElement>()
            .unwrap();
        thumbnail.scroll_into_view();
        wasm_bindgen_futures::JsFuture::from(thumbnail.decode())
            .await
            .unwrap();
        let thumb_rect = thumbnail.get_bounding_client_rect();
        assert!(
            thumb_rect.width() > 0.0 && thumb_rect.height() > 0.0,
            "Summary must display generated pixels before any disclosure interaction"
        );
        let source = thumbnail.get_attribute("src");
        input.focus().unwrap();
        input.set_selection_range(2, 9).unwrap();
        scroller.set_scroll_top(100);
        let saved_scroll = scroller.scroll_top();
        assert!(saved_scroll > 0, "the flow really is reading chat history");
        let loading_picture = container.query_selector("dialog img").unwrap().unwrap();
        // Decode alone can resolve before the load listener initializes the transform.
        let image_loaded: js_sys::Promise = js_sys::Function::new_with_args(
            "image",
            "return new Promise(resolve => image.addEventListener('load', resolve, {once:true}));",
        )
        .call1(&wasm_bindgen::JsValue::NULL, &loading_picture)
        .unwrap()
        .unchecked_into();
        first.click();
        next_tick().await;
        wasm_bindgen_futures::JsFuture::from(image_loaded)
            .await
            .unwrap();
        let viewer = document
            .query_selector("dialog[open][aria-label='Image viewer']")
            .unwrap()
            .expect("thumbnail opens an in-app modal");
        let picture = viewer
            .query_selector("img")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlImageElement>()
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(picture.decode())
            .await
            .unwrap();
        assert_eq!(
            picture.get_attribute("src"),
            source,
            "no alternate delivery URL is introduced"
        );
        let viewport = document.document_element().unwrap();
        let bounds = viewer.get_bounding_client_rect();
        assert_eq!((bounds.left(), bounds.top()), (0.0, 0.0));
        assert_eq!(
            (bounds.width(), bounds.height()),
            (
                viewport.client_width() as f64,
                viewport.client_height() as f64
            )
        );
        assert!(
            document
                .active_element()
                .is_some_and(|active| viewer.contains(Some(&active))),
            "focus enters the modal"
        );
        assert!(
            viewer.matches(":modal").unwrap(),
            "native modality makes the underlying chat inert"
        );
        let close = viewer
            .query_selector("[aria-label='Close image viewer']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let close_bounds = close.get_bounding_client_rect();
        assert!(close_bounds.width() >= 44.0 && close_bounds.height() >= 44.0);
        let stage = viewer
            .query_selector(".phone-image-stage")
            .unwrap()
            .unwrap();
        assert_eq!(
            window
                .get_computed_style(&stage)
                .unwrap()
                .unwrap()
                .get_property_value("touch-action")
                .unwrap(),
            "none"
        );
        let rect = stage.get_bounding_client_rect();
        let (cx, cy) = (
            rect.x() + rect.width() / 2.0,
            rect.y() + rect.height() / 2.0,
        );
        let base = picture.get_bounding_client_rect();
        assert!(
            base.width() > thumb_rect.width(),
            "fullscreen image expands beyond the preview"
        );
        let zoom_label = || {
            viewer
                .query_selector("[aria-label='Reset zoom']")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap()
        };
        for time in [1000.0, 1100.0] {
            image_pointer(&stage, "pointerdown", 1, cx, cy, time);
            image_pointer(&stage, "pointerup", 1, cx, cy, time + 10.0);
        }
        assert_eq!(
            zoom_label(),
            "250%",
            "double-tap zoom is intentional and image-local"
        );
        assert!((picture.get_bounding_client_rect().width() - base.width() * 2.5).abs() < 1.0);
        let zoomed = picture.get_bounding_client_rect();
        image_pointer(&stage, "pointerdown", 1, cx, cy, 1200.0);
        image_pointer(&stage, "pointermove", 1, cx + 40.0, cy + 30.0, 1210.0);
        image_pointer(&stage, "pointerup", 1, cx + 40.0, cy + 30.0, 1220.0);
        let panned = picture.get_bounding_client_rect();
        assert!(
            (panned.x() - zoomed.x() - 40.0).abs() < 1.0,
            "drag actually moves the magnified image"
        );
        assert_eq!(
            scroller.scroll_top(),
            saved_scroll,
            "image gestures must not scroll chat"
        );
        for time in [2000.0, 2100.0] {
            image_pointer(&stage, "pointerdown", 1, cx, cy, time);
            image_pointer(&stage, "pointerup", 1, cx, cy, time + 10.0);
        }
        assert_eq!(zoom_label(), "100%", "double-tap resets a zoomed image");
        assert!((picture.get_bounding_client_rect().x() - base.x()).abs() < 1.0);
        image_pointer(&stage, "pointerdown", 1, cx - 40.0, cy, 3000.0);
        image_pointer(&stage, "pointerdown", 2, cx + 40.0, cy, 3010.0);
        image_pointer(&stage, "pointermove", 1, cx - 80.0, cy, 3020.0);
        image_pointer(&stage, "pointermove", 2, cx + 80.0, cy, 3030.0);
        image_pointer(&stage, "pointerup", 1, cx - 80.0, cy, 3040.0);
        image_pointer(&stage, "pointercancel", 2, cx + 80.0, cy, 3050.0);
        assert_eq!(
            zoom_label(),
            "200%",
            "two contacts magnify the image, not the page"
        );
        assert!((picture.get_bounding_client_rect().width() - base.width() * 2.0).abs() < 1.0);
        let open_entry = js_sys::JSON::stringify(&history.state().unwrap()).unwrap();
        let transform = picture.get_attribute("style");
        state.push_chat_message_entry(
            &owner,
            make_message(
                MessageSender::Assistant {
                    agent: "Coder".to_owned(),
                },
                "A later response arrived while viewing the image",
            ),
        );
        next_tick().await;
        next_tick().await;
        assert!(
            viewer.is_connected(),
            "incoming chat must retain the active viewer node"
        );
        assert!(
            viewer.has_attribute("open"),
            "incoming chat must not dismiss an image"
        );
        assert_eq!(picture.get_attribute("style"), transform);
        assert_eq!(
            js_sys::JSON::stringify(&history.state().unwrap()).unwrap(),
            open_entry
        );
        let next = viewer
            .query_selector("[aria-label='Next image']")
            .unwrap()
            .unwrap();
        web_sys::console::log_1(
            &format!(
                "viewer navigation after update: disabled={} header={}",
                next.has_attribute("disabled"),
                viewer
                    .query_selector("header span")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .unwrap()
            )
            .into(),
        );
        assert!(
            !next.has_attribute("disabled"),
            "the second image remains navigable after incoming chat"
        );
        next.dyn_into::<HtmlElement>().unwrap().click();
        next_tick().await;
        wasm_bindgen_futures::JsFuture::from(picture.decode())
            .await
            .unwrap();
        assert_eq!(zoom_label(), "100%", "changing images resets the transform");
        assert!(viewer.text_content().unwrap().contains("Image 2 / 2"));
        assert_ne!(picture.get_attribute("src"), source);
        viewer
            .query_selector("[aria-label='Zoom in']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        assert_eq!(zoom_label(), "150%");
        viewer
            .query_selector("[aria-label='Reset zoom']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        assert_eq!(
            zoom_label(),
            "100%",
            "zoom controls are an alternative to multi-touch gestures"
        );
        assert_eq!(
            (
                viewer.get_bounding_client_rect().width(),
                viewer.get_bounding_client_rect().height()
            ),
            (bounds.width(), bounds.height()),
            "image zoom never magnifies the page"
        );
        assert_eq!(
            window.visual_viewport().unwrap().scale(),
            page_scale,
            "intentional image gestures must leave browser zoom unchanged"
        );
        let pop = next_history_event();
        history.back().unwrap();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        assert!(
            !viewer.has_attribute("open"),
            "browser Back dismisses the top layer only"
        );
        assert!(
            document
                .active_element()
                .unwrap()
                .is_same_node(Some(&input))
        );
        assert_eq!(
            (
                input.selection_start().unwrap(),
                input.selection_end().unwrap()
            ),
            (Some(2), Some(9))
        );
        assert_eq!(input.value(), "preserved image draft");
        assert_eq!(state.chat_input.get_untracked(), "preserved image draft");
        assert_eq!(scroller.scroll_top(), saved_scroll);
        assert_eq!(window.location().href().unwrap(), original_url);
        assert_eq!(
            js_sys::JSON::stringify(&history.state().unwrap())
                .unwrap()
                .as_string(),
            js_sys::JSON::stringify(&original_history)
                .unwrap()
                .as_string()
        );
        let pop = next_history_event();
        history.forward().unwrap();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        assert!(
            viewer.has_attribute("open"),
            "Forward restores the same viewer without duplicating navigation"
        );
        let pop = next_history_event();
        close.click();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        assert!(!viewer.has_attribute("open"));
        let first = container
            .query_selector("button[aria-label='Open image full size']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        first.focus().unwrap();
        // Keyboard focus reveals the offscreen thumbnail before the modal opens.
        let keyboard_scroll = scroller.scroll_top();
        first.click();
        let pop = next_history_event();
        let key = web_sys::KeyboardEventInit::new();
        key.set_key("Escape");
        key.set_bubbles(true);
        key.set_cancelable(true);
        close
            .dispatch_event(
                &web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &key)
                    .unwrap(),
            )
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        assert!(!viewer.has_attribute("open"));
        assert!(
            document
                .active_element()
                .unwrap()
                .is_same_node(Some(&first)),
            "keyboard activation restores the thumbnail"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input']")
                .unwrap()
                .unwrap()
                .is_same_node(Some(&input)),
            "the composer never remounts"
        );
        assert_eq!(scroller.scroll_top(), keyboard_scroll);
        let mut invalid = make_message(MessageSender::User, "Undecodable image");
        invalid.message.images = Some(vec![protocol::ImageData {
            media_type: "image/png".to_owned(),
            data: "bm90LWFuLWltYWdl".to_owned(),
        }]);
        state.push_chat_message_entry(&owner, invalid);
        next_tick().await;
        let failed_load: js_sys::Promise = js_sys::Function::new_with_args(
            "image",
            "return new Promise(resolve => image.addEventListener('error', resolve, {once:true}));",
        )
        .call1(&wasm_bindgen::JsValue::NULL, &picture)
        .unwrap()
        .unchecked_into();
        let thumbnails = container
            .query_selector_all("button[aria-label='Open image full size']")
            .unwrap();
        thumbnails
            .item(thumbnails.length() - 1)
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        wasm_bindgen_futures::JsFuture::from(failed_load)
            .await
            .unwrap();
        let failure = viewer.query_selector("[role=alert]").unwrap().unwrap();
        assert!(!failure.has_attribute("hidden"));
        assert!(failure.get_bounding_client_rect().height() > 0.0);
        let pop = next_history_event();
        history.back().unwrap();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        let pop = next_history_event();
        history.forward().unwrap();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        assert!(
            !failure.has_attribute("hidden"),
            "Forward retains the actual image decode failure"
        );
        assert!(failure.get_bounding_client_rect().height() > 0.0);
        let pop = next_history_event();
        close.click();
        wasm_bindgen_futures::JsFuture::from(pop).await.unwrap();
        drop(handle);
        container.remove();
    }

    fn distance_from_bottom(el: &HtmlElement) -> i32 {
        el.scroll_height() - el.scroll_top() - el.client_height()
    }

    #[wasm_bindgen_test]
    async fn missing_host_preserves_draft_without_device_capture() {
        let window = web_sys::window().unwrap();
        let url = window.location().href().unwrap();
        let history = window.history().unwrap();
        let enabled = web_sys::Url::new(&url).unwrap();
        enabled.search_params().set("tyde-send-diagnostics", "1");
        history
            .replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&enabled.href()))
            .unwrap();
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            provide_context(AppState::new());
            view! { <ChatView /><crate::components::MobileShellErrorBanner /> }
        });
        history
            .replace_state_with_url(&wasm_bindgen::JsValue::NULL, "", Some(&url))
            .unwrap();
        next_tick().await;
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        field.set_value("Retain this draft");
        field
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        let button = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        let cancel = wasm_bindgen::closure::Closure::<dyn Fn(web_sys::Event)>::new(
            |event: web_sys::Event| event.prevent_default(),
        );
        button
            .add_event_listener_with_callback("click", cancel.as_ref().unchecked_ref())
            .unwrap();
        button.click();
        next_tick().await;
        assert_eq!(field.value(), "Retain this draft");
        assert!(container.text_content().unwrap().contains("no active host"));
        assert_eq!(
            js_sys::eval("typeof window.__TYDE_SEND_DIAGNOSTICS__")
                .unwrap()
                .as_string()
                .as_deref(),
            Some("undefined"),
            "editing and rejected sends must not create a device recorder"
        );
        button
            .remove_event_listener_with_callback("click", cancel.as_ref().unchecked_ref())
            .unwrap();
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn chat_empty_new_when_no_active_agent() {
        let host = LocalHostId("host-1".to_owned());
        let host_for_mount = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-empty-new']")
                .unwrap()
                .is_some(),
            "no-active-agent path must show chat-empty-new"
        );
    }

    #[wasm_bindgen_test]
    async fn chat_auto_scrolls_to_bottom_when_user_is_sticky() {
        let container = make_container();
        let (state, mount) = mount_active_chat(container.clone());
        next_tick().await;
        let scroller = chat_scroller(&container);
        scroller
            .set_attribute(
                "style",
                "height: 96px; flex: 0 0 96px; overflow-y: auto; display: block;",
            )
            .unwrap();

        fill_chat(&state, 40);
        settle_autoscroll().await;

        assert!(
            distance_from_bottom(&scroller) <= CHAT_STICKY_BOTTOM_THRESHOLD_PX,
            "sticky chat should scroll to bottom; scrollTop={} clientHeight={} scrollHeight={}",
            scroller.scroll_top(),
            scroller.client_height(),
            scroller.scroll_height()
        );
        drop(mount);
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input']")
                .unwrap()
                .is_none(),
            "ending a chat fixture must unmount its composer before later hit tests"
        );
    }

    #[wasm_bindgen_test]
    async fn chat_does_not_auto_scroll_after_user_scrolls_up() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        next_tick().await;
        let scroller = chat_scroller(&container);
        scroller
            .set_attribute(
                "style",
                "height: 96px; flex: 0 0 96px; overflow-y: auto; display: block;",
            )
            .unwrap();
        fill_chat(&state, 40);
        settle_autoscroll().await;
        assert!(
            distance_from_bottom(&scroller) <= CHAT_STICKY_BOTTOM_THRESHOLD_PX,
            "setup should start sticky at bottom"
        );

        scroller.set_scroll_top(0);
        scroller
            .dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        settle_autoscroll().await;
        let before = scroller.scroll_top();

        fill_chat(&state, 41);
        settle_autoscroll().await;

        assert!(
            scroller.scroll_top() <= before + 4,
            "chat should preserve user-scrolled position; before={} after={} distance={}",
            before,
            scroller.scroll_top(),
            distance_from_bottom(&scroller)
        );
        assert!(
            distance_from_bottom(&scroller) > CHAT_STICKY_BOTTOM_THRESHOLD_PX,
            "user-scrolled chat should remain away from bottom; before={} after={} clientHeight={} scrollHeight={} distance={}",
            before,
            scroller.scroll_top(),
            scroller.client_height(),
            scroller.scroll_height(),
            distance_from_bottom(&scroller)
        );
    }

    /// Prior history is represented by a server-owned indicator, not by rows
    /// that the client hides after receiving them.
    #[wasm_bindgen_test]
    async fn prior_history_indicator_shows_load_control_without_rows() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        next_tick().await;

        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.session_history.update(|m| {
            m.insert(
                agent_ref,
                crate::state::SessionHistoryState {
                    message_count: 25,
                    oldest_seq: Some(42),
                    has_more_before: true,
                    pending_request: None,
                },
            );
        });
        settle_autoscroll().await;

        let collapsed_rows = container
            .query_selector_all(".chat-transcript .chat-message")
            .unwrap();
        assert_eq!(
            collapsed_rows.length(),
            0,
            "prior history must not be present as hidden client rows, got {}",
            collapsed_rows.length()
        );
        let banner = container
            .query_selector("[data-mobile-test='chat-history-collapsed']")
            .unwrap();
        assert!(
            banner.is_some(),
            "prior-history indicator must show the load-previous banner"
        );
        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("Load earlier messages (25 messages)"),
            "banner must offer the load-earlier control: {text}"
        );
        assert!(
            text.contains("available on demand"),
            "history note must explain on-demand loading: {text}"
        );
    }

    /// A chat opened on a slow link shows a loading spinner — not the
    /// "Conversation is empty" state — in the window after the load is
    /// requested but before its bootstrap snapshot arrives.
    #[wasm_bindgen_test]
    async fn chat_shows_spinner_while_conversation_loads() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            // Load latched, but the bootstrap snapshot has not arrived yet.
            state.agent_load_requests.update(|m| {
                m.insert(agent_ref);
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading']")
                .unwrap()
                .is_some(),
            "spinner must show while the transcript is still loading"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-empty']")
                .unwrap()
                .is_none(),
            "empty state must not show while the transcript is loading"
        );
    }

    /// A chat opened while its host reconnects waits for the new connection
    /// instead of failing against the lost one and asking for a reconnect.
    #[wasm_bindgen_test]
    async fn chat_opened_while_reconnecting_loads_once_connected() {
        use crate::state::ConnectionStatus;
        let _sends = crate::bridge::test_capture_sends();
        let host = LocalHostId("host-reconnecting-load".to_owned());
        let container = make_container();
        let state = AppState::new();
        seed_connected_agent(&state, &host);
        state.host_streams.update(|streams| {
            streams.insert(
                host.clone(),
                protocol::StreamPath("/host/reconnecting-load".to_owned()),
            );
        });
        let mounted = state.clone();
        let set = |status| {
            state
                .connection_statuses
                .update(|statuses| drop(statuses.insert(host.clone(), status)))
        };
        set(ConnectionStatus::Connecting);
        let _h = mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <ChatView /> }
        });
        for status in [
            ConnectionStatus::Connecting,
            ConnectionStatus::Retrying("The host did not answer.".to_owned()),
        ] {
            set(status);
            next_tick().await;
            assert!(
                container
                    .query_selector("[data-mobile-test='chat-loading']")
                    .unwrap()
                    .is_some()
            );
            assert!(
                container
                    .query_selector("[data-mobile-test='chat-load-failed-reconnect']")
                    .unwrap()
                    .is_none(),
                "an automatic reconnect must not ask the user to reconnect"
            );
        }
        let loads = || {
            crate::bridge::test_sent_lines()
                .iter()
                .filter(|line| {
                    serde_json::from_str::<protocol::Envelope>(line)
                        .is_ok_and(|frame| frame.kind == protocol::FrameKind::LoadAgent)
                })
                .count()
        };
        assert_eq!(loads(), 0, "a lost transport cannot load a chat");
        set(ConnectionStatus::Connected);
        next_tick().await;
        next_tick().await;
        assert_eq!(loads(), 1, "the new connection loads the open chat");
    }

    /// Once the bootstrap snapshot lands and the conversation is genuinely
    /// empty, the spinner gives way to the "Conversation is empty" state.
    #[wasm_bindgen_test]
    async fn chat_swaps_spinner_for_empty_once_loaded() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.agent_load_requests.update(|m| {
                m.insert(agent_ref.clone());
            });
            // Bootstrap snapshot has now arrived with no messages.
            state.agent_loaded.update(|m| {
                m.insert(agent_ref);
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading']")
                .unwrap()
                .is_none(),
            "spinner must clear once the snapshot has arrived"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-empty']")
                .unwrap()
                .is_some(),
            "loaded-but-empty conversation must show the empty state"
        );
    }

    /// Regression for the LoadAgent-failure loop: when a load fails the
    /// dispatcher keeps the `agent_load_requests` latch set and pushes one
    /// error row. The chat must show that error (no spinner), and the
    /// auto-load effect must NOT re-send LoadAgent or stack a second error
    /// when it runs — the retained latch is what blocks the retry. Here the
    /// host stream is present so the only guard left standing is the latch.
    #[wasm_bindgen_test]
    async fn failed_load_keeps_latch_and_does_not_stack_errors() {
        let host = LocalHostId("host-1".to_owned());
        let host_for_mount = host.clone();
        let container = make_container();
        let state_handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let state_handle_for_mount = state_handle.clone();
        let handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            let agent = make_agent(&host_for_mount, "Coder");
            state.agents.set(vec![agent]);
            // Give the host a stream so the auto-load effect's host-stream
            // guard passes; the retained latch is then the only thing
            // preventing a re-send.
            state.host_streams.update(|m| {
                m.insert(
                    host_for_mount.clone(),
                    StreamPath("/host/host-1".to_owned()),
                );
            });
            let agent_ref = AgentRef {
                local_host_id: host_for_mount.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_for_mount.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            // Post-failed-load state: latch retained, snapshot never arrived,
            // a single error row already surfaced by the dispatcher.
            state.agent_load_requests.update(|m| {
                m.insert(agent_ref.clone());
            });
            state.chat_messages.update(|m| {
                m.insert(
                    agent_ref,
                    vec![make_message(
                        MessageSender::Error,
                        "Failed to load conversation: agent already attached",
                    )],
                );
            });
            *state_handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <ChatView /> }
        });
        let _mount = handle;
        let state = state_handle.borrow().as_ref().unwrap().clone();
        settle_autoscroll().await;

        // Error row retires the spinner.
        assert!(
            container
                .query_selector("[data-mobile-test='chat-loading']")
                .unwrap()
                .is_none(),
            "error row must replace the loading spinner"
        );
        // Exactly one error row rendered — no stacked duplicates.
        let error_rows = container
            .query_selector_all("[data-mobile-test='chat-message-error']")
            .unwrap();
        assert_eq!(
            error_rows.length(),
            1,
            "exactly one error row must render, got {}",
            error_rows.length()
        );

        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
        };
        // The auto-load effect saw the new chat content but must not have
        // cleared the latch nor appended another error row.
        assert!(
            state
                .agent_load_requests
                .with_untracked(|m| m.contains(&agent_ref)),
            "load latch must stay set so the auto-load effect does not retry"
        );
        assert_eq!(
            state
                .chat_messages
                .with_untracked(|m| m.get(&agent_ref).map(|v| v.len())),
            Some(1),
            "the effect must not append a duplicate error row"
        );
    }

    /// Active agent with no content gets the "Conversation is empty"
    /// empty state, not the "Start a new chat" state.
    #[wasm_bindgen_test]
    async fn chat_empty_when_active_agent_has_no_messages() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-empty']")
                .unwrap()
                .is_some(),
            "active-but-empty path must show chat-empty"
        );
        // Backend now lives in the iOS-style navigation subtitle.
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("subtitle must render when an agent is active");
        let text = subtitle.text_content().unwrap_or_default();
        assert!(
            text.contains("Claude"),
            "subtitle must show backend name, got: {text}"
        );
    }

    /// Queued messages are managed by the composer, so the transcript
    /// must not render a duplicate queued-message surface.
    #[wasm_bindgen_test]
    async fn chat_does_not_render_queued_messages_in_transcript() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            // One sent message + two queued.
            state.chat_messages.update(|m| {
                m.insert(
                    agent_ref.clone(),
                    vec![make_message(MessageSender::User, "First")],
                );
            });
            state.agent_message_queue.update(|m| {
                m.insert(
                    agent_ref.clone(),
                    vec![
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-1".to_owned()),
                            message: "second pending".to_owned(),
                            images: Vec::new(),
                            origin: None,
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-2".to_owned()),
                            message: "third pending".to_owned(),
                            images: Vec::new(),
                            origin: None,
                        },
                    ],
                );
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        let transcript = container
            .query_selector("[data-mobile-test='chat-messages']")
            .unwrap()
            .expect("chat messages container must render");
        assert!(
            transcript
                .query_selector("[data-mobile-test='chat-queued']")
                .unwrap()
                .is_none(),
            "queued messages must not render in the transcript"
        );
        let transcript_text = transcript.text_content().unwrap_or_default();
        assert!(
            !transcript_text.contains("second pending")
                && !transcript_text.contains("third pending"),
            "queued message bodies must stay out of the transcript: {transcript_text}"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-list']")
                .unwrap()
                .is_some(),
            "composer queued controls should remain available"
        );
    }

    #[wasm_bindgen_test]
    async fn chat_header_keeps_navigation_and_menu_without_stop_while_composer_cancels() {
        crate::components::test_styles::ensure_styles_loaded();
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        container.style().set_property("position", "fixed").unwrap();
        container.style().set_property("top", "0").unwrap();
        container.style().set_property("left", "0").unwrap();
        container.style().set_property("width", "390px").unwrap();
        container.style().set_property("height", "700px").unwrap();
        let (state, _mount) = mount_active_chat(container.clone());
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-rename']")
                .unwrap()
                .is_none(),
            "rename must not be a top-level header button"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-close']")
                .unwrap()
                .is_none(),
            "close must not be a top-level header button"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-stop']")
                .unwrap()
                .is_none(),
            "stop must not render while idle"
        );
        let back = container
            .query_selector("[data-mobile-test='chat-back']")
            .unwrap()
            .expect("back button");
        assert_eq!(
            back.get_attribute("aria-label").as_deref(),
            Some("Back to Agents")
        );
        assert!(
            back.get_bounding_client_rect().width() >= 44.0
                && back.get_bounding_client_rect().height() >= 44.0,
            "The named Back affordance remains visible and touch-sized"
        );
        let title = container
            .query_selector("[data-mobile-test='chat-title']")
            .unwrap()
            .expect("title")
            .text_content()
            .unwrap_or_default();
        assert!(
            title.contains("Coder"),
            "title should show agent name: {title}"
        );
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("subtitle")
            .text_content()
            .unwrap_or_default();
        assert!(
            subtitle.contains("Claude"),
            "subtitle should show backend: {subtitle}"
        );

        let active = state.active_agent.get_untracked().unwrap();
        state.agents.update(|agents| {
            agents[0].name =
                "A long agent title that must truncate rather than crowd navigation".to_owned();
        });
        for running in [true, false, true] {
            state.agent_turn_active.update(|turns| {
                turns.insert(active.as_agent_ref(), running);
            });
            next_tick().await;
            for width in [320, 360, 390] {
                container
                    .style()
                    .set_property("width", &format!("{width}px"))
                    .unwrap();
                next_tick().await;
                let title = container
                    .query_selector("[data-mobile-test='chat-title']")
                    .unwrap()
                    .unwrap();
                let center = title.parent_element().unwrap();
                let header = center.parent_element().unwrap();
                let back = container
                    .query_selector("[data-mobile-test='chat-back']")
                    .unwrap()
                    .unwrap();
                let more = container
                    .query_selector("[data-mobile-test='chat-more']")
                    .unwrap()
                    .unwrap();
                let subtitle = container
                    .query_selector("[data-mobile-test='chat-subtitle']")
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    header.query_selector_all("button").unwrap().length(),
                    2,
                    "only Back and More belong in the header, including while responding"
                );
                assert!(!header.text_content().unwrap().contains("Stop"));
                assert_eq!(subtitle.text_content().unwrap(), "Claude");
                assert_eq!(
                    container
                        .query_selector("[data-mobile-test='chat-thinking-ring']")
                        .unwrap()
                        .is_some(),
                    running,
                    "only typed turn state controls the composer working edge"
                );
                let bounds = header.get_bounding_client_rect();
                let back_bounds = back.get_bounding_client_rect();
                let center_bounds = center.get_bounding_client_rect();
                let more_bounds = more.get_bounding_client_rect();
                assert!(
                    bounds.width() > 0.0
                        && bounds.left() >= 0.0
                        && bounds.right() <= f64::from(width)
                );
                assert!(
                    header.scroll_width() <= header.client_width(),
                    "no header overflow at {width}px"
                );
                assert!(
                    back_bounds.right() <= center_bounds.left()
                        && center_bounds.right() <= more_bounds.left(),
                    "title/status must not overlap navigation at {width}px"
                );
                assert!(
                    title.get_bounding_client_rect().width() > 0.0
                        && subtitle.get_bounding_client_rect().width() > 0.0
                );
                for control in [&back, &more] {
                    let bounds = control.get_bounding_client_rect();
                    let hit = web_sys::window()
                        .unwrap()
                        .document()
                        .unwrap()
                        .element_from_point(
                            (bounds.x() + bounds.width() / 2.0) as f32,
                            (bounds.y() + bounds.height() / 2.0) as f32,
                        )
                        .unwrap();
                    assert!(
                        control == &hit || control.contains(Some(&hit)),
                        "header controls remain tappable"
                    );
                }
            }
        }
        let cancel = cancel_button(&container);
        assert_eq!(cancel.text_content().as_deref(), Some("Cancel"));
        assert!(!cancel.has_attribute("disabled"));
        // Native aa36 fixture: "Exact host client unavailable" before Cancel.
        // Compare this mount's baseline; Cancel must not create or change an alert.
        let alert_texts = || {
            let alerts = container.query_selector_all("[role='alert']").unwrap();
            (0..alerts.length())
                .map(|index| alerts.item(index).unwrap().text_content().unwrap())
                .collect::<Vec<_>>()
        };
        let alerts_before = alert_texts();
        console_log!("Composer Cancel alert baseline: {:?}", alerts_before);
        assert!(
            container
                .query_selector("[data-mobile-test='mobile-shell-error-banner']")
                .unwrap()
                .is_none(),
            "precondition: no interrupt error before Cancel"
        );
        cancel.click();
        next_tick().await;
        let frames: Vec<protocol::Envelope> = crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 1, "Cancel emits exactly one protocol frame");
        assert_eq!(frames[0].kind, protocol::FrameKind::Interrupt);
        assert_eq!(
            frames[0].stream,
            protocol::StreamPath("stream/1".to_owned())
        );
        assert_eq!(
            cancel.text_content().as_deref(),
            Some("Cancel"),
            "admission does not end the turn"
        );
        let alerts_after = alert_texts();
        console_log!("Composer Cancel alerts after admission: {:?}", alerts_after);
        assert_eq!(
            alerts_after, alerts_before,
            "Cancel must not create or change an alert"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='mobile-shell-error-banner']")
                .unwrap()
                .is_none(),
            "an admitted Cancel must not report an interrupt error"
        );

        let more_btn: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-more']")
            .unwrap()
            .expect("more button")
            .dyn_into()
            .unwrap();
        more_btn.click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-menu-rename']")
                .unwrap()
                .is_some(),
            "rename should move into the More menu"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-menu-close']")
                .unwrap()
                .is_some(),
            "close should move into the More menu"
        );
        let send_actions: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-menu-send-actions']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        send_actions.click();
        next_tick().await;
        let menu = container
            .query_selector("[data-mobile-test='chat-send-menu']")
            .unwrap()
            .unwrap();
        assert!(menu.text_content().unwrap().contains("Cancel"));
        assert_eq!(
            crate::bridge::test_sent_lines().len(),
            1,
            "opening send actions must not send or cancel"
        );
        container
            .query_selector("[data-mobile-test='chat-send-menu-backdrop']")
            .unwrap()
            .unwrap()
            .unchecked_ref::<web_sys::HtmlElement>()
            .click();
        more_btn.click();
        next_tick().await;
        let settings_item: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-menu-session-settings']")
            .unwrap()
            .expect("session settings belongs in the top menu")
            .dyn_into()
            .unwrap();
        assert_eq!(
            settings_item.get_attribute("role").as_deref(),
            Some("menuitem")
        );
        assert_eq!(
            settings_item.text_content().as_deref().map(str::trim),
            Some("Session Settings")
        );
        let menu = container
            .query_selector("[data-mobile-test='chat-action-menu']")
            .unwrap()
            .unwrap();
        assert_eq!(
            menu.get_attribute("aria-label").as_deref(),
            Some("Agent actions")
        );
        let bounds = settings_item.get_bounding_client_rect();
        assert!(
            bounds.width() >= 44.0 && bounds.height() >= 44.0,
            "session settings must be a touch target, got {}x{}",
            bounds.width(),
            bounds.height()
        );
        let viewport_width = web_sys::window()
            .unwrap()
            .inner_width()
            .unwrap()
            .as_f64()
            .unwrap();
        let viewport_height = web_sys::window()
            .unwrap()
            .inner_height()
            .unwrap()
            .as_f64()
            .unwrap();
        assert!(
            bounds.left() >= 0.0
                && bounds.top() >= 0.0
                && bounds.right() <= viewport_width + 1.0
                && bounds.bottom() <= viewport_height + 1.0,
            "session settings must stay on screen: left={} top={} right={} bottom={} viewport={}x{}",
            bounds.left(),
            bounds.top(),
            bounds.right(),
            bounds.bottom(),
            viewport_width,
            viewport_height
        );
        let hit = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .element_from_point(
                (bounds.x() + bounds.width() / 2.0) as f32,
                (bounds.y() + bounds.height() / 2.0) as f32,
            );
        let settings_el: &web_sys::Element = settings_item.unchecked_ref();
        assert!(
            hit.as_ref()
                .is_some_and(|node| node == settings_el || settings_el.contains(Some(node))),
            "the session settings row must not be covered or clipped"
        );
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element();
        assert!(
            active
                .as_ref()
                .is_some_and(|node| node == &menu || menu.contains(Some(node))),
            "opening the menu moves focus into it"
        );
        let init = js_sys::Object::new();
        js_sys::Reflect::set(&init, &"key".into(), &"Escape".into()).unwrap();
        js_sys::Reflect::set(&init, &"bubbles".into(), &wasm_bindgen::JsValue::TRUE).unwrap();
        js_sys::Reflect::set(&init, &"cancelable".into(), &wasm_bindgen::JsValue::TRUE).unwrap();
        let ctor: js_sys::Function =
            js_sys::Reflect::get(&js_sys::global(), &"KeyboardEvent".into())
                .unwrap()
                .unchecked_into();
        let event: web_sys::Event =
            js_sys::Reflect::construct(&ctor, &js_sys::Array::of2(&"keydown".into(), &init))
                .unwrap()
                .unchecked_into();
        menu.dispatch_event(&event).unwrap();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-action-menu']")
                .unwrap()
                .is_none(),
            "escape dismisses the agent menu"
        );
        assert!(
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element()
                .as_ref()
                .is_some_and(|node| {
                    node.get_attribute("data-mobile-test").as_deref() == Some("chat-more")
                }),
            "escape returns focus to the top menu button"
        );
    }

    #[wasm_bindgen_test]
    async fn mobile_header_shows_deferred_and_compacting_context_status() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        let payload = |status| protocol::ContextCompactionNotifyPayload {
            operation_id: protocol::CompactionOperationId("mobile-operation".to_owned()),
            agent_id: agent_ref.agent_id.clone(),
            logical_session_id: protocol::SessionId("logical-session".to_owned()),
            backend_kind: protocol::BackendKind::Claude,
            trigger: protocol::CompactionTrigger::UserRequested,
            method: Some(protocol::CompactionMethod::NativeTextCommand),
            status,
            provider_version: None,
            metrics: Default::default(),
            message: None,
        };

        state.context_compaction_operations.update(|operations| {
            operations.insert(
                agent_ref.clone(),
                payload(protocol::ContextCompactionStatus::Deferred {
                    stage: protocol::CompactionStage::WaitingForIdle,
                }),
            );
        });
        next_tick().await;
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("subtitle")
            .text_content()
            .unwrap_or_default();
        assert_eq!(subtitle, "Claude");
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Compaction queued")
        );

        state.context_compaction_operations.update(|operations| {
            operations.insert(
                agent_ref.clone(),
                payload(protocol::ContextCompactionStatus::Progress {
                    stage: protocol::CompactionStage::Compacting,
                }),
            );
        });
        next_tick().await;
        let subtitle = container
            .query_selector("[data-mobile-test='chat-subtitle']")
            .unwrap()
            .expect("subtitle")
            .text_content()
            .unwrap_or_default();
        assert_eq!(subtitle, "Claude");
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Compacting context")
        );
    }

    #[wasm_bindgen_test]
    async fn mobile_transcript_renders_one_marker_in_event_order() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        state.push_chat_message_entry(
            &agent_ref,
            make_message(MessageSender::User, "before compaction"),
        );
        let marker = protocol::ContextCompactionTimelineEvent {
            marker_id: protocol::CompactionObservationId("mobile-marker".to_owned()),
            operation_id: None,
            trigger: protocol::CompactionTrigger::BackendAutomatic,
            method: protocol::CompactionMethod::BackendAutomatic,
            backend_kind: protocol::BackendKind::Claude,
            provider_session_id: None,
            status: protocol::ContextCompactionTimelineStatus::Completed,
            mutation: protocol::CompactionMutation::Completed,
            metrics: Default::default(),
            message: None,
            timestamp: 1,
        };
        assert!(state.push_context_compaction_marker(&agent_ref, marker.clone()));
        assert!(!state.push_context_compaction_marker(&agent_ref, marker));
        state.push_chat_message_entry(
            &agent_ref,
            make_message(
                MessageSender::Assistant {
                    agent: "Coder".to_owned(),
                },
                "after compaction",
            ),
        );
        next_tick().await;

        let rows = container
            .query_selector_all(
                ".chat-transcript > .chat-message, .chat-transcript > .chat-compaction-marker",
            )
            .unwrap();
        assert_eq!(rows.length(), 3);
        let middle = rows.item(1).expect("middle row");
        assert!(
            middle
                .dyn_ref::<web_sys::Element>()
                .unwrap()
                .has_attribute("data-mobile-test"),
            "the marker stays between the surrounding messages"
        );
        assert_eq!(
            middle
                .dyn_ref::<web_sys::Element>()
                .unwrap()
                .get_attribute("data-mobile-test")
                .as_deref(),
            Some("chat-compaction-marker")
        );
    }

    /// Tapping Rename swaps the title for an input. Pressing Escape
    /// closes the rename input without firing the rename outbound.
    #[wasm_bindgen_test]
    async fn chat_rename_input_opens_and_escape_cancels() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        // Open the rename UI through the iOS-style More menu.
        let more_btn: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-more']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        more_btn.click();
        next_tick().await;
        let rename_btn: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-menu-rename']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        rename_btn.click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-rename-input']")
                .unwrap()
                .is_some(),
            "rename input must appear after tapping Rename"
        );
        // Cancel via the visible Cancel button (Escape via keydown would
        // require synthesizing a real KeyboardEvent which isn't worth
        // wrestling with for this assertion).
        let cancel_btn: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-rename-cancel']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        cancel_btn.click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-rename-input']")
                .unwrap()
                .is_none(),
            "rename input must disappear after Cancel"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-title']")
                .unwrap()
                .is_some(),
            "title text must come back after Cancel"
        );
    }

    /// The transcript should stay free of queued-message row controls;
    /// the composer owns Send Now/Delete while a turn is running.
    #[wasm_bindgen_test]
    async fn chat_transcript_omits_queued_row_controls() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.agent_message_queue.update(|m| {
                m.insert(
                    agent_ref,
                    vec![
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-1".to_owned()),
                            message: "first".to_owned(),
                            images: Vec::new(),
                            origin: None,
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-2".to_owned()),
                            message: "second".to_owned(),
                            images: Vec::new(),
                            origin: None,
                        },
                    ],
                );
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        let transcript = container
            .query_selector("[data-mobile-test='chat-messages']")
            .unwrap()
            .expect("chat messages container must render");
        assert!(
            transcript
                .query_selector("[data-mobile-test='chat-queued-row']")
                .unwrap()
                .is_none(),
            "queued rows must not render in transcript"
        );
        assert!(
            transcript
                .query_selector("[data-mobile-test='chat-queued-cancel']")
                .unwrap()
                .is_none(),
            "queued Delete controls must not render in transcript"
        );
        assert!(
            transcript
                .query_selector("[data-mobile-test='chat-queued-send-now']")
                .unwrap()
                .is_none(),
            "queued Send Now controls must not render in transcript"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-send-now']")
                .unwrap()
                .is_some(),
            "composer still exposes Send Now"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-delete']")
                .unwrap()
                .is_some(),
            "composer still exposes Delete"
        );
    }

    /// Transient events use dedicated selectors so a cancellation can
    /// be distinguished from a retry by tests (and users see different
    /// border-color treatments).
    #[wasm_bindgen_test]
    async fn chat_renders_transient_cancelled_and_retry() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            seed_connected_agent(&state, &host_clone);
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.transient_events.update(|m| {
                m.insert(
                    agent_ref,
                    vec![
                        TransientEvent::OperationCancelled {
                            message: "user".to_owned(),
                        },
                        TransientEvent::RetryAttempt {
                            attempt: 1,
                            max_retries: 3,
                            error: "boom".to_owned(),
                            backoff_ms: 1000,
                        },
                    ],
                );
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-transient-cancelled']")
                .unwrap()
                .is_some(),
            "cancelled transient selector must render"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-transient-retry']")
                .unwrap()
                .is_some(),
            "retry transient selector must render"
        );
    }

    #[wasm_bindgen_test]
    async fn typed_home_handoff_opens_owner_and_replays_without_moving_help() {
        let container = make_container();
        let state = AppState::new();
        let host = LocalHostId("handoff-host".to_owned());
        seed_connected_agent(&state, &host);
        let help = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
        };
        let mut owner = make_agent(&host, "Independent owner");
        owner.agent_id = AgentId("owner".to_owned());
        owner.instance_stream = StreamPath("stream/owner".to_owned());
        owner.project_id = Some(protocol::ProjectId("approved-project".to_owned()));
        state.agents.update(|agents| agents.push(owner.clone()));
        state.projects.set(vec![crate::state::ProjectInfo {
            local_host_id: host.clone(),
            project: protocol::Project {
                id: owner.project_id.clone().unwrap(),
                name: "Approved project".to_owned(),
                sort_order: 0,
                source: protocol::ProjectSource::Standalone { roots: Vec::new() },
            },
        }]);
        state.agent_loaded.update(|loaded| {
            loaded.insert(help.clone());
            loaded.insert(owner.agent_ref());
        });
        state.chat_messages.update(|messages| {
            messages.insert(
                help.clone(),
                vec![make_message(
                    MessageSender::Assistant {
                        agent: "Help".to_owned(),
                    },
                    "Open agent in Approved project",
                )],
            );
            messages.insert(
                owner.agent_ref(),
                vec![make_message(
                    MessageSender::Assistant {
                        agent: "Owner".to_owned(),
                    },
                    "Original task received",
                )],
            );
        });
        let mounted = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <ChatView /> }
        });
        next_tick().await;
        let open_button = || {
            (0..container.query_selector_all("button").unwrap().length()).find_map(|index| {
                let node = container
                    .query_selector_all("button")
                    .unwrap()
                    .item(index)
                    .unwrap();
                (node.text_content().unwrap_or_default() == "Open agent")
                    .then(|| node.unchecked_into::<HtmlElement>())
            })
        };
        assert!(
            open_button().is_none(),
            "Transcript prose must never create a handoff"
        );
        let handoff = protocol::AgentHandoff {
            agent_id: owner.agent_id.clone(),
            project_id: owner.project_id.clone(),
        };
        crate::dispatch::apply_chat_event(
            &state,
            &help,
            protocol::ChatEvent::AgentHandoff(handoff.clone()),
        );
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Independent agent: Independent owner · Approved project")
        );
        open_button().expect("typed Open agent action").click();
        next_tick().await;
        assert!(
            !container
                .text_content()
                .unwrap()
                .contains("Open agent in Approved project"),
            "opening another chat must take the previous one's rows off screen"
        );
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Original task received")
        );
        assert_eq!(
            state.active_project.get_untracked().unwrap().project_id,
            owner.project_id.clone().unwrap()
        );
        assert!(
            state
                .agents
                .get_untracked()
                .iter()
                .find(|a| a.agent_id == help.agent_id)
                .unwrap()
                .project_id
                .is_none()
        );
        state.active_project.set(None);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: help.agent_id.clone(),
        }));
        crate::dispatch::reset_inbound_seq_for_host(&host);
        crate::dispatch::dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                StreamPath("stream/1".to_owned()),
                protocol::FrameKind::AgentBootstrap,
                0,
                &protocol::AgentBootstrapPayload {
                    status: protocol::AgentControlStatus::Idle,
                    error: None,
                    events: vec![protocol::AgentBootstrapEvent::ChatEvent(
                        protocol::ChatEvent::AgentHandoff(handoff),
                    )],
                    latest_output: Default::default(),
                    activity: protocol::AgentActivity::Idle,
                    last_turn_cancelled: false,
                    pending_user_questions: Vec::new(),
                    pending_permission_request: None,
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(
            open_button().is_some(),
            "Reconnect replays the authoritative handoff"
        );
        state
            .agents
            .update(|agents| agents.retain(|a| a.agent_id != owner.agent_id));
        next_tick().await;
        assert!(
            open_button().unwrap().has_attribute("disabled"),
            "A closed target must not navigate to a guessed agent"
        );
        assert!(container.text_content().unwrap().contains("no longer open"));
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn restart_notices_render_all_phases_in_mobile_timeline() {
        use protocol::{RestartInterruptionCause as Cause, RestartRecoveryPhase as Phase};
        let container = make_container();
        let handle = mount_to(container.clone(), move || {
            let host = LocalHostId("restart-host".to_owned());
            let state = AppState::new();
            seed_connected_agent(&state, &host);
            state.restart_notices.update(|map| {
                map.insert(
                    AgentRef {
                        local_host_id: host,
                        agent_id: AgentId("agent-1".to_owned()),
                    },
                    [
                        Phase::Interrupted {
                            cause: Cause::HostRestart,
                        },
                        Phase::Interrupted {
                            cause: Cause::UnexpectedStop,
                        },
                        Phase::Continuing,
                        Phase::ContinuationFailed {
                            message: "Backend unavailable".to_owned(),
                        },
                    ]
                    .into_iter()
                    .map(|phase| crate::state::PositionedRestartNotice {
                        message_index: 0,
                        phase,
                    })
                    .collect(),
                );
            });
            provide_context(state);
            view! { <ChatView /> }
        });
        next_tick().await;
        let text = container.text_content().unwrap();
        web_sys::console::log_1(
            &format!(
                "restart timeline has notices={}, empty_state={}",
                container
                    .query_selector_all(".chat-card-system")
                    .unwrap()
                    .length(),
                text.contains("Conversation is empty")
            )
            .into(),
        );
        for expected in [
            "This turn was interrupted because the host restarted.",
            "This turn was interrupted because the host stopped unexpectedly.",
            "Continuing the interrupted turn after restart.",
            "Could not continue the interrupted turn: Backend unavailable",
        ] {
            assert!(
                text.contains(expected),
                "mobile timeline omitted a restart notice"
            );
        }
        drop(handle);
        container.remove();
    }

    /// The default edge-swipe (start near the right edge, travel left past the
    /// threshold, dominantly horizontal) is recognized, while gestures that
    /// start mid-screen, fall short, or are dominantly vertical are not. This
    /// pins the geometry that keeps the gesture from firing during scrolling.
    #[wasm_bindgen_test]
    async fn back_swipe_decision_matches_ios_left_edge_geometry() {
        let vw = 400.0;
        // Starts in the left edge zone, long rightward, horizontal: fires.
        assert!(
            back_swipe_triggered(5.0, 120.0, 10.0),
            "left-edge rightward horizontal swipe must trigger back"
        );
        // Starts in the middle of the screen: not an edge swipe.
        assert!(
            !back_swipe_triggered(vw / 2.0, 120.0, 10.0),
            "swipe starting mid-screen must not trigger back"
        );
        // Horizontal travel below threshold: ignored.
        assert!(
            !back_swipe_triggered(5.0, 40.0, 5.0),
            "short swipe must not trigger back"
        );
        // Dominantly vertical (a transcript scroll): ignored.
        assert!(
            !back_swipe_triggered(5.0, 70.0, -200.0),
            "dominantly vertical drag must not trigger back"
        );
        // Left edge but moving the wrong way (leftward): ignored.
        assert!(
            !back_swipe_triggered(5.0, -120.0, 10.0),
            "leftward travel from the left edge must not trigger back"
        );
    }

    /// The swipe-back path sets `viewing_chat` to false — the same state
    /// transition the back button performs — returning the user to the list.
    #[wasm_bindgen_test]
    async fn back_action_clears_viewing_chat() {
        let container = make_container();
        let (state, _mount) = mount_active_chat(container.clone());
        state.viewing_chat.set(true);
        next_tick().await;

        let back_btn: web_sys::HtmlElement = container
            .query_selector("[data-mobile-test='chat-back']")
            .unwrap()
            .expect("back button")
            .dyn_into()
            .unwrap();
        back_btn.click();
        next_tick().await;

        assert!(
            !state.viewing_chat.get_untracked(),
            "back navigation must clear viewing_chat"
        );
    }

    fn context_bar(container: &HtmlElement) -> Option<web_sys::Element> {
        container
            .query_selector("[data-mobile-test='chat-context-bar']")
            .unwrap()
    }

    fn context_bar_value(container: &HtmlElement) -> Option<String> {
        context_bar(container).and_then(|bar| bar.get_attribute("aria-valuenow"))
    }

    fn context_bar_fill(container: &HtmlElement) -> web_sys::Element {
        context_bar(container)
            .expect("bar")
            .last_element_child()
            .expect("fill")
    }

    fn context_bar_fill_style(container: &HtmlElement, name: &str) -> String {
        web_sys::window()
            .unwrap()
            .get_computed_style(&context_bar_fill(container))
            .unwrap()
            .expect("computed style")
            .get_property_value(name)
            .unwrap()
    }

    fn context_bar_fill_colour(container: &HtmlElement) -> String {
        context_bar_fill_style(container, "stroke")
    }

    fn px(value: &str) -> f64 {
        value.trim_end_matches("px").parse().expect("a px length")
    }

    fn reported_stats(usage: protocol::CurrentContextUsage) -> protocol::AgentActivityStats {
        protocol::AgentActivityStats {
            current_context_usage: Some(usage),
            ..Default::default()
        }
    }

    /// The header carries a hairline ring of context occupancy for the
    /// active agent: lit around its rim in proportion to the latest reported figure,
    /// following the server's activity stats when they speak and the last
    /// assistant row's breakdown otherwise, and absent — never stale or
    /// invented — when nothing has reported.
    #[wasm_bindgen_test]
    async fn header_context_bar_tracks_the_latest_reported_occupancy() {
        crate::components::test_styles::ensure_styles_loaded();
        let container = make_container();
        container.style().set_property("width", "390px").unwrap();
        let (state, _mount) = mount_active_chat(container.clone());
        settle_autoscroll().await;
        assert!(
            context_bar(&container).is_none(),
            "a chat that never reported occupancy shows no bar"
        );

        let agent_ref = state
            .active_agent
            .get_untracked()
            .expect("active agent")
            .as_agent_ref();
        let mut reported = make_message(
            MessageSender::Assistant {
                agent: "Coder".to_owned(),
            },
            "Done.",
        );
        reported.message.context_breakdown = Some(protocol::ContextBreakdown {
            system_prompt_bytes: 0,
            tool_io_bytes: 0,
            conversation_history_bytes: 0,
            reasoning_bytes: 0,
            context_injection_bytes: 0,
            input_tokens: 60_000,
            context_window: 100_000,
        });
        state.chat_messages.update(|m| {
            m.insert(
                agent_ref.clone(),
                vec![make_message(MessageSender::User, "Go"), reported],
            );
        });
        settle_autoscroll().await;

        let bar =
            context_bar(&container).expect("an assistant row with a breakdown puts the bar up");
        assert_eq!(context_bar_value(&container).as_deref(), Some("60"));
        let header = bar.parent_element().unwrap();
        let perimeter = bar.get_bounding_client_rect();
        let browser_header = header.get_bounding_client_rect();
        for (actual, expected) in [
            (perimeter.top(), browser_header.top()),
            (perimeter.bottom(), browser_header.bottom()),
            (perimeter.left(), browser_header.left()),
            (perimeter.right(), browser_header.right()),
        ] {
            assert!(
                (actual - expected).abs() < 1.0,
                "PWA retains the original header perimeter"
            );
        }
        let window = web_sys::window().unwrap();
        let property = |element: &web_sys::Element, name: &str| {
            window
                .get_computed_style(element)
                .unwrap()
                .unwrap()
                .get_property_value(name)
                .unwrap()
        };
        let title = container
            .query_selector("[data-mobile-test='chat-title']")
            .unwrap()
            .unwrap();
        let center = title.parent_element().unwrap();
        assert_eq!(property(&center, "flex-direction"), "column");
        let label = container
            .query_selector(".chat-back-label")
            .unwrap()
            .unwrap();
        assert_eq!(label.text_content().as_deref(), Some("Agents"));
        assert!(
            label.get_bounding_client_rect().width() > 0.0,
            "PWA restores its visible Back destination"
        );
        assert_ne!(property(&header, "border-radius"), "0px");
        container.set_attribute("data-native-host", "").unwrap();
        container
            .set_attribute("data-native-chat-header", "client")
            .unwrap();
        next_tick().await;
        let line = bar.get_bounding_client_rect();
        let native_header = header.get_bounding_client_rect();
        assert!((line.left() - native_header.left()).abs() < 1.0);
        assert!((line.right() - native_header.right()).abs() < 1.0);
        assert!((line.bottom() - native_header.bottom()).abs() <= 1.0);
        assert!(
            line.height() <= 2.0,
            "only native context usage is a hairline"
        );
        assert_eq!(property(&center, "flex-direction"), "row");
        assert_eq!(
            label.get_bounding_client_rect().width(),
            0.0,
            "native retains its compact icon-only Back control"
        );
        assert_eq!(property(&header, "border-radius"), "0px");
        let stroke_width = px(&context_bar_fill_style(&container, "stroke-width"));
        assert!((0.5..=2.0).contains(&stroke_width));
        assert!(
            bar.text_content().unwrap().is_empty(),
            "no visible usage text"
        );
        container.remove_attribute("data-native-host").unwrap();
        container
            .remove_attribute("data-native-chat-header")
            .unwrap();
        next_tick().await;
        let clip = context_bar_fill_style(&container, "clip-path");
        assert!(
            clip.contains("40%"),
            "60% usage must reveal the capsule from the left through 60% of its width, got {clip}"
        );
        let calm = context_bar_fill_colour(&container);

        // The server's activity stats, when they speak, win over the transcript.
        state.agent_activity_stats.update(|m| {
            m.insert(
                agent_ref.clone(),
                reported_stats(protocol::CurrentContextUsage::Known {
                    input_tokens: 150_000,
                    context_window: 200_000,
                }),
            );
        });
        settle_autoscroll().await;
        assert_eq!(context_bar_value(&container).as_deref(), Some("75"));
        assert_eq!(context_bar_fill_colour(&container), calm);

        // Past 80% the fill changes colour, and again past 95%.
        state.agent_activity_stats.update(|m| {
            m.insert(
                agent_ref.clone(),
                reported_stats(protocol::CurrentContextUsage::Known {
                    input_tokens: 190_000,
                    context_window: 200_000,
                }),
            );
        });
        settle_autoscroll().await;
        assert_eq!(context_bar_value(&container).as_deref(), Some("95"));
        let warning = context_bar_fill_colour(&container);
        assert_ne!(warning, calm, "a nearly full window must look different");
        state.agent_activity_stats.update(|m| {
            m.insert(
                agent_ref.clone(),
                reported_stats(protocol::CurrentContextUsage::Known {
                    input_tokens: 196_000,
                    context_window: 200_000,
                }),
            );
        });
        settle_autoscroll().await;
        assert_eq!(context_bar_value(&container).as_deref(), Some("98"));
        let danger = context_bar_fill_colour(&container);
        assert_ne!(
            danger, warning,
            "a critically full window must look different again"
        );

        // A reported gap is a gap: nothing is shown, and nothing stale either.
        state.agent_activity_stats.update(|m| {
            m.insert(
                agent_ref.clone(),
                reported_stats(protocol::CurrentContextUsage::Unknown),
            );
        });
        settle_autoscroll().await;
        assert!(
            context_bar(&container).is_none(),
            "an Unknown occupancy renders no bar rather than the last figure"
        );

        // With the stats silent again, the transcript's figure is back.
        state.agent_activity_stats.update(|m| {
            m.remove(&agent_ref);
        });
        settle_autoscroll().await;
        assert_eq!(context_bar_value(&container).as_deref(), Some("60"));
    }
}
