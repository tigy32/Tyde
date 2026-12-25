use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use protocol::{
    BackendKind, DeleteSessionPayload, FrameKind, ListSessionsPayload, SessionListPageStatus,
    StreamPath,
};

use crate::actions::resume_session;
use crate::components::card_menu::{CardContextMenu, CardMenuPosition, open_card_menu};
use crate::components::people::{AssignTarget, ChatOwnerMark, PeopleFilterBar};
use crate::send::send_frame;
use std::collections::HashSet;

use crate::state::{
    ActiveProjectRef, AppState, ConnectionStatus, SessionInfo, SessionsPanelFilters,
};

fn backend_class(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Tycode => "backend-badge tycode",
        BackendKind::Kiro => "backend-badge kiro",
        BackendKind::Claude => "backend-badge claude",
        BackendKind::Codex => "backend-badge codex",
        BackendKind::Antigravity => "backend-badge antigravity",
        BackendKind::Hermes => "backend-badge hermes",
        BackendKind::Grok => "backend-badge grok",
        BackendKind::Bob => "backend-badge bob",
        BackendKind::Opencode => "backend-badge opencode",
        BackendKind::Muse => "backend-badge muse",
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

/// `pub(crate)` so DOM tests can assert on the exact rendered date rather than
/// reimplementing the formatting and drifting from it.
pub(crate) fn format_date(ms: u64) -> String {
    let date = js_sys::Date::new_0();
    date.set_time(ms as f64);
    let month = date.get_month() + 1;
    let day = date.get_date();
    let year = date.get_full_year();
    let hours = date.get_hours();
    let mins = date.get_minutes();
    format!("{year}-{month:02}-{day:02} {hours:02}:{mins:02}")
}

fn session_title(s: &SessionInfo) -> String {
    if let Some(ref ua) = s.summary.user_alias
        && !ua.is_empty()
    {
        return ua.clone();
    }
    if let Some(ref a) = s.summary.alias
        && !a.is_empty()
    {
        return a.clone();
    }
    let id_str = s.summary.id.0.clone();
    id_str.chars().take(50).collect()
}

/// Pure predicate used by the Sessions/History panel filter memo. Extracted
/// so the filter behavior can be unit-tested without a Leptos runtime.
pub fn session_passes_filters(
    session: &SessionInfo,
    filters: &SessionsPanelFilters,
    active_project: Option<&ActiveProjectRef>,
    lowercase_query: &str,
) -> bool {
    if !filters.show_child_sessions && session.summary.parent_id.is_some() {
        return false;
    }
    if !filters.show_other_projects {
        let matches = match active_project {
            None => session.summary.project_id.is_none(),
            Some(ap) => {
                session.host_id == ap.host_id
                    && session.summary.project_id.as_ref() == Some(&ap.project_id)
            }
        };
        if !matches {
            return false;
        }
    }
    if !lowercase_query.is_empty() {
        let title = session_title(session).to_lowercase();
        let workspace_match = session
            .summary
            .workspace_roots
            .iter()
            .any(|w| w.to_lowercase().contains(lowercase_query));
        let backend_match = backend_label(session.summary.backend_kind)
            .to_lowercase()
            .contains(lowercase_query);
        if !title.contains(lowercase_query) && !workspace_match && !backend_match {
            return false;
        }
    }
    true
}

const HISTORY_PAGE_SIZE: usize = 128;

#[component]
pub fn SessionsPanel() -> impl IntoView {
    let state = expect_context::<AppState>();
    let search = RwSignal::new(String::new());

    let filters_state = state.clone();
    let current_filters = Memo::new(move |_| filters_state.sessions_panel_filters.get());

    let update_filters = {
        let state = state.clone();
        move |mutate: Box<dyn FnOnce(&mut SessionsPanelFilters)>| {
            state
                .sessions_panel_filters
                .update(|filters| mutate(filters));
        }
    };

    let filter_state = state.clone();
    let filtered_sessions = Memo::new(move |_| {
        let active_project = filter_state.active_project.get();
        let query = search.get().to_lowercase();
        let filters = current_filters.get();

        filter_state.sessions.with(|sessions| {
            sessions
                .iter()
                .filter(|s| {
                    filter_state.with_profiles(&s.host_id, |profiles| {
                        profiles.shows_chat_of(s.summary.owner.as_ref())
                    }) && session_passes_filters(s, &filters, active_project.as_ref(), &query)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    let session_keys = Memo::new(move |_| {
        filtered_sessions.with(|sessions| {
            sessions
                .iter()
                .map(|session| (session.host_id.clone(), session.summary.id.clone()))
                .collect::<Vec<_>>()
        })
    });
    let session_positions = Memo::new(move |_| {
        session_keys.with(|keys| {
            keys.iter()
                .cloned()
                .enumerate()
                .map(|(index, key)| (key, index))
                .collect::<std::collections::HashMap<_, _>>()
        })
    });
    let sessions_empty = Memo::new(move |_| session_keys.with(Vec::is_empty));
    let requested_page = RwSignal::new(0usize);
    Effect::new(move |_| {
        search.track();
        current_filters.track();
        state.active_project.track();
        requested_page.set(0);
    });
    let last_page = Memo::new(move |_| {
        session_keys.with(|keys| keys.len().saturating_sub(1) / HISTORY_PAGE_SIZE)
    });
    Effect::new(move |_| {
        let last = last_page.get();
        if requested_page.get_untracked() > last {
            requested_page.set(last);
        }
    });
    let page = Memo::new(move |_| requested_page.get().min(last_page.get()));
    let content = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        page.track();
        if let Some(content) = content.get() {
            content.set_scroll_top(0);
        }
    });
    let visible_keys = Memo::new(move |_| {
        let start = page.get() * HISTORY_PAGE_SIZE;
        session_keys.with(|keys| {
            let _diagnostic = crate::perf::UiSpan::new(
                crate::perf::UiOperation::HistoryPageProjection,
                0,
                keys.len(),
            );
            keys.iter()
                .skip(start)
                .take(HISTORY_PAGE_SIZE)
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    let on_search = move |ev: leptos::ev::Event| {
        let val = event_target_value(&ev);
        search.set(val);
    };

    let toggle_children = move |_| {
        update_filters(Box::new(|f: &mut SessionsPanelFilters| {
            f.show_child_sessions = !f.show_child_sessions;
        }));
    };

    let toggle_other_projects = move |_| {
        update_filters(Box::new(|f: &mut SessionsPanelFilters| {
            f.show_other_projects = !f.show_other_projects;
        }));
    };

    // Hosts the panel is responsible for: those whose rows are rendered, plus
    // those with pages still unfetched. A host in the second group has no cards
    // on screen yet its history is part of this view, so leaving it out is what
    // made later pages unreachable.
    let rendered_hosts = {
        let state = state.clone();
        Memo::new(move |_| {
            let active_project = state.active_project.get();
            let filters = current_filters.get();

            // Scope first. A project-scoped view can only ever show sessions on
            // that project's host, so that host *is* the responsible set —
            // whatever other hosts happen to have unfetched pages. Deriving the
            // set from page state first let an unrelated host displace the
            // project the user is looking at whenever no local row matched.
            if !filters.show_other_projects
                && let Some(project) = active_project.as_ref()
            {
                return vec![project.host_id.clone()];
            }

            // Unscoped (Home, or "show all projects"): every host that holds
            // rows or still has history to fetch. Derived from the held rows
            // rather than the filtered ones, so a search matching nothing does
            // not silently drop a host from its own view.
            let mut hosts: Vec<String> = state
                .sessions
                .with(|sessions| sessions.iter().map(|s| s.host_id.clone()).collect());
            state.session_list_pages.with(|pages| {
                for ((host_id, _), page) in pages.iter() {
                    if matches!(page.status, SessionListPageStatus::More { .. }) {
                        hosts.push(host_id.clone());
                    }
                }
            });
            if hosts.is_empty()
                && let Some(host_id) = active_project
                    .map(|project| project.host_id)
                    .or_else(|| state.selected_host_id.get())
            {
                hosts.push(host_id);
            }
            hosts.sort();
            hosts.dedup();
            hosts
        })
    };

    // The hosts this panel is responsible for, each paired with the connection
    // it is currently reachable on.
    //
    // Pairing with the live `StreamPath` — rather than tracking host IDs alone
    // — is what makes the request effect below correct on the real startup
    // order. `app.rs` awaits `refresh_configured_hosts`, which publishes
    // `selected_host_id`, and only *afterwards* loops into `connect_one_host`,
    // which inserts the stream. A host-ID-only dependency therefore settles
    // while the host is still unreachable, and — `rendered_hosts` being a memo
    // whose value does not change when the stream appears — is never woken
    // again. Reading `host_streams` here makes connecting a host an observable
    // event, and makes reconnecting one a *different* observable event.
    let connected_hosts = {
        let state = state.clone();
        Memo::new(move |_| {
            let hosts = rendered_hosts.get();
            state.host_streams.with(|streams| {
                hosts
                    .into_iter()
                    .filter_map(|host_id| {
                        streams
                            .get(&host_id)
                            .map(|stream| (host_id, stream.clone()))
                    })
                    .collect::<Vec<(String, StreamPath)>>()
            })
        })
    };

    // Ask every host this panel is showing for its authoritative first page.
    //
    // Sending only to `selected_host_id` refreshed whichever host Settings
    // happened to have selected, which in project A with host B selected
    // updated B while the user watched A — and made History look stale or
    // current depending on an unrelated choice.
    //
    // Everything the send needs is resolved *before* spawning: reading a signal
    // after an await means reading it after the panel may have unmounted, and a
    // disposed signal panics rather than returning `None`.
    fn request_authoritative_pages(
        state: &AppState,
        targets: &[(String, StreamPath)],
        force: bool,
        requested: RwSignal<HashSet<(String, StreamPath)>>,
    ) {
        let requests: Vec<(String, StreamPath, ListSessionsPayload)> = targets
            .iter()
            .filter_map(|(host_id, host_stream)| {
                // Automatic requests take one slot per host, so a burst of
                // reasons to refresh cannot become a burst of requests. An
                // explicit Refresh always sends: a user who presses it and gets
                // nothing has been silently ignored.
                let claimed = state
                    .session_list_refresh_in_flight
                    .try_update(|hosts| hosts.insert(host_id.clone()))
                    .unwrap_or(false);
                if !claimed && !force {
                    return None;
                }
                // Ask for the scope/limit this host's view is actually using.
                // The limit is echoed exactly as the server stated it — an
                // unbounded page re-asks for an unbounded one. Wrapping it in
                // `Some` used to turn the server's own session count into an
                // explicit request the same server then refused.
                let payload = state.session_list_pages.with_untracked(|pages| {
                    pages
                        .iter()
                        .find(|((page_host, _), _)| page_host == host_id)
                        .map(|((_, _), page)| ListSessionsPayload {
                            scope: Some(page.scope),
                            cursor: None,
                            limit: page.limit,
                        })
                        .unwrap_or_default()
                });
                Some((host_id.clone(), host_stream.clone(), payload))
            })
            .collect();
        for (host_id, host_stream, payload) in requests {
            let refresh_flag = state.session_list_refresh_in_flight;
            // Claim the connection now that a frame is genuinely going out.
            // Claiming earlier — while merely *considering* a host — burned the
            // one-shot on hosts that were then never asked at all.
            let claim = (host_id.clone(), host_stream.clone());
            let _ = requested.try_update(|seen| {
                seen.insert(claim);
            });
            spawn_local(async move {
                if let Err(e) =
                    send_frame(&host_id, host_stream, FrameKind::ListSessions, &payload).await
                {
                    log::error!(
                        "failed to send ListSessions to {host_id}: {e}; waiting for reconnect"
                    );
                    // Release the *host-level* gate so teardown and an explicit
                    // Refresh are not wedged behind a request that will never
                    // be answered.
                    //
                    // The connection claim deliberately stays. A failed send
                    // here means this stream is already dead — `router.rs`
                    // `send_line` fails only when the host is absent from the
                    // registry or its writer task has exited, and there is no
                    // backpressure path on its unbounded channel. `send.rs`
                    // has by then consumed a sequence number the server never
                    // saw, so any later frame on this stream trips the server's
                    // `SeqValidator`. Worse, the router routes by `host_id`: a
                    // frame carrying the dead `StreamPath` could land on a
                    // replacement transport and tear down the very connection
                    // that would have recovered. Making the tuple eligible
                    // again buys nothing and risks that. The recovery is the
                    // disconnect this failure implies, which drops the stream
                    // and reconnects with a new `StreamPath` — a new target,
                    // which gets its own single request.
                    let _ = refresh_flag.try_update(|hosts| {
                        hosts.remove(&host_id);
                    });
                }
            });
        }
    }

    // History must not show whatever the bootstrap happened to leave behind.
    // Bootstrap counts are a snapshot from connect time, and the live run
    // showed a session sitting at `0 responses` after four completed turns
    // because nothing on this path ever asked for anything newer. This request
    // is also what establishes the server-side session-summary subscription,
    // so subsequent turn updates arrive without a manual Refresh.
    //
    // Not gated on the panel being visible, and deliberately so: `RightDock`
    // mounts every panel permanently and hides them with `display: none`, and
    // the subscription this request establishes has to exist *before* the
    // turns whose counts it carries. Waiting for the user to look at History
    // would drop every update sent before they did.
    //
    // Requested once per host connection, whatever the outcome. The one-shot is
    // keyed by `(host_id, StreamPath)` so that a reconnect — a genuinely new
    // server-side stream with no subscription on it — is asked in its own
    // right, while neither the page this request produces nor a failed send is
    // a reason to ask the same connection twice. The next automatic request
    // happens when the connection identity changes; see the failure branch
    // above for why the transport cannot answer a second attempt on a dead one.
    let requested_connections: RwSignal<HashSet<(String, StreamPath)>> =
        RwSignal::new(HashSet::new());
    let state_for_request = state.clone();
    Effect::new(move |_| {
        let targets = connected_hosts.get();
        // Untracked: the claims recorded by the dispatch below must not be a
        // dependency of the effect that records them, or the panel would
        // request itself in a loop.
        let fresh: Vec<(String, StreamPath)> = requested_connections
            .try_with_untracked(|requested| {
                targets
                    .into_iter()
                    .filter(|target| !requested.contains(target))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if fresh.is_empty() {
            return;
        }
        request_authoritative_pages(&state_for_request, &fresh, false, requested_connections);
    });

    let state_for_refresh = state.clone();
    let on_refresh = move |_| {
        // Explicit Refresh consults no claim: a user who presses it and gets
        // nothing has been silently ignored.
        request_authoritative_pages(
            &state_for_refresh,
            &connected_hosts.get_untracked(),
            true,
            requested_connections,
        );
    };

    view! {
        <div class="panel sessions-panel">
            <crate::notices::InlineNotices scopes=Signal::derive(move || state.configured_hosts.get().into_iter()
                .map(|host| crate::notices::NoticeScope::Sessions(host.id)).collect::<Vec<_>>()) />
            <div class="panel-search">
                <input
                    type="text"
                    class="panel-search-input"
                    placeholder="Filter sessions..."
                    prop:value=search
                    on:input=on_search
                    spellcheck="false"
                    {..leptos::attr::custom::custom_attribute("autocorrect", "off")}
                    autocapitalize="none"
                    autocomplete="off"
                />
            </div>
            <div class="panel-filters">
                <button
                    class=move || if current_filters.get().show_child_sessions { "filter-toggle active" } else { "filter-toggle" }
                    on:click=toggle_children
                >
                    "Show sub-agents"
                </button>
                <button
                    class=move || if current_filters.get().show_other_projects { "filter-toggle active" } else { "filter-toggle" }
                    on:click=toggle_other_projects
                >
                    "Show all projects"
                </button>
                <button
                    class="filter-toggle refresh-btn"
                    data-test="sessions-refresh"
                    on:click=on_refresh
                >
                    "Refresh"
                </button>
                <For each=move || rendered_hosts.get() key=|host_id| host_id.clone() let:host_id>
                    <PeopleFilterBar host_id=host_id />
                </For>
            </div>
            <div class="panel-content" node_ref=content>
                {move || {
                    if sessions_empty.get() {
                        let by_person = rendered_hosts.with(|hosts| {
                            hosts.iter().any(|host_id| {
                                state.with_profiles(host_id, |profiles| profiles.shown_person().is_some())
                            })
                        });
                        let msg = if search.get().is_empty() && !by_person {
                            "No saved sessions"
                        } else {
                            "No matching sessions"
                        };
                        // Still offer the continuation: a filter that matches
                        // nothing on the pages fetched so far says nothing
                        // about the pages that have not been.
                        view! {
                            <div class="panel-empty">{msg}</div>
                            {load_more_buttons(state.clone(), rendered_hosts)}
                        }.into_any()
                    } else {
                        let row_state = state.clone();
                        view! {
                            <div class="session-card-list">
                                <For
                                    each=move || visible_keys.get()
                                    key=|key| key.clone()
                                    children=move |key| {
                                        let lookup = key.clone();
                                        let session = Memo::new(move |_| {
                                            session_positions.with(|positions| positions.get(&lookup).copied())
                                                .map(|index| filtered_sessions.with(|sessions| sessions[index].clone()))
                                        });
                                        session_card(row_state.clone(), key, session)
                                    }
                                />
                                <Show when=move || { last_page.get() > 0 }>
                                    <nav class="session-pages" aria-label="Saved sessions pages">
                                        <button
                                            class="session-load-more"
                                            aria-label="Previous saved sessions"
                                            disabled=move || page.get() == 0
                                            on:click=move |_| requested_page.set(page.get_untracked().saturating_sub(1))
                                        >"Previous"</button>
                                        <button
                                            class="session-load-more"
                                            aria-label="Next saved sessions"
                                            disabled=move || page.get() == last_page.get()
                                            on:click=move |_| requested_page.set((page.get_untracked() + 1).min(last_page.get_untracked()))
                                        >"Next"</button>
                                    </nav>
                                </Show>
                                {load_more_buttons(state.clone(), rendered_hosts)}
                            </div>
                        }.into_any()
                    }
                }}
            </div>
        </div>
    }
}

/// One "Load more" per rendered host that still has unfetched history.
///
/// Previously this picked a single host, so in a multi-host view — Home, or
/// "show all projects" — every other host's later pages were unreachable no
/// matter how much history existed. Each control carries the exact stored
/// cursor, scope and limit for its own host, which is also what the reducer
/// requires before it will append rather than ignore the response.
fn load_more_buttons(state: AppState, hosts: Memo<Vec<String>>) -> impl IntoView {
    let pages_state = state.clone();
    let continuations = Memo::new(move |_| {
        let hosts = hosts.get();
        pages_state.session_list_pages.with(|pages| {
            hosts
                .iter()
                .filter_map(|host_id| {
                    pages
                        .iter()
                        .find(|((page_host, _), _)| page_host == host_id)
                        .and_then(|((_, _), page)| match page.status {
                            SessionListPageStatus::More { next_cursor } => {
                                Some((host_id.clone(), page.scope, next_cursor, page.limit))
                            }
                            SessionListPageStatus::Complete => None,
                        })
                })
                .collect::<Vec<_>>()
        })
    });

    move || {
        let entries = continuations.get();
        // Only name the host when there is more than one control to tell apart.
        let label_hosts = entries.len() > 1;
        let host_labels = state.configured_hosts.get();
        entries
            .into_iter()
            .map(|(host_id, scope, cursor, limit)| {
                let label = if label_hosts {
                    let name = host_labels
                        .iter()
                        .find(|host| host.id == host_id)
                        .map(|host| host.label.clone())
                        .unwrap_or_else(|| host_id.clone());
                    format!("Load more from {name}")
                } else {
                    "Load more".to_owned()
                };
                let state = state.clone();
                let click_host = host_id.clone();
                let on_click = move |_| {
                    let host_id = click_host.clone();
                    // Resolved before the spawn: after an await the panel may be
                    // gone, and reading a disposed signal panics.
                    let Some(host_stream) = state.host_stream_untracked(&host_id) else {
                        return;
                    };
                    spawn_local(async move {
                        if let Err(error) = send_frame(
                            &host_id,
                            host_stream,
                            FrameKind::ListSessions,
                            &ListSessionsPayload {
                                scope: Some(scope),
                                cursor: Some(cursor),
                                limit,
                            },
                        )
                        .await
                        {
                            log::error!("failed to request more sessions: {error}");
                        }
                    });
                };
                view! {
                    <button
                        type="button"
                        class="session-load-more"
                        data-test="session-load-more"
                        data-host=host_id.clone()
                        on:click=on_click
                    >
                        {label}
                    </button>
                }
            })
            .collect_view()
    }
}

/// Singular/plural label for the per-session response counter.
///
/// "Responses", not "completed turns": the store increments on every
/// `StreamEnd`, and cancelled and protocol-failed streams emit one too. Calling
/// those completed would present an abandoned partial answer as a finished one.
fn format_turn_count(turns: u32) -> String {
    if turns == 1 {
        "1 response".to_owned()
    } else {
        format!("{turns} responses")
    }
}

fn session_card(
    state: AppState,
    key: (String, protocol::SessionId),
    session: Memo<Option<SessionInfo>>,
) -> impl IntoView {
    let _diagnostic = crate::perf::UiSpan::new(crate::perf::UiOperation::HistoryCardBuild, 0, 1);
    #[cfg(all(test, target_arch = "wasm32"))]
    wasm_tests::observe_card_owner(&key);
    let (session_host_id, session_id) = key;
    let full_id = session_id.0.clone();
    // None is the keyed row's removal tick, not a second source of summary data.
    let title = Memo::new(move |_| session.with(|session| session.as_ref().map(session_title)));
    let backend = Memo::new(move |_| {
        session.with(|session| session.as_ref().map(|session| session.summary.backend_kind))
    });
    let last_active = Memo::new(move |_| {
        session.with(|session| {
            session
                .as_ref()
                .map(|session| format_date(session.summary.updated_at_ms))
        })
    });
    let workspace = Memo::new(move |_| {
        session
            .with(|session| {
                session
                    .as_ref()
                    .map(|session| session.summary.workspace_roots.join(" · "))
            })
            .filter(|workspace| !workspace.is_empty())
    });
    let turn_count = Memo::new(move |_| {
        session.with(|session| {
            session
                .as_ref()
                .map(|session| session.summary.message_count)
        })
    });
    let resumable = Memo::new(move |_| {
        session.with(|session| {
            session
                .as_ref()
                .is_some_and(|session| session.summary.resumable)
        })
    });
    let session_project_id = Memo::new(move |_| {
        session.with(|session| {
            session
                .as_ref()
                .and_then(|session| session.summary.project_id.clone())
        })
    });

    // Per-row connection status keyed on this session's host, not the selected host.
    let host_id_for_connected = session_host_id.clone();
    let state_for_connected = state.clone();
    let is_connected = Memo::new(move |_| {
        state_for_connected
            .connection_statuses
            .get()
            .get(&host_id_for_connected)
            .is_some_and(|s| matches!(s, ConnectionStatus::Connected))
    });

    let project_host = session_host_id.clone();
    let name = state.projects.name(move || {
        session_project_id.get().map(|project_id| ActiveProjectRef {
            host_id: project_host.clone(),
            project_id,
        })
    });
    let project_name = Memo::new(move |_| {
        let _diagnostic =
            crate::perf::UiSpan::new(crate::perf::UiOperation::HistoryProjectName, 0, 1);
        #[cfg(all(test, target_arch = "wasm32"))]
        wasm_tests::observe_project_name_read();
        name.get()
    });

    // Clone before closures move session_id, session_host_id, and state.
    let delete_host_id = session_host_id.clone();
    let delete_session_id = session_id.clone();
    let state_for_delete = state.clone();
    // One delete action, shared by the expanded panel and the right-click menu.
    let do_delete = move || {
        let state = state_for_delete.clone();
        let host_id = delete_host_id.clone();
        let sid = delete_session_id.clone();
        spawn_local(async move {
            if let Some(host_stream) = state.host_stream_untracked(&host_id)
                && let Err(e) = send_frame(
                    &host_id,
                    host_stream,
                    FrameKind::DeleteSession,
                    &DeleteSessionPayload { session_id: sid },
                )
                .await
            {
                log::error!("failed to send DeleteSession: {e}");
            }
        });
    };

    // Shared resume action used by both click and keydown handlers.
    let resume_state = state.clone();
    let resume_sid = session_id.clone();
    let resume_host = session_host_id.clone();
    let do_resume = std::sync::Arc::new(move || {
        let Some(session) = session.get_untracked() else {
            return;
        };
        if !session.summary.resumable {
            return;
        }
        resume_session(
            &resume_state,
            resume_host.clone(),
            session.summary.backend_kind,
            resume_sid.clone(),
            session.summary.project_id,
        );
    });

    let do_resume2 = do_resume.clone();
    let menu_resume = do_resume.clone();
    let on_click = move |_: web_sys::MouseEvent| {
        if !is_connected.get() || !resumable.get() {
            return;
        }
        do_resume();
    };

    let on_keydown_card = move |ev: web_sys::KeyboardEvent| {
        if matches!(ev.key().as_str(), "Enter" | " ") {
            ev.prevent_default();
            if !is_connected.get() || !resumable.get() {
                return;
            }
            do_resume2();
        }
    };

    let owner = Memo::new(move |_| {
        session.with(|session| {
            session
                .as_ref()
                .and_then(|session| session.summary.owner.clone())
        })
    });
    let has_people = {
        let state = state.clone();
        let host_id = session_host_id.clone();
        Memo::new(move |_| state.with_profiles(&host_id, |profiles| !profiles.people().is_empty()))
    };
    let assigning = state.assigning_owner;
    let assign_host = session_host_id.clone();
    let on_assign = Callback::new(move |()| {
        assigning.set(Some(AssignTarget::Chat {
            host_id: assign_host.clone(),
            chat: protocol::ChatRef::Session {
                session_id: session_id.clone(),
            },
            owner: owner.get_untracked(),
        }));
    });

    let card_anchor = NodeRef::<leptos::html::Div>::new();
    // Same shape as an agent row: one line, with details and actions behind the
    // chevron and behind right-click. Nothing opens on hover.
    let expanded = RwSignal::new(false);
    let card_menu: CardMenuPosition = RwSignal::new(None);
    let menu_delete = do_delete.clone();
    let show_backend_labels = state.sidebar_backend_labels;
    let details_title = title;
    let disabled_class = move || {
        if !is_connected.get() || !resumable.get() {
            "session-card disabled"
        } else {
            "session-card"
        }
    };

    view! {
        <div
            class=disabled_class
            node_ref=card_anchor
            data-sidebar-backend=move || backend.get().map(backend_label)
            data-expanded=move || expanded.get().to_string()
            tabindex="0"
            role="button"
            on:click=on_click
            on:contextmenu=move |ev: web_sys::MouseEvent| open_card_menu(card_menu, &ev)
            on:keydown=move |ev: web_sys::KeyboardEvent| {
                if ev.key() == "Escape" {
                    expanded.set(false);
                    ev.stop_propagation();
                } else {
                    on_keydown_card(ev);
                }
            }
        >
            <div class="session-card-top">
                <button
                    type="button"
                    class="sidebar-card-expand"
                    aria-expanded=move || expanded.get().to_string()
                    title=move || if expanded.get() { "Hide details" } else { "Show details and actions" }
                    aria-label=move || if expanded.get() {
                        "Hide conversation details"
                    } else {
                        "Show conversation details"
                    }
                    on:click=move |ev: web_sys::MouseEvent| {
                        ev.stop_propagation();
                        expanded.update(|open| *open = !*open);
                    }
                    on:keydown=|ev: web_sys::KeyboardEvent| ev.stop_propagation()
                >
                    {move || if expanded.get() { "\u{25BE}" } else { "\u{25B8}" }}
                </button>
                <span class="session-card-status" aria-label="Saved conversation">"◷"</span>
                <span class="session-card-title">{move || title.get()}</span>
                <Show when=move || show_backend_labels.get()>
                    <span class=move || backend.get().map(|backend| format!("{} sidebar-backend-label", backend_class(backend)))>{move || backend.get().map(backend_label)}</span>
                </Show>
                <ChatOwnerMark host_id=session_host_id.clone() owner />
            </div>
            <div class="sidebar-card-details"
                on:click=|ev: web_sys::MouseEvent| ev.stop_propagation()
                on:keydown=|ev: web_sys::KeyboardEvent| { if ev.key() != "Escape" { ev.stop_propagation(); } }
            >
                <strong>{move || details_title.get()}</strong>
                <div>{move || backend.get().map(backend_label)}</div>
            <div class="session-card-meta">
                <span class="session-card-date" title="Last active">{move || last_active.get()}</span>
                {move || project_name.get().map(|n| view! {
                    <span class="session-card-project">{n}</span>
                })}
                {move || workspace.get().map(|workspace| view! {
                    <span class="session-card-workspace">{workspace}</span>
                })}
                <span
                    class="session-card-msgs"
                    title="Assistant responses persisted for this session, including \
                           any that were cancelled or failed part-way"
                >{move || turn_count.get().map(format_turn_count)}</span>
            </div>
            <div class="session-card-id">{full_id}</div>
                <div>
                    {move || {
                        if !is_connected.get() {
                            return None;
                        }
                        // Fresh each time so the move closure doesn't exhaust
                        // its captured handle across invocations.
                        let delete = do_delete.clone();
                        let on_delete = move |ev: web_sys::MouseEvent| {
                            ev.stop_propagation();
                            delete();
                        };
                        Some(view! {
                            <button type="button" class="filter-toggle" on:click=on_delete>
                                "Delete"
                            </button>
                        })
                    }}

                </div>
            </div>
            <CardContextMenu menu=card_menu label="Conversation actions" anchor=card_anchor>
                {
                    let resume = menu_resume.clone();
                    move || {
                        let resume = resume.clone();
                        (is_connected.get() && resumable.get()).then(|| view! {
                            <button
                                type="button"
                                class="context-menu-item"
                                role="menuitem"
                                on:click=move |ev: web_sys::MouseEvent| {
                                    ev.stop_propagation();
                                    card_menu.set(None);
                                    resume();
                                }
                            >
                                "Resume conversation"
                            </button>
                        })
                    }
                }
                <Show when=move || is_connected.get() && has_people.get()>
                    <button type="button" class="context-menu-item" role="menuitem"
                        on:click=move |ev: web_sys::MouseEvent| {
                            ev.stop_propagation();
                            card_menu.set(None);
                            on_assign.run(());
                        }>"Assign…"</button>
                </Show>
                {
                    let delete = menu_delete.clone();
                    move || {
                        let delete = delete.clone();
                        is_connected.get().then(|| view! {
                            <button
                                type="button"
                                class="context-menu-item"
                                role="menuitem"
                                on:click=move |ev: web_sys::MouseEvent| {
                                    ev.stop_propagation();
                                    card_menu.set(None);
                                    delete();
                                }
                            >
                                "Delete conversation"
                            </button>
                        })
                    }
                }
            </CardContextMenu>
        </div>
    }
}

/// Lifecycle coverage for the authoritative first-page request.
///
/// These mount the panel **before** the host connects, which is the order
/// production actually produces: `app.rs` awaits `refresh_configured_hosts`
/// (publishing `selected_host_id`) and only then loops into `connect_one_host`
/// (inserting the stream). The pre-existing tests in `dispatch.rs` seed
/// `host_streams` before mounting — the inverse order — so they could not
/// observe a host that becomes reachable late. They still hold; this module
/// covers the ordering they cannot express.
#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::wasm_test_support::mount_to;
    use protocol::{SessionId, SessionSummary};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    type CardOwners = std::collections::HashMap<(String, SessionId), (u32, u32)>;
    thread_local! {
        static CARD_OWNERS: std::cell::RefCell<Option<CardOwners>> = const { std::cell::RefCell::new(None) };
        static PROJECT_NAME_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    struct ObserveCardOwners;

    impl ObserveCardOwners {
        fn start() -> Self {
            CARD_OWNERS.with_borrow_mut(|owners| *owners = Some(CardOwners::new()));
            Self
        }
    }

    impl Drop for ObserveCardOwners {
        fn drop(&mut self) {
            CARD_OWNERS.with_borrow_mut(|owners| *owners = None);
        }
    }

    pub(super) fn observe_card_owner(key: &(String, SessionId)) {
        let key = key.clone();
        let observing = CARD_OWNERS.with_borrow_mut(|owners| {
            owners.as_mut().is_some_and(|owners| {
                owners.entry(key.clone()).or_default().0 += 1;
                true
            })
        });
        if observing {
            on_cleanup(move || {
                CARD_OWNERS.with_borrow_mut(|owners| {
                    if let Some(owners) = owners {
                        owners.entry(key).or_default().1 += 1;
                    }
                });
            });
        }
    }

    pub(super) fn observe_project_name_read() {
        PROJECT_NAME_READS.set(PROJECT_NAME_READS.get() + 1);
    }

    fn conversation_card(container: &HtmlElement, title: &str) -> web_sys::Element {
        let titles = container.query_selector_all(".session-card-title").unwrap();
        (0..titles.length())
            .filter_map(|index| titles.item(index))
            .find(|element| element.text_content().as_deref() == Some(title))
            .and_then(|node| node.dyn_into::<web_sys::Element>().ok())
            .and_then(|element| element.closest(".session-card").ok().flatten())
            .expect("the rendered conversation must exist")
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

    /// Let the reactive graph and any spawned send settle.
    async fn settle() {
        for _ in 0..4 {
            next_tick().await;
        }
    }

    fn listed_session(host: &str, id: &str, count: u32, updated: u64) -> SessionInfo {
        SessionInfo {
            host_id: host.to_owned(),
            summary: SessionSummary {
                owner: None,
                id: SessionId(id.to_owned()),
                backend_kind: BackendKind::Hermes,
                launch_profile_id: None,
                workspace_roots: vec![],
                project_id: None,
                alias: None,
                user_alias: None,
                parent_id: None,
                created_at_ms: 0,
                updated_at_ms: updated,
                message_count: count,
                token_count: None,
                resumable: true,
                compacted_from_session_id: None,
                compacted_to_session_id: None,
                compacted_at_ms: None,
                compaction_summary_preview: None,
            },
        }
    }

    /// Records `[cmd, args, outcome]` per invoke, and rejects the next
    /// `__test_fail_next_sends` host lines. Rejection is how a dead or absent
    /// host connection surfaces: `tauri_invoke` is declared with `catch`, so
    /// the frontend sees `Err` rather than a panic.
    fn install_send_stub() {
        js_sys::eval(
            r#"
            (function() {
                window.__test_send_calls = [];
                window.__test_fail_next_sends = 0;
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    const fail = cmd === "send_host_line"
                        && window.__test_fail_next_sends > 0;
                    if (fail) { window.__test_fail_next_sends -= 1; }
                    window.__test_send_calls.push([
                        cmd, JSON.stringify(args || {}), fail ? "err" : "ok",
                    ]);
                    return fail
                        ? Promise.reject("simulated dead host connection")
                        : Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
            })();
            "#,
        )
        .expect("install send stub");
    }

    /// Arm the stub so the next `count` host lines fail to send.
    fn install_send_stub_failing(count: u32) {
        install_send_stub();
        let arm = format!("window.__test_fail_next_sends = {count};");
        js_sys::eval(&arm).expect("arm send failures");
    }

    /// Every `list_sessions` frame that actually went out, as
    /// `(host_id, stream)`, in order. Both halves are read back off the
    /// outbound envelope rather than from what the UI intended, so a request
    /// aimed at a connection that no longer exists is visible as one.
    fn list_sessions_targets() -> Vec<(String, String)> {
        let raw = js_sys::eval(
            r#"
            (function() {
                const out = [];
                for (const [cmd, args] of (window.__test_send_calls || [])) {
                    if (cmd !== "send_host_line") continue;
                    const parsed = JSON.parse(args);
                    const env = JSON.parse(parsed.line);
                    if (env.kind !== "list_sessions") continue;
                    out.push([parsed.hostId || parsed.host_id, env.stream]);
                }
                return JSON.stringify(out);
            })()
            "#,
        )
        .expect("probe list_sessions frames")
        .as_string()
        .unwrap_or_else(|| "[]".to_owned());
        serde_json::from_str(&raw).expect("probe returns [host, stream] pairs")
    }

    /// The `limit` each outgoing `list_sessions` actually carried, in order.
    /// `None` is reported for a frame that omitted the field — which is what a
    /// request re-asking for an unbounded view must look like. Read off the
    /// serialized envelope rather than from what the UI intended, so a
    /// synthesized count is visible as one.
    fn list_sessions_limits() -> Vec<Option<u32>> {
        let raw = js_sys::eval(
            r#"
            (function() {
                const out = [];
                for (const [cmd, args] of (window.__test_send_calls || [])) {
                    if (cmd !== "send_host_line") continue;
                    const parsed = JSON.parse(args);
                    const env = JSON.parse(parsed.line);
                    if (env.kind !== "list_sessions") continue;
                    const limit = env.payload.limit;
                    out.push(limit === undefined ? null : limit);
                }
                return JSON.stringify(out);
            })()
            "#,
        )
        .expect("probe list_sessions limits")
        .as_string()
        .unwrap_or_else(|| "[]".to_owned());
        serde_json::from_str(&raw).expect("probe returns limits")
    }

    /// What the transport reported for each `list_sessions` attempt, in order:
    /// `"ok"` or `"err"`. Attempts and outcomes are separate probes because a
    /// retry is only correct if the first attempt genuinely failed.
    fn list_sessions_outcomes() -> Vec<String> {
        let raw = js_sys::eval(
            r#"
            (function() {
                const out = [];
                for (const call of (window.__test_send_calls || [])) {
                    if (call[0] !== "send_host_line") continue;
                    const parsed = JSON.parse(call[1]);
                    const env = JSON.parse(parsed.line);
                    if (env.kind !== "list_sessions") continue;
                    out.push(call[2]);
                }
                return JSON.stringify(out);
            })()
            "#,
        )
        .expect("probe list_sessions outcomes")
        .as_string()
        .unwrap_or_else(|| "[]".to_owned());
        serde_json::from_str(&raw).expect("probe returns outcome strings")
    }

    /// Takes the state by value so the returned mount handle borrows nothing:
    /// the handle must outlive the call, and every test mutates the same state
    /// afterwards to drive connects and disconnects.
    fn mount_panel(state: AppState) -> (HtmlElement, impl Sized) {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document
            .create_element("div")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        let handle = mount_to(container.clone(), move || {
            provide_context(state.clone());
            view! { <SessionsPanel /> }
        });
        (container, handle)
    }

    fn connect(state: &AppState, host_id: &str, stream: &str) {
        crate::dispatch::reset_inbound_state_for_host(host_id);
        state.host_streams.update(|streams| {
            streams.insert(host_id.to_owned(), StreamPath(stream.to_owned()));
        });
    }

    /// The run-27 defect. On the real startup order the panel is already
    /// mounted when the host connects, so a request keyed to the host alone is
    /// decided while nothing is reachable and never reconsidered: no
    /// `ListSessions` is sent for the lifetime of the page, the server-side
    /// summary subscription is never established, and History sits on the
    /// bootstrap snapshot until a reload — exactly the live M7 symptom.
    #[wasm_bindgen_test]
    async fn a_host_connecting_after_mount_is_still_asked_for_its_first_page() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        // Bootstrap left a stale row: the session existed at connect time with
        // no completed turns.
        let _owners = ObserveCardOwners::start();
        let mut updated = listed_session("host-a", "session-1", 0, 100);
        updated.summary.user_alias = Some("Updated conversation".to_owned());
        let mut retained = listed_session("host-b", "session-1", 2, 200);
        retained.summary.user_alias = Some("Retained conversation".to_owned());
        state.sessions.set(vec![retained, updated]);

        let (container, handle) = mount_panel(state.clone());
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            Vec::<(String, String)>::new(),
            "nothing is reachable yet, so nothing may be claimed as requested"
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("0 responses"),
            "precondition: the bootstrap snapshot is what is on screen"
        );

        // `connect_one_host` inserts the stream — after the panel mounted.
        connect(&state, "host-a", "/host-1");
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![("host-a".to_owned(), "/host-1".to_owned())],
            "a host that becomes reachable after mount must still be asked for \
             its authoritative page on the connection it is reachable on"
        );

        settle().await;
        assert_eq!(
            list_sessions_targets().len(),
            1,
            "and asked exactly once — the request must not repeat while the \
             connection is unchanged"
        );

        let retained = conversation_card(&container, "Retained conversation");
        let updated = conversation_card(&container, "Updated conversation");
        for card in [&retained, &updated] {
            card.query_selector("button[aria-label='Show conversation details']")
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
        }
        settle().await;
        // History stays mounted under CSS hiding, exactly like SidebarPanels.
        container.style().set_property("display", "none").unwrap();
        let update = protocol::Envelope::from_payload(
            StreamPath("/host-1".to_owned()),
            FrameKind::SessionSummaryCountUpdated,
            0,
            &protocol::SessionSummaryCountUpdatedPayload {
                session_id: SessionId("session-1".to_owned()),
                assistant_turn_count: 4,
                updated_at_ms: 500,
            },
        )
        .expect("build typed summary update");
        crate::dispatch::dispatch_envelope(&state, "host-a", update);
        settle().await;
        let retained_after = conversation_card(&container, "Retained conversation");
        let updated_after = conversation_card(&container, "Updated conversation");
        let retained_owners = CARD_OWNERS.with_borrow(|owners| {
            owners.as_ref().unwrap()[&("host-b".to_owned(), SessionId("session-1".to_owned()))]
        });
        console_log!(
            "History summary preservation: unrelated_identity={} unrelated_expanded={} owner_mounts={} owner_cleanups={}",
            retained.is_same_node(Some(&retained_after)),
            retained_after.get_attribute("data-expanded").as_deref() == Some("true"),
            retained_owners.0,
            retained_owners.1,
        );
        let retained_expanded =
            retained_after.get_attribute("data-expanded").as_deref() == Some("true");
        let retained_identity = retained.is_same_node(Some(&retained_after));
        let updated_identity = updated.is_same_node(Some(&updated_after));
        let updated_expanded =
            updated_after.get_attribute("data-expanded").as_deref() == Some("true");
        let updated_count = updated_after
            .text_content()
            .unwrap_or_default()
            .contains("4 responses");
        let retained_count = retained_after
            .text_content()
            .unwrap_or_default()
            .contains("2 responses");
        console_log!(
            "History count projection: canonical={} updated_four={} updated_zero={} retained_two={}",
            state.sessions.with_untracked(|sessions| sessions
                .iter()
                .find(|session| session.host_id == "host-a")
                .unwrap()
                .summary
                .message_count),
            updated_count,
            updated_after
                .text_content()
                .unwrap_or_default()
                .contains("0 responses"),
            retained_count,
        );
        container.style().remove_property("display").unwrap();
        let retained_visible = retained_after.get_bounding_client_rect().height() > 0.0;
        // Keep a failing regression from leaving its mounted fixture behind.
        drop(handle);
        container.remove();
        assert!(
            retained_expanded,
            "one summary update must preserve the unrelated conversation's disclosure while History is hidden"
        );
        assert!(
            retained_identity,
            "the unrelated conversation must retain its DOM identity"
        );
        assert!(
            updated_identity,
            "a count/date update must retain the updated conversation's DOM identity"
        );
        assert_eq!(
            retained_owners,
            (1, 0),
            "hidden History must not recreate or retire an unrelated card's reactive owner"
        );
        assert!(
            updated_expanded,
            "the updated conversation must also preserve its disclosure"
        );
        assert!(
            updated_count,
            "the server's changed count must render on its existing row"
        );
        assert!(
            retained_count,
            "the unrelated server count must remain unchanged"
        );
        assert!(
            retained_visible,
            "the retained expanded conversation must be visible when History is shown again"
        );
    }

    #[wasm_bindgen_test]
    async fn large_history_pages_bound_hidden_cards_and_keep_all_results_reachable() {
        use protocol::{
            ProjectId, SessionListCursor, SessionListGeneration, SessionListPageInfo,
            SessionListScope,
        };
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        connect(&state, "host-a", "/host-1");
        let saved = |index: usize| {
            let mut session = listed_session(
                "host-a",
                &format!("saved-{index}"),
                2,
                (5000 - index) as u64,
            );
            session.summary.alias = Some(format!("Saved {index:04}"));
            session.summary.project_id = Some(ProjectId("project-a".to_owned()));
            session
        };
        state.sessions.set((0..4000).map(saved).collect());
        let cursor = SessionListCursor {
            generation: SessionListGeneration(7),
            offset: 4000,
        };
        state.session_list_pages.update(|pages| {
            pages.insert(
                (
                    "host-a".to_owned(),
                    crate::state::session_list_scope_key(SessionListScope::AllSessions),
                ),
                SessionListPageInfo {
                    scope: SessionListScope::AllSessions,
                    cursor: SessionListCursor {
                        offset: 3872,
                        ..cursor
                    },
                    limit: Some(128),
                    total_count: 4128,
                    status: SessionListPageStatus::More {
                        next_cursor: cursor,
                    },
                },
            );
        });
        let (container, handle) = mount_panel(state.clone());
        container.style().set_property("display", "none").unwrap();
        settle().await;
        let cards = || {
            container
                .query_selector_all(".session-card")
                .unwrap()
                .length()
        };
        let click = |label: &str| {
            container
                .query_selector(&format!("button[aria-label='{label}']"))
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
        };
        let search = |query: &str| {
            let input = container
                .query_selector("input[placeholder='Filter sessions...']")
                .unwrap()
                .unwrap()
                .dyn_into::<web_sys::HtmlInputElement>()
                .unwrap();
            input.set_value(query);
            input
                .dispatch_event(&web_sys::Event::new("input").unwrap())
                .unwrap();
        };
        assert_eq!(
            cards(),
            128,
            "hidden History must not mount the whole saved library"
        );
        assert!(container.text_content().unwrap().contains("Saved 0000"));
        assert!(!container.text_content().unwrap().contains("Saved 0128"));
        click("Next saved sessions");
        settle().await;
        assert_eq!(cards(), 128);
        assert!(container.text_content().unwrap().contains("Saved 0128"));
        assert!(!container.text_content().unwrap().contains("Saved 0000"));
        click("Previous saved sessions");
        settle().await;
        assert!(container.text_content().unwrap().contains("Saved 0000"));
        search("Saved 3999");
        settle().await;
        assert_eq!(
            cards(),
            1,
            "search must include loaded rows outside the current presentation page"
        );
        assert!(container.text_content().unwrap().contains("Saved 3999"));
        assert!(
            container
                .query_selector("nav[aria-label='Saved sessions pages']")
                .unwrap()
                .is_none()
        );
        search("");
        settle().await;
        click("Next saved sessions");
        settle().await;
        state.active_project.set(Some(ActiveProjectRef {
            host_id: "host-a".to_owned(),
            project_id: ProjectId("project-a".to_owned()),
        }));
        settle().await;
        assert!(
            container.text_content().unwrap().contains("Saved 0000"),
            "changing project resets the presentation page"
        );
        click("Next saved sessions");
        settle().await;
        container
            .query_selector("[data-test='session-load-more']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        settle().await;
        assert_eq!(
            list_sessions_limits().last(),
            Some(&Some(128)),
            "server continuation keeps its authoritative limit"
        );
        crate::dispatch::dispatch_envelope(
            &state,
            "host-a",
            protocol::Envelope::from_payload(
                StreamPath("/host-1".to_owned()),
                FrameKind::SessionList,
                0,
                &protocol::SessionListPayload {
                    sessions: (4000..4128).map(|index| saved(index).summary).collect(),
                    page: SessionListPageInfo {
                        scope: SessionListScope::AllSessions,
                        cursor,
                        limit: Some(128),
                        total_count: 4128,
                        status: SessionListPageStatus::Complete,
                    },
                },
            )
            .unwrap(),
        );
        settle().await;
        assert_eq!(state.sessions.with_untracked(Vec::len), 4128);
        assert_eq!(cards(), 128);
        search("Saved 4127");
        settle().await;
        assert_eq!(cards(), 1);
        assert!(container.text_content().unwrap().contains("Saved 4127"));
        search("");
        settle().await;
        click("Next saved sessions");
        settle().await;
        state
            .sessions
            .update(|sessions| sessions.retain(|session| session.summary.id.0 == "saved-0"));
        settle().await;
        assert_eq!(
            cards(),
            1,
            "removing the last page must not leave a blank view"
        );
        assert!(container.text_content().unwrap().contains("Saved 0000"));
        state.sessions.set((0..300).map(saved).collect());
        settle().await;
        assert!(
            container.text_content().unwrap().contains("Saved 0000"),
            "new arrivals must not resurrect an obsolete page selection"
        );
        container.style().remove_property("display").unwrap();
        let content = container
            .query_selector(".panel-content")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        content.style().set_property("height", "240px").unwrap();
        content.style().set_property("overflow-y", "auto").unwrap();
        console_log!(
            "History scroll fixture before bounding: client={} scroll={}",
            content.client_height(),
            content.scroll_height()
        );
        content.style().set_property("max-height", "240px").unwrap();
        console_log!(
            "History scroll fixture after bounding: client={} scroll={}",
            content.client_height(),
            content.scroll_height()
        );
        content.set_scroll_top(content.scroll_height());
        assert!(content.scroll_top() > 0);
        click("Next saved sessions");
        settle().await;
        assert_eq!(
            content.scroll_top(),
            0,
            "new pages start at their first row"
        );
        assert!(
            conversation_card(&container, "Saved 0128")
                .get_bounding_client_rect()
                .height()
                > 0.0
        );
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn project_changes_only_wake_history_for_changed_names() {
        use crate::perf::diagnostic_tests::{Capture, LocalLogCapture, LocalMonitorClock};
        use crate::state::{ProjectInfo, sort_project_infos};
        use protocol::{Project, ProjectId, ProjectNotifyPayload, ProjectRootPath, ProjectSource};

        install_send_stub();
        let capture = Capture::new();
        capture.start();
        capture.stop();
        let capture_off = capture.export();
        let log = LocalLogCapture::install();
        let clock = LocalMonitorClock::install();
        clock.reading_step(0.25);
        let state = AppState::new();
        state.active_project.set(None);
        let project = |id: &str, name: &str, order| Project {
            id: ProjectId(id.to_owned()),
            name: name.to_owned(),
            sort_order: order,
            source: ProjectSource::Standalone {
                roots: vec![ProjectRootPath(format!("/owned/{id}"))],
            },
        };
        let mut alpha = project("shared", "Alpha", 0);
        let mut beta = project("other", "Beta", 1);
        let remote = project("shared", "Remote", 0);
        state.projects.set(vec![
            ProjectInfo {
                host_id: "host-a".to_owned(),
                project: alpha.clone(),
            },
            ProjectInfo {
                host_id: "host-a".to_owned(),
                project: beta.clone(),
            },
            ProjectInfo {
                host_id: "host-b".to_owned(),
                project: remote.clone(),
            },
        ]);
        state.sessions.set(
            [
                ("host-a", "alpha-session", "Alpha conversation", "shared"),
                ("host-a", "beta-session", "Beta conversation", "other"),
                ("host-b", "remote-session", "Remote conversation", "shared"),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (host, id, title, pid))| {
                let mut session = listed_session(host, id, 2, index as u64);
                session.summary.user_alias = Some(title.to_owned());
                session.summary.project_id = Some(ProjectId(pid.to_owned()));
                session
            })
            .collect(),
        );
        let (container, handle) = mount_panel(state.clone());
        settle().await;
        let card = conversation_card(&container, "Alpha conversation");
        let badge = card
            .query_selector(".session-card-project")
            .unwrap()
            .unwrap();
        assert_eq!(badge.text_content().as_deref(), Some("Alpha"));
        clock.advance(2000.0);
        clock.tick();
        settle().await;
        let initial = log.records();
        let work = initial.as_array().unwrap().last().unwrap()["diagnostic"]["sync_work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation"] == "history_project_name")
            .expect("ordinary diagnostics must identify mounted History name work");
        assert_eq!(work["work"]["calls"], 3);
        assert_eq!(work["work"]["items"], 3);
        assert_eq!(work["work"]["max_items"], 1);
        container.style().set_property("display", "none").unwrap();
        let mut seq = 0;
        let mut notify = |host: &str, payload: ProjectNotifyPayload| {
            crate::dispatch::dispatch_envelope(
                &state,
                host,
                protocol::Envelope::from_payload(
                    StreamPath("/catalog".to_owned()),
                    FrameKind::ProjectNotify,
                    seq,
                    &payload,
                )
                .unwrap(),
            );
            seq += 1;
        };
        PROJECT_NAME_READS.set(0);
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: alpha.clone(),
            },
        );
        settle().await;
        assert_eq!(
            PROJECT_NAME_READS.get(),
            0,
            "equal catalog records must not wake hidden History"
        );

        if let ProjectSource::Standalone { roots } = &mut alpha.source {
            roots.push(ProjectRootPath("/owned/extra".to_owned()));
        }
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: alpha.clone(),
            },
        );
        alpha.sort_order = 1;
        beta.sort_order = 0;
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: alpha.clone(),
            },
        );
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: beta.clone(),
            },
        );
        let transient = project("transient", "Transient", 2);
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: transient.clone(),
            },
        );
        notify(
            "host-a",
            ProjectNotifyPayload::Delete { project: transient },
        );
        settle().await;
        assert_eq!(
            PROJECT_NAME_READS.get(),
            0,
            "root/order/unrelated lifecycle changes must not schedule History name work"
        );
        let badge_after = card
            .query_selector(".session-card-project")
            .unwrap()
            .unwrap();
        assert!(
            badge.is_same_node(Some(&badge_after)),
            "unchanged badge retains its actual DOM"
        );
        clock.advance(2000.0);
        clock.tick();
        settle().await;
        let unchanged = log.records();
        let diagnostic = &unchanged.as_array().unwrap().last().unwrap()["diagnostic"];
        assert!(
            diagnostic["sync_work"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["operation"] != "history_project_name")
        );
        let dispatch = diagnostic["sync_work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation"] == "host_dispatch")
            .unwrap();
        assert_eq!(dispatch["work"]["calls"], 6);
        assert!(diagnostic["longest_work"].is_null());

        alpha.name = "Renamed Alpha".to_owned();
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: alpha.clone(),
            },
        );
        settle().await;
        assert_eq!(
            PROJECT_NAME_READS.get(),
            1,
            "only the affected host/project name may reevaluate"
        );
        assert_eq!(
            card.query_selector(".session-card-project")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Renamed Alpha")
        );
        assert_eq!(
            conversation_card(&container, "Remote conversation")
                .query_selector(".session-card-project")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Remote")
        );
        PROJECT_NAME_READS.set(0);
        notify(
            "host-a",
            ProjectNotifyPayload::Delete {
                project: alpha.clone(),
            },
        );
        settle().await;
        assert_eq!(PROJECT_NAME_READS.get(), 1);
        assert!(
            card.query_selector(".session-card-project")
                .unwrap()
                .is_none()
        );
        notify(
            "host-a",
            ProjectNotifyPayload::Upsert {
                project: alpha.clone(),
            },
        );
        settle().await;
        assert_eq!(
            PROJECT_NAME_READS.get(),
            2,
            "same-key reappearance must reconnect the existing row"
        );
        container.style().remove_property("display").unwrap();
        assert!(card.get_bounding_client_rect().height() > 0.0);
        assert_eq!(
            card.query_selector(".session-card-project")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Renamed Alpha")
        );
        assert!(card.is_same_node(Some(&conversation_card(&container, "Alpha conversation"))));

        PROJECT_NAME_READS.set(0);
        let mut reconnect = remote;
        reconnect.name = "Reconnected Remote".to_owned();
        state.projects.update(|projects| {
            projects.retain(|info| info.host_id != "host-b");
            projects.push(ProjectInfo {
                host_id: "host-b".to_owned(),
                project: reconnect,
            });
            sort_project_infos(projects, &Default::default());
        });
        settle().await;
        assert_eq!(
            PROJECT_NAME_READS.get(),
            1,
            "catalog replacement must update its host without waking other hosts"
        );
        assert_eq!(
            conversation_card(&container, "Remote conversation")
                .query_selector(".session-card-project")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("Reconnected Remote")
        );
        clock.advance(2000.0);
        clock.tick();
        settle().await;
        let changed = log.records();
        let diagnostic = &changed.as_array().unwrap().last().unwrap()["diagnostic"];
        let work = diagnostic["sync_work"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation"] == "history_project_name")
            .unwrap();
        assert_eq!(work["work"]["calls"], 4);
        assert_eq!(work["work"]["items"], 4);
        assert_eq!(work["work"]["max_items"], 1);
        assert_eq!(work["work"]["work_ms"], 1);
        assert_eq!(work["work"]["longest_ms"], 0);
        assert!(diagnostic["longest_work"].is_null());
        assert_eq!(capture.export(), capture_off);
        for private in ["conversation", "host-a", "shared", "/owned", "Alpha"] {
            assert!(!changed.to_string().contains(private));
        }
        clock.visibility(false);
        clock.visibility(true);
        clock.reading_step(0.0);
        clock.advance(2000.0);
        clock.tick();
        settle().await;
        let reset = log.records();
        assert_eq!(
            reset.as_array().unwrap().last().unwrap()["diagnostic"]["sync_work"],
            serde_json::json!([])
        );
        drop(handle);
        container.remove();
    }

    /// A reconnect is a new server-side stream with no subscription on it.
    /// Keying the one-shot by host ID alone left the client permanently silent
    /// after any reconnect; keying it by connection asks the live stream and
    /// never the dead one.
    #[wasm_bindgen_test]
    async fn reconnecting_a_host_asks_the_new_connection_and_not_the_dead_one() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);

        let (_container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-1");
        settle().await;
        assert_eq!(
            list_sessions_targets(),
            vec![("host-a".to_owned(), "/host-1".to_owned())],
            "precondition: the first connection was asked"
        );

        // Disconnect exactly as `app.rs:1010` does — one call. It drops the
        // stream itself (`state.rs:4711`), releases the in-flight slot whose
        // answer will now never arrive (`:4482`), and resets the outbound seq
        // counters (`:4718`).
        state.clear_host_runtime("host-a");
        settle().await;

        // `connect_one_host` generates a fresh stream path per connection.
        connect(&state, "host-a", "/host-2");
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![
                ("host-a".to_owned(), "/host-1".to_owned()),
                ("host-a".to_owned(), "/host-2".to_owned()),
            ],
            "the reconnected stream must be asked in its own right, and the \
             request must go to the new stream rather than the dead one"
        );
    }

    /// Multi-host, staggered connects: hosts are asked independently, each on
    /// its own connection, and one host's request neither covers nor suppresses
    /// another's.
    #[wasm_bindgen_test]
    async fn each_host_is_asked_once_as_it_connects() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state.sessions.set(vec![
            listed_session("host-a", "a1", 0, 300),
            listed_session("host-b", "b1", 2, 200),
        ]);

        let (_container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-a-1");
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![("host-a".to_owned(), "/host-a-1".to_owned())],
            "only the connected host is asked; the other is not yet reachable"
        );

        connect(&state, "host-b", "/host-b-1");
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![
                ("host-a".to_owned(), "/host-a-1".to_owned()),
                ("host-b".to_owned(), "/host-b-1".to_owned()),
            ],
            "a host connecting later gets its own request, and the host that \
             already had one is not asked again"
        );
    }

    /// The failure path, end to end, on the only recovery the transport
    /// actually offers.
    ///
    /// A failed automatic send means this stream is already dead: `router.rs`
    /// `send_line` fails only when the host is gone from the registry or its
    /// writer task has exited, and `send.rs` has by then consumed a sequence
    /// number the server never saw. So the panel must *not* try the same
    /// `StreamPath` again — a second frame there would trip the server's
    /// `SeqValidator`, and since the router routes by `host_id` it could land
    /// on a replacement transport and tear down the connection that was about
    /// to recover. It must wait for the disconnect this failure implies, and
    /// ask the new connection exactly once.
    #[wasm_bindgen_test]
    async fn a_failed_send_waits_for_the_reconnect_rather_than_retrying() {
        install_send_stub_failing(1);
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);

        let (container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-1");
        for _ in 0..6 {
            settle().await;
        }

        assert_eq!(
            list_sessions_outcomes(),
            vec!["err".to_owned()],
            "the send failed, and the dead connection must not be asked again \
             — no retry burst on a stream the transport has given up on"
        );
        assert!(
            !state
                .session_list_refresh_in_flight
                .get_untracked()
                .contains("host-a"),
            "but the host-level gate must be released, or teardown and an \
             explicit Refresh stay wedged behind an answer that never comes"
        );

        // The disconnect that this send failure implies, exactly as
        // `app.rs:1010` handles it: the stream is dropped and the inbound and
        // outbound sequence state is reset (`state.rs:4711-4719`).
        state.clear_host_runtime("host-a");
        settle().await;
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);
        connect(&state, "host-a", "/host-2");
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![
                ("host-a".to_owned(), "/host-1".to_owned()),
                ("host-a".to_owned(), "/host-2".to_owned()),
            ],
            "the reconnected stream is enrolled exactly once, and nothing was \
             ever sent to the dead path again"
        );
        assert_eq!(
            list_sessions_outcomes(),
            vec!["err".to_owned(), "ok".to_owned()],
            "and that second request is the one that actually reached a host"
        );

        // The authoritative answer for the new connection must not look like a
        // reason to ask again.
        let page = protocol::SessionListPayload {
            sessions: vec![listed_session("host-a", "session-1", 4, 500).summary],
            page: protocol::SessionListPageInfo {
                total_count: 1,
                ..Default::default()
            },
        };
        let envelope = protocol::Envelope::from_payload(
            StreamPath("/host-2".to_owned()),
            FrameKind::SessionList,
            0,
            &page,
        )
        .expect("build SessionList envelope");
        crate::dispatch::dispatch_envelope(&state, "host-a", envelope);
        for _ in 0..4 {
            settle().await;
        }

        assert_eq!(
            list_sessions_targets().len(),
            2,
            "the response must not retrigger the request that produced it"
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("4 responses"),
            "and the recovered connection's page is what History shows"
        );
    }

    /// Refresh is a user action and consults no claim: a live connection that
    /// has already been enrolled must still answer an explicit press, on the
    /// connection it is actually reachable on.
    #[wasm_bindgen_test]
    async fn refresh_asks_the_live_connection_again() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);

        let (container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-1");
        settle().await;
        assert_eq!(
            list_sessions_targets(),
            vec![("host-a".to_owned(), "/host-1".to_owned())],
            "precondition: the connection was claimed by a successful send"
        );

        let refresh = container
            .query_selector("[data-test=\"sessions-refresh\"]")
            .unwrap()
            .expect("the Refresh button is rendered")
            .dyn_into::<HtmlElement>()
            .unwrap();
        refresh.click();
        settle().await;

        assert_eq!(
            list_sessions_targets(),
            vec![
                ("host-a".to_owned(), "/host-1".to_owned()),
                ("host-a".to_owned(), "/host-1".to_owned()),
            ],
            "an already-claimed connection must not swallow an explicit Refresh"
        );
        assert_eq!(
            list_sessions_outcomes(),
            vec!["ok".to_owned(), "ok".to_owned()],
            "and both reached the host"
        );
    }

    /// The reported failure, from the client side. A full-replay host answers
    /// with a page that applied no bound; the panel re-asks for that same view
    /// by echoing the descriptor. Turning "no bound" into a number — the
    /// host's own session count — is what made the server reject its own
    /// advertised limit with `session list limit 4014 exceeds maximum 128`.
    ///
    /// Both the automatic per-connection request and the explicit Refresh go
    /// through the same construction, so both are checked: a fix that only
    /// covered the button would still fail on every startup.
    #[wasm_bindgen_test]
    async fn refreshing_an_unbounded_view_asks_for_an_unbounded_one() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);
        // What a desktop host's bootstrap leaves behind: everything in scope
        // was returned, so there is no page size to report and no
        // continuation. `More` with no limit is not a state the server can
        // produce, and the protocol validator rejects it.
        state.session_list_pages.update(|pages| {
            pages.insert(
                (
                    "host-a".to_owned(),
                    crate::state::session_list_scope_key(protocol::SessionListScope::AllSessions),
                ),
                protocol::SessionListPageInfo {
                    scope: protocol::SessionListScope::AllSessions,
                    cursor: protocol::SessionListCursor {
                        generation: protocol::SessionListGeneration(1),
                        offset: 0,
                    },
                    limit: None,
                    total_count: 4014,
                    status: protocol::SessionListPageStatus::Complete,
                },
            );
        });

        let (container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-1");
        settle().await;

        assert_eq!(
            list_sessions_limits(),
            vec![None],
            "the automatic per-connection request must carry the descriptor's \
             own limit, not a count derived from it"
        );

        let refresh = container
            .query_selector("[data-test=\"sessions-refresh\"]")
            .unwrap()
            .expect("the Refresh button is rendered")
            .dyn_into::<HtmlElement>()
            .unwrap();
        refresh.click();
        settle().await;

        assert_eq!(
            list_sessions_limits(),
            vec![None, None],
            "and so must the explicit Refresh"
        );
        assert_eq!(
            list_sessions_outcomes(),
            vec!["ok".to_owned(), "ok".to_owned()],
            "both requests reached the host"
        );
    }

    /// A bounded view is echoed just as faithfully — this fix must not turn
    /// every desktop request into an unbounded one.
    #[wasm_bindgen_test]
    async fn refreshing_a_bounded_view_asks_for_the_same_bound() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        state.selected_host_id.set(Some("host-a".to_owned()));
        state
            .sessions
            .set(vec![listed_session("host-a", "session-1", 0, 100)]);
        state.session_list_pages.update(|pages| {
            pages.insert(
                (
                    "host-a".to_owned(),
                    crate::state::session_list_scope_key(protocol::SessionListScope::RootSessions),
                ),
                protocol::SessionListPageInfo {
                    scope: protocol::SessionListScope::RootSessions,
                    cursor: protocol::SessionListCursor {
                        generation: protocol::SessionListGeneration(1),
                        offset: 0,
                    },
                    limit: Some(20),
                    total_count: 300,
                    status: protocol::SessionListPageStatus::More {
                        next_cursor: protocol::SessionListCursor {
                            generation: protocol::SessionListGeneration(1),
                            offset: 20,
                        },
                    },
                },
            );
        });

        let (_container, _handle) = mount_panel(state.clone());
        settle().await;
        connect(&state, "host-a", "/host-1");
        settle().await;

        assert_eq!(
            list_sessions_limits(),
            vec![Some(20)],
            "a bounded view re-asks for its own bound"
        );
    }

    /// "Show all projects" is sticky across projects. Resuming a session
    /// switches to its project; the toggle used to be stored per project, so
    /// it reset as soon as the user picked a session from another project.
    #[wasm_bindgen_test]
    async fn show_all_projects_is_sticky_across_project_switches() {
        install_send_stub();
        let state = AppState::new();
        state.active_project.set(None);
        connect(&state, "host-a", "/host-1");
        state.connection_statuses.update(|statuses| {
            statuses.insert("host-a".to_owned(), ConnectionStatus::Connected);
        });
        let project_session = |id: &str, project: &str, updated: u64| {
            let mut session = listed_session("host-a", id, 1, updated);
            session.summary.alias = Some(format!("Session {id}"));
            session.summary.project_id = Some(protocol::ProjectId(project.to_owned()));
            session
        };
        state.sessions.set(vec![
            project_session("abc-1", "abc", 200),
            project_session("xyz-1", "xyz", 100),
        ]);

        let (container, _handle) = mount_panel(state.clone());
        settle().await;
        let toggle = || -> HtmlElement {
            let buttons = container
                .query_selector_all(".panel-filters button")
                .unwrap();
            (0..buttons.length())
                .filter_map(|i| buttons.item(i))
                .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
                .find(|el| {
                    el.text_content()
                        .unwrap_or_default()
                        .contains("Show all projects")
                })
                .expect("History renders a Show all projects toggle")
        };
        let toggle_on = || toggle().class_name().contains("active");
        let card = |id: &str| -> Option<HtmlElement> {
            let cards = container.query_selector_all(".session-card").unwrap();
            (0..cards.length())
                .filter_map(|i| cards.item(i))
                .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
                .find(|el| {
                    el.text_content()
                        .unwrap_or_default()
                        .contains(&format!("Session {id}"))
                })
        };

        assert!(toggle_on());
        assert!(card("abc-1").is_some() && card("xyz-1").is_some());

        card("abc-1").expect("abc session is listed").click();
        settle().await;
        assert_eq!(
            state
                .active_project
                .get_untracked()
                .map(|project| project.project_id),
            Some(protocol::ProjectId("abc".to_owned())),
            "precondition: resuming the session switched to its project"
        );
        assert!(
            toggle_on(),
            "resuming a session from another project must not turn the toggle off"
        );
        assert!(
            card("xyz-1").is_some(),
            "sessions from other projects stay listed after the project switch"
        );

        toggle().click();
        settle().await;
        assert!(!toggle_on());
        assert!(card("abc-1").is_some() && card("xyz-1").is_none());

        state.switch_active_project(Some(ActiveProjectRef {
            host_id: "host-a".to_owned(),
            project_id: protocol::ProjectId("xyz".to_owned()),
        }));
        settle().await;
        assert!(
            !toggle_on(),
            "a toggle turned off in one project stays off in the next"
        );
        assert!(card("abc-1").is_none() && card("xyz-1").is_some());
    }
}
