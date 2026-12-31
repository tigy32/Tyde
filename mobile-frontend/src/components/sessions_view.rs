use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::components::people::{PeopleFilterBar, owner_mark};
use crate::components::ui::{
    Button, ButtonSize, ButtonVariant, Card, EmptyState, Pill, PillTone, Spinner,
};
use crate::state::{AppState, LocalHostId};

/// Past-conversations browser. Filter-by-search (case-insensitive over
/// alias + backend kind) is the load-bearing affordance on mobile —
/// users scan visually but need typed search when the list grows.
#[component]
pub fn SessionsView() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let search: RwSignal<String> = RwSignal::new(String::new());

    let s_for_filter = state.clone();
    let filtered = Memo::new(move |_| {
        let active_host = s_for_filter.active_local_host_id.get();
        let query = search.get().to_lowercase();
        let query_trimmed = query.trim().to_owned();
        let mut sessions: Vec<_> = s_for_filter
            .sessions
            .get()
            .into_iter()
            .filter(|s| {
                active_host.as_ref().is_some_and(|h| s.local_host_id == *h)
                    && s_for_filter.with_profiles(&s.local_host_id, |profiles| {
                        profiles.shows_chat_of(s.summary.owner.as_ref())
                    })
            })
            .collect();
        if !query_trimmed.is_empty() {
            sessions.retain(|s| {
                let title = s
                    .summary
                    .alias
                    .as_deref()
                    .or(s.summary.user_alias.as_deref())
                    .unwrap_or("untitled")
                    .to_lowercase();
                let backend = format!("{:?}", s.summary.backend_kind).to_lowercase();
                title.contains(&query_trimmed) || backend.contains(&query_trimmed)
            });
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.summary.updated_at_ms));
        sessions
    });

    let on_search_input = move |ev: web_sys::Event| {
        use wasm_bindgen::JsCast;
        let target = ev.target().unwrap();
        let input: web_sys::HtmlInputElement = target.unchecked_into();
        search.set(input.value());
    };

    let state_for_count = state.clone();
    view! {
        <div class="view sessions-view" data-mobile-test="sessions-view">
            <div class="shell-header tws-header">
            <header class="view-header">
                <h1 class="view-title">"Sessions"</h1>
                {(!crate::native::is_native()).then(|| view! { <PeopleFilterBar /> })}
                {move || {
                    let filtered_count = filtered.get().len() as u32;
                    let count = if search.get().trim().is_empty() && state_for_count.shown_person_name().is_none() {
                        state_for_count
                            .active_session_list_state()
                            .map(|list| list.page.total_count)
                            .unwrap_or(filtered_count)
                    } else {
                        filtered_count
                    };
                    view! {
                        <Pill
                            label=format!("{count}")
                            tone=PillTone::Neutral
                            data_mobile_test="sessions-count-pill"
                        />
                    }
                }}
            </header>
            <div class="search-bar">
                <input
                    type="search"
                    placeholder="Search sessions"
                    autocapitalize="none"
                    autocomplete="off"
                    spellcheck="false"
                    aria-label="Search sessions"
                    data-mobile-test="sessions-search"
                    prop:value=move || search.get()
                    on:input=on_search_input
                />
                {crate::native::is_native().then(|| view! { <PeopleFilterBar /> })}
            </div>
            </div>
            <div class="view-body">
                <div class="shell-flow">
                {move || {
                    let sessions = filtered.get();
                    if sessions.is_empty() {
                        if search.get().trim().is_empty() {
                            // Older pages may still hold this person's chats.
                            if let Some(name) = state.shown_person_name() {
                                return view! {
                                    <div>
                                        <EmptyState title=format!("No sessions for {name}") data_mobile_test="sessions-person-empty" />
                                        {load_more_affordance(&state)}
                                    </div>
                                }.into_any();
                            }
                            if state
                                .active_session_list_state()
                                .is_some_and(|list| list.loading_more || list.page.total_count > 0)
                            {
                                return view! {
                                    <div class="view-loading" data-mobile-test="sessions-loading">
                                        <Spinner
                                            large=true
                                            aria_label="Loading sessions".to_string()
                                            data_mobile_test="sessions-loading-spinner"
                                        />
                                    </div>
                                }.into_any();
                            }
                            // Sessions arrive in the host snapshot; show a
                            // spinner while it's still in flight instead of the
                            // "No sessions yet" empty state, which would read as
                            // a loaded-but-empty host.
                            if state.host_snapshot_pending() {
                                return view! {
                                    <div class="view-loading" data-mobile-test="sessions-loading">
                                        <Spinner
                                            large=true
                                            aria_label="Loading sessions".to_string()
                                            data_mobile_test="sessions-loading-spinner"
                                        />
                                    </div>
                                }.into_any();
                            }
                            return view! {
                                <EmptyState
                                    title="No sessions yet"
                                    body="Resumed chats show up here so you can pick up where you left off."
                                    icon="\u{1F4DC}"
                                    data_mobile_test="sessions-empty"
                                />
                            }.into_any();
                        }
                        // Search only covers loaded sessions. If the current
                        // page has no matches but the server reports older
                        // pages exist, still surface the load-more affordance
                        // so the user isn't stranded on "No matches".
                        return view! {
                            <div>
                                <EmptyState
                                    title="No matches"
                                    body="No sessions match that search. Try a different name or backend."
                                    icon="\u{1F50D}"
                                    data_mobile_test="sessions-empty-search"
                                />
                                {load_more_affordance(&state)}
                            </div>
                        }.into_any();
                    }
                    view! {
                        <div class="session-list" data-mobile-test="sessions-list">
                            {sessions.into_iter().map(|session| {
                                let title = session
                                    .summary
                                    .alias
                                    .clone()
                                    .or_else(|| session.summary.user_alias.clone())
                                    .unwrap_or_else(|| "Untitled".to_string());
                                let backend = format!("{:?}", session.summary.backend_kind);
                                let modified = format_relative_time(session.summary.updated_at_ms);
                                let message_count = session.summary.message_count;
                                let session_id = session.summary.id.clone();
                                let host_id = session.local_host_id.clone();
                                // Compacted sessions surface a small ribbon plus the
                                // compaction summary preview (if present) so users can
                                // tell at a glance which branch this is and what got
                                // collapsed.
                                let compacted_from = session.summary.compacted_from_session_id.is_some();
                                let compacted_to = session.summary.compacted_to_session_id.is_some();
                                let compaction_preview = session
                                    .summary
                                    .compaction_summary_preview
                                    .clone();

                                let mark = owner_mark(&state, &host_id, session.summary.owner.as_ref());

                                let s_resume = state.clone();
                                let host_resume = host_id.clone();
                                let sid_resume = session_id.clone();
                                let on_resume = Callback::new(move |_: ()| {
                                    let state = s_resume.clone();
                                    let host = host_resume.clone();
                                    let sid = sid_resume.clone();
                                    spawn_local(async move {
                                        if let Err(e) = resume_session(&state, &host, sid).await {
                                            log::error!("failed to resume session: {e}");
                                            crate::app::report_shell_error(
                                                &state,
                                                protocol::MobileAccessErrorCode::TransportFailed,
                                                format!("Couldn’t resume the session. {e}"),
                                            );
                                        }
                                    });
                                });

                                let pending = state.native_chat_destination;
                                let (host_pending, sid_pending) = (host_id.clone(), session_id.clone());
                                let resuming = Memo::new(move |_| {
                                    pending.with(|target| target.as_ref().is_some_and(|target| {
                                        target.local_host_id == host_pending
                                            && target.resumed_session.as_ref() == Some(&sid_pending)
                                    }))
                                });

                                let s_delete = state.clone();
                                let host_delete = host_id.clone();
                                let sid_delete = session_id.clone();
                                let on_delete = Callback::new(move |_: ()| {
                                    let state = s_delete.clone();
                                    let host = host_delete.clone();
                                    let sid = sid_delete.clone();
                                    spawn_local(async move {
                                        if let Err(e) = delete_session(&state, &host, &sid).await {
                                            log::error!("failed to delete session: {e}");
                                        }
                                    });
                                });

                                view! {
                                    <Card
                                        data_mobile_test="session-row"
                                        dense=true
                                    >
                                        <div class="list-row list-row-flush list-row-flush-top">
                                            <div class="list-row-primary">
                                                <div class="list-row-title">{title}</div>
                                                <div class="list-row-subtitle">
                                                    <span>{backend}</span>
                                                    <span style="margin: 0 var(--space-1);">"\u{00B7}"</span>
                                                    <span>{format!("{message_count} msgs")}</span>
                                                </div>
                                            </div>
                                            <div class="list-row-meta">
                                                {mark}
                                                <span>{modified}</span>
                                            </div>
                                        </div>
                                        {if compacted_from || compacted_to {
                                            let (label, test) = if compacted_to {
                                                ("Compacted into a newer session", "session-compacted-to")
                                            } else {
                                                ("Compacted from an earlier session", "session-compacted-from")
                                            };
                                            view! {
                                                <div class="session-compaction-ribbon" data-mobile-test=test>
                                                    <span class="session-compaction-ribbon-icon" aria-hidden="true">"\u{2702}"</span>
                                                    <span>{label}</span>
                                                </div>
                                            }.into_any()
                                        } else {
                                            view! { <div></div> }.into_any()
                                        }}
                                        {compaction_preview.map(|preview| view! {
                                            <div class="session-compaction-summary" data-mobile-test="session-compaction-summary">
                                                {preview}
                                            </div>
                                        })}
                                        <div style="display: flex; gap: var(--space-2); margin-top: var(--space-3);">
                                            {move || view! {
                                                <Button
                                                    label=if resuming.get() { "Resuming…" } else { "Resume" }
                                                    variant=ButtonVariant::Primary
                                                    size=ButtonSize::Compact
                                                    data_mobile_test="session-resume"
                                                    disabled=resuming.get()
                                                    on_click=on_resume
                                                />
                                            }}
                                            <Button
                                                label="Delete"
                                                variant=ButtonVariant::Destructive
                                                size=ButtonSize::Compact
                                                data_mobile_test="session-delete"
                                                on_click=on_delete
                                            />
                                        </div>
                                    </Card>
                                }
                            }).collect::<Vec<_>>()}
                            {load_more_affordance(&state)}
                        </div>
                    }.into_any()
                }}
                </div>
            </div>
        </div>
    }
}

/// Renders the explicit "load more" affordance for the active host's session
/// page: a spinner while a load is in flight, a "Load older sessions" button
/// when the server reports `More` pages, and nothing otherwise. Shared by the
/// populated list and the no-search-match state so older pages stay reachable
/// even when the currently-loaded page has no matches. Signal reads happen at
/// call time inside the caller's reactive closure, so this stays a live
/// projection of state — it is not a snapshot.
fn load_more_affordance(state: &AppState) -> AnyView {
    let list_state = state.active_session_list_state();
    let loading_more = list_state.as_ref().is_some_and(|list| list.loading_more);
    let has_more = list_state.as_ref().is_some_and(|list| list.has_more());
    let state_for_more = state.clone();
    let on_load_more = Callback::new(move |_: ()| {
        if let Some(host) = state_for_more.active_local_host_id.get_untracked() {
            crate::dispatch::load_next_session_page(&state_for_more, &host);
        }
    });
    if loading_more {
        view! {
            <div class="view-loading-inline" data-mobile-test="sessions-loading-more">
                <Spinner
                    aria_label="Loading more sessions".to_string()
                    data_mobile_test="sessions-loading-more-spinner"
                />
                <span>"Loading more sessions…"</span>
            </div>
        }
        .into_any()
    } else if has_more {
        view! {
            <div class="sessions-load-more" data-mobile-test="sessions-load-more">
                <Button
                    label="Load older sessions"
                    variant=ButtonVariant::Secondary
                    size=ButtonSize::Compact
                    full_width=true
                    data_mobile_test="sessions-load-more-button"
                    on_click=on_load_more
                />
            </div>
        }
        .into_any()
    } else {
        view! { <div></div> }.into_any()
    }
}

fn format_relative_time(timestamp_ms: u64) -> String {
    let now = js_sys::Date::now() as u64;
    let diff_ms = now.saturating_sub(timestamp_ms);
    let minutes = diff_ms / 60_000;
    let hours = minutes / 60;
    let days = hours / 24;

    if minutes < 1 {
        "just now".to_string()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else if hours < 24 {
        format!("{hours}h ago")
    } else {
        format!("{days}d ago")
    }
}

async fn resume_session(
    state: &AppState,
    host_id: &LocalHostId,
    session_id: protocol::SessionId,
) -> Result<(), String> {
    let host_stream = state
        .host_stream_untracked(host_id)
        .ok_or("Reconnect to the host and try again.")?;

    let active_project = state.active_project.get_untracked();
    let payload = protocol::SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::Standard,
        name: None,
        custom_agent_id: None,
        parent_agent_id: None,
        project_id: active_project.map(|ap| ap.project_id),
        params: protocol::SpawnAgentParams::Resume {
            session_id,
            prompt: None,
        },
    };

    crate::actions::spawn_chat(
        state,
        host_id,
        host_stream,
        &payload,
        crate::actions::SpawnChatNavigation::Navigate,
        None,
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())
}

async fn delete_session(
    state: &AppState,
    host_id: &LocalHostId,
    session_id: &protocol::SessionId,
) -> Result<(), String> {
    let host_stream = state
        .host_stream_untracked(host_id)
        .ok_or("no host stream")?;

    crate::send::send_frame(
        host_id,
        host_stream,
        protocol::FrameKind::DeleteSession,
        &protocol::DeleteSessionPayload {
            session_id: session_id.clone(),
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| error.to_string())?;

    Ok(())
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{
        AppState, ConnectionStatus, LocalHostId, SessionInfo, SessionListLoadState,
    };
    use leptos::mount::mount_to;
    use protocol::{BackendKind, SessionId, SessionSummary};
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

    fn compacted_fixture(
        host: &LocalHostId,
        id: &str,
        alias: &str,
        compacted_to: Option<&str>,
        compacted_from: Option<&str>,
        preview: Option<&str>,
    ) -> SessionInfo {
        let mut s = fixture(host, id, alias);
        s.summary.compacted_to_session_id = compacted_to.map(|x| SessionId(x.to_owned()));
        s.summary.compacted_from_session_id = compacted_from.map(|x| SessionId(x.to_owned()));
        s.summary.compaction_summary_preview = preview.map(|p| p.to_owned());
        s
    }

    fn fixture(host: &LocalHostId, id: &str, alias: &str) -> SessionInfo {
        SessionInfo {
            local_host_id: host.clone(),
            summary: SessionSummary {
                owner: None,
                id: SessionId(id.to_owned()),
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                workspace_roots: Vec::new(),
                project_id: None,
                alias: Some(alias.to_owned()),
                user_alias: None,
                parent_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
                message_count: 0,
                token_count: None,
                resumable: true,
                compacted_from_session_id: None,
                compacted_to_session_id: None,
                compacted_at_ms: None,
                compaction_summary_preview: None,
            },
        }
    }

    /// Empty list (no sessions, no query) shows the "No sessions yet"
    /// state with its specific selector — distinct from the no-search-
    /// match state so callers can distinguish the two cases.
    #[wasm_bindgen_test]
    async fn sessions_empty_state_renders_when_no_sessions() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty']")
                .unwrap()
                .is_some()
        );
    }

    /// While the host snapshot (the source of the session list) is still in
    /// flight, the view shows a loading spinner rather than the "No sessions
    /// yet" empty state.
    #[wasm_bindgen_test]
    async fn sessions_loading_spinner_shows_before_host_snapshot() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state
                .connection_statuses
                .set(std::collections::HashMap::from([(
                    host_for_mount.clone(),
                    ConnectionStatus::Connected,
                )]));
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-loading']")
                .unwrap()
                .is_some(),
            "loading spinner must show while the host snapshot is in flight"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty']")
                .unwrap()
                .is_none(),
            "empty state must not show while the list is still loading"
        );
    }

    /// Typing a query filters the list and renders the search-empty
    /// state when nothing matches. Asserts on user-visible text content
    /// rather than querySelectorAll (web-sys NodeList feature isn't on).
    #[wasm_bindgen_test]
    async fn sessions_search_filters_list_and_shows_search_empty() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.sessions.set(vec![
                fixture(&host_for_mount, "s-1", "Code review"),
                fixture(&host_for_mount, "s-2", "Onboarding draft"),
            ]);
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;
        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("Code review") && text.contains("Onboarding draft"),
            "both rows must be visible initially: {text}"
        );

        // Type a query that matches one row.
        let input: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='sessions-search']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        crate::components::test_styles::ensure_styles_loaded();
        container.set_class_name("mobile-app tws-shell");
        let window = web_sys::window().unwrap();
        let style = |property: &str| {
            window
                .get_computed_style(&input)
                .unwrap()
                .unwrap()
                .get_property_value(property)
                .unwrap()
        };
        let browser_font = (style("font-family"), style("font-size"));
        let unfocused_rim = style("box-shadow");
        input.focus().unwrap();
        let animations = js_sys::Function::new_with_args(
            "element",
            "return Promise.all(element.getAnimations().map(animation => animation.finished))",
        )
        .call1(&wasm_bindgen::JsValue::NULL, &input)
        .unwrap();
        wasm_bindgen_futures::JsFuture::from(js_sys::Promise::from(animations))
            .await
            .unwrap();
        next_tick().await;
        let browser_outline = (style("outline-style"), style("outline-width"));
        let editing_rim = style("box-shadow");
        container.set_attribute("data-native-host", "").unwrap();
        next_tick().await;
        let native_outline = style("outline-style");
        let native_rim = style("box-shadow");
        let native_font = (style("font-family"), style("font-size"));
        container.remove_attribute("data-native-host").unwrap();
        next_tick().await;
        let restored_browser_outline = (style("outline-style"), style("outline-width"));
        container.remove_attribute("class").unwrap();
        assert_ne!(
            browser_outline.0, "none",
            "The browser baseline must expose its existing outline before the native-only correction"
        );
        assert_eq!(
            native_outline, "none",
            "Native search must not paint a second outline around its focus rim"
        );
        assert_ne!(
            editing_rim, unfocused_rim,
            "Search editing must retain a visible focus treatment"
        );
        assert_eq!(
            native_rim, editing_rim,
            "Native search must retain the existing single editing rim"
        );
        assert_eq!(
            native_font, browser_font,
            "Native search must keep the existing theme fonts and sizes"
        );
        assert_eq!(
            restored_browser_outline, browser_outline,
            "Native focus styling must not change browser/PWA focus"
        );
        input.set_value("code");
        let ev = web_sys::Event::new("input").unwrap();
        input.dispatch_event(&ev).unwrap();
        next_tick().await;
        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Code review"), "matching row must remain");
        assert!(
            !text.contains("Onboarding draft"),
            "non-matching row must filter out"
        );

        // Type a query that matches nothing.
        input.set_value("zzzz-no-match");
        let ev = web_sys::Event::new("input").unwrap();
        input.dispatch_event(&ev).unwrap();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty-search']")
                .unwrap()
                .is_some()
        );
    }

    #[wasm_bindgen_test]
    async fn sessions_count_uses_total_until_search_filters() {
        let host = LocalHostId("host-count".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.sessions.set(vec![
                fixture(&host_for_mount, "s-1", "Code review"),
                fixture(&host_for_mount, "s-2", "Onboarding draft"),
            ]);
            state.session_lists_by_host.update(|lists| {
                lists.insert(
                    host_for_mount.clone(),
                    SessionListLoadState::from_page(
                        protocol::SessionListPageInfo {
                            scope: protocol::SessionListScope::RootSessions,
                            cursor: protocol::SessionListCursor {
                                generation: protocol::SessionListGeneration(1),
                                offset: 0,
                            },
                            limit: Some(2),
                            total_count: 5,
                            status: protocol::SessionListPageStatus::More {
                                next_cursor: protocol::SessionListCursor {
                                    generation: protocol::SessionListGeneration(1),
                                    offset: 2,
                                },
                            },
                        },
                        2,
                    ),
                );
            });
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;

        let count = container
            .query_selector("[data-mobile-test='sessions-count-pill']")
            .unwrap()
            .expect("count pill");
        assert_eq!(
            count.text_content().unwrap_or_default(),
            "5",
            "without search the pill should show server total sessions"
        );

        let input: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='sessions-search']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("code");
        let ev = web_sys::Event::new("input").unwrap();
        input.dispatch_event(&ev).unwrap();
        next_tick().await;

        assert_eq!(
            count.text_content().unwrap_or_default(),
            "1",
            "active search should show filtered result count"
        );
    }

    /// Takes a plain `u32` deliberately: every page this builds advertises a
    /// continuation, and a continuation without a page limit is a state the
    /// protocol validator rejects. Widening the parameter would let a fixture
    /// express it.
    fn more_page(limit: u32, total: u32, next_offset: u32) -> protocol::SessionListPageInfo {
        protocol::SessionListPageInfo {
            scope: protocol::SessionListScope::RootSessions,
            cursor: protocol::SessionListCursor {
                generation: protocol::SessionListGeneration(1),
                offset: 0,
            },
            limit: Some(limit),
            total_count: total,
            status: protocol::SessionListPageStatus::More {
                next_cursor: protocol::SessionListCursor {
                    generation: protocol::SessionListGeneration(1),
                    offset: next_offset,
                },
            },
        }
    }

    /// When the server reports more pages available (`status == More`) and no
    /// load is in flight, the list surfaces an explicit "Load older sessions"
    /// affordance rather than auto-draining. Once a load is in flight
    /// (`loading_more`), that affordance is replaced by the loading spinner.
    #[wasm_bindgen_test]
    async fn sessions_load_more_affordance_toggles_with_load_state() {
        let host = LocalHostId("host-more".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let state_handle = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink = state_handle.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.sessions.set(vec![
                fixture(&host_for_mount, "s-1", "Code review"),
                fixture(&host_for_mount, "s-2", "Onboarding draft"),
            ]);
            state.session_lists_by_host.update(|lists| {
                lists.insert(
                    host_for_mount.clone(),
                    SessionListLoadState::from_page(more_page(2, 5, 2), 2),
                );
            });
            *sink.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;

        // More pages available, nothing loading -> explicit button, no spinner.
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_some(),
            "a 'Load older sessions' button must render when more pages exist"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-loading-more']")
                .unwrap()
                .is_none(),
            "no in-flight spinner before the user asks for more"
        );

        // Flip to an in-flight load -> spinner replaces the button.
        let state = state_handle.borrow().clone().unwrap();
        state.session_lists_by_host.update(|lists| {
            if let Some(list) = lists.get_mut(&host) {
                list.loading_more = true;
            }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-loading-more']")
                .unwrap()
                .is_some(),
            "in-flight load must show the loading spinner"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_none(),
            "the load-more button must hide while a load is in flight"
        );
    }

    /// Search only covers loaded sessions. When the current page has no
    /// matches for the active query but the server reports older pages
    /// (`status == More`), the no-match state must still offer "Load older
    /// sessions" so the user isn't stranded — and while that load is in
    /// flight the spinner replaces the button, same as the populated list.
    #[wasm_bindgen_test]
    async fn sessions_no_match_still_offers_load_more_when_more_pages_exist() {
        let host = LocalHostId("host-no-match-more".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let state_handle = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink = state_handle.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.sessions.set(vec![
                fixture(&host_for_mount, "s-1", "Code review"),
                fixture(&host_for_mount, "s-2", "Onboarding draft"),
            ]);
            state.session_lists_by_host.update(|lists| {
                lists.insert(
                    host_for_mount.clone(),
                    SessionListLoadState::from_page(more_page(2, 5, 2), 2),
                );
            });
            *sink.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;

        // Type a query that matches none of the loaded sessions.
        let input: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='sessions-search']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("zzzz-no-match");
        let ev = web_sys::Event::new("input").unwrap();
        input.dispatch_event(&ev).unwrap();
        next_tick().await;

        // No-match state is shown, but the load-more affordance rides along.
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty-search']")
                .unwrap()
                .is_some(),
            "no-match state must render for an unmatched query"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_some(),
            "no-match state must still offer 'Load older sessions' when more pages exist"
        );

        // While a load is in flight, the spinner replaces the button here too.
        let state = state_handle.borrow().clone().unwrap();
        state.session_lists_by_host.update(|lists| {
            if let Some(list) = lists.get_mut(&host) {
                list.loading_more = true;
            }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-loading-more']")
                .unwrap()
                .is_some(),
            "in-flight load must show the spinner in the no-match state"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_none(),
            "the load-more button must hide while a load is in flight in the no-match state"
        );
    }

    /// A no-match search on a `Complete` page has no older pages to fetch, so
    /// it must not offer a load-more affordance — that would falsely imply
    /// more sessions exist to search.
    #[wasm_bindgen_test]
    async fn sessions_no_match_has_no_load_more_on_complete_page() {
        let host = LocalHostId("host-no-match-complete".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state
                .sessions
                .set(vec![fixture(&host_for_mount, "s-1", "Code review")]);
            state.session_lists_by_host.update(|lists| {
                lists.insert(
                    host_for_mount.clone(),
                    SessionListLoadState::from_page(
                        protocol::SessionListPageInfo {
                            scope: protocol::SessionListScope::RootSessions,
                            cursor: protocol::SessionListCursor {
                                generation: protocol::SessionListGeneration(1),
                                offset: 0,
                            },
                            limit: Some(20),
                            total_count: 1,
                            status: protocol::SessionListPageStatus::Complete,
                        },
                        1,
                    ),
                );
            });
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;

        let input: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='sessions-search']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("zzzz-no-match");
        let ev = web_sys::Event::new("input").unwrap();
        input.dispatch_event(&ev).unwrap();
        next_tick().await;

        assert!(
            container
                .query_selector("[data-mobile-test='sessions-empty-search']")
                .unwrap()
                .is_some(),
            "no-match state must render for an unmatched query"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_none(),
            "a complete page must not offer load-more in the no-match state"
        );
    }

    /// A complete page (`status == Complete`) offers no "load more" affordance
    /// and shows no in-flight spinner — the list is fully rendered.
    #[wasm_bindgen_test]
    async fn sessions_complete_page_has_no_load_more_affordance() {
        let host = LocalHostId("host-complete".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state
                .sessions
                .set(vec![fixture(&host_for_mount, "s-1", "Code review")]);
            state.session_lists_by_host.update(|lists| {
                lists.insert(
                    host_for_mount.clone(),
                    SessionListLoadState::from_page(
                        protocol::SessionListPageInfo {
                            scope: protocol::SessionListScope::RootSessions,
                            cursor: protocol::SessionListCursor {
                                generation: protocol::SessionListGeneration(1),
                                offset: 0,
                            },
                            limit: Some(20),
                            total_count: 1,
                            status: protocol::SessionListPageStatus::Complete,
                        },
                        1,
                    ),
                );
            });
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-load-more-button']")
                .unwrap()
                .is_none(),
            "a complete page must not offer a load-more button"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='sessions-loading-more']")
                .unwrap()
                .is_none(),
            "a complete page must not show an in-flight spinner"
        );
    }

    /// Compacted sessions surface a ribbon so users can distinguish
    /// "this session was compacted into a newer one" (avoid resuming —
    /// you'll fork history) from "this session was compacted from an
    /// older one" (the canonical current head). Plus, when a summary
    /// preview is present, it should render so users can see what was
    /// rolled up.
    #[wasm_bindgen_test]
    async fn sessions_compaction_ribbon_and_summary_render() {
        let host = LocalHostId("host-1".to_owned());
        let host_for_mount = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.sessions.set(vec![
                compacted_fixture(
                    &host_for_mount,
                    "s-old",
                    "Old (compacted forward)",
                    Some("s-new"),
                    None,
                    Some("Summary of older context"),
                ),
                compacted_fixture(
                    &host_for_mount,
                    "s-new",
                    "Continuation",
                    None,
                    Some("s-old"),
                    None,
                ),
            ]);
            provide_context(state);
            view! { <SessionsView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='session-compacted-to']")
                .unwrap()
                .is_some(),
            "compacted-forward session must surface its ribbon"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='session-compacted-from']")
                .unwrap()
                .is_some(),
            "continuation session must surface its 'compacted from' ribbon"
        );
        let summary = container
            .query_selector("[data-mobile-test='session-compaction-summary']")
            .unwrap()
            .expect("compaction summary preview must render when present");
        assert!(
            summary
                .text_content()
                .unwrap_or_default()
                .contains("Summary of older context"),
            "summary preview text must render"
        );
    }
}
