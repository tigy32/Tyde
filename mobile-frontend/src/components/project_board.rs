use std::collections::HashSet;

use leptos::prelude::*;
use protocol::{
    BoardCard, BoardCardId, BoardCommandPayload, BoardDestination, BoardLaneId, BoardLocation,
    BoardMovePayload, BoardNavigationTarget, BoardReadPayload, BoardStatePayload, HiddenLane,
    ProfileViewUpdate,
};
use wasm_bindgen_futures::spawn_local;

use super::agents_view::FilterPopover;
use super::people::{HideProjectOption, PeopleFilterBar, owner_mark};
use super::ui::{Button, ButtonSize, ButtonVariant, Spinner};
use crate::profiles::{awaiting_label, can_be_assigned};
use crate::state::{ActiveAgentRef, ActiveProjectRef, AgentRef, AppState, LocalHostId};

fn send(
    state: AppState,
    host: LocalHostId,
    command: BoardCommandPayload,
    error: RwSignal<Option<String>>,
) {
    spawn_local(async move {
        if let Err(message) = crate::actions::board_command(&state, &host, &command).await {
            error.set(Some(message));
        }
    });
}

#[component]
pub fn ProjectBoard(target: ActiveProjectRef) -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let error = RwSignal::new(None::<String>);
    let moving = RwSignal::new(None::<(BoardCardId, u64)>);
    let note = RwSignal::new(String::new());
    let sheet_open = Signal::derive(move || moving.get().is_some());
    crate::native::track_modal(sheet_open);
    let host = target.local_host_id.clone();
    let project = target.project_id.clone();
    let subscription_state = state.clone();
    let subscription_host = host.clone();
    let subscription_project = project.clone();
    let connection_state = state.clone();
    let connection_host = host.clone();
    let connection = Memo::new(move |_| connection_state.live_host_stream(&connection_host));
    Effect::new(move |_| {
        if connection.get().is_some() {
            // Whatever failed on the previous connection no longer applies.
            error.set(None);
            send(
                subscription_state.clone(),
                subscription_host.clone(),
                BoardCommandPayload::Read(BoardReadPayload {
                    project_id: subscription_project.clone(),
                }),
                error,
            );
        }
    });
    let board_state = state.clone();
    let board_key = (host.clone(), project.clone());
    let board = Signal::derive(move || {
        board_state
            .boards
            .with(|boards| boards.get(&board_key).cloned())
    });
    let title_state = state.clone();
    let title_target = target.clone();
    let title = move || {
        title_state.projects.with(|projects| {
            projects
                .iter()
                .find(|info| {
                    info.local_host_id == title_target.local_host_id
                        && info.project.id == title_target.project_id
                })
                .map(|info| info.project.name.clone())
                .unwrap_or_else(|| "Project unavailable".into())
        })
    };
    let back_state = state.clone();
    let go_back = Callback::new(move |_| back_state.board_project.set(None));
    let filter_menu = RwSignal::new(false);
    let preferences = state.hidden_board_lanes;
    let filter_target = target.clone();
    let filter_state = state.clone();
    let hidden = Memo::new(move |_| {
        filter_state
            .with_profiles(&filter_target.local_host_id, |profiles| {
                profiles.view().map(|view| {
                    view.hidden_lanes
                        .iter()
                        .filter(|lane| lane.project_id == filter_target.project_id)
                        .map(|lane| lane.lane_id.clone())
                        .collect::<HashSet<_>>()
                })
            })
            .unwrap_or_else(|| {
                preferences
                    .with(|projects| projects.get(&filter_target).cloned().unwrap_or_default())
            })
    });
    let filter_target = target.clone();
    let filter_state = state.clone();
    let toggle_lane = Callback::new(move |(lane, visible): (BoardLaneId, bool)| {
        if untrack(|| filter_state.joined_host(&filter_target.local_host_id)) {
            filter_state.change_view(
                &filter_target.local_host_id,
                ProfileViewUpdate::SetLaneHidden {
                    lane: HiddenLane {
                        project_id: filter_target.project_id.clone(),
                        lane_id: lane,
                    },
                    hidden: !visible,
                },
            );
            return;
        }
        preferences.update(|projects| {
            if visible {
                if let Some(lanes) = projects.get_mut(&filter_target) {
                    lanes.remove(&lane);
                    if lanes.is_empty() {
                        projects.remove(&filter_target);
                    }
                }
            } else {
                projects
                    .entry(filter_target.clone())
                    .or_default()
                    .insert(lane);
            }
        });
    });
    let filter_applied = Signal::derive(move || {
        board.get().is_some_and(|snapshot| {
            hidden.with(|hidden| snapshot.lanes.iter().any(|lane| hidden.contains(&lane.id)))
        })
    });
    let new_state = state.clone();
    let new_target = target.clone();
    let new_chat = Callback::new(move |_| {
        crate::actions::open_project_chat(&new_state, new_target.clone());
    });
    let toolbar_state = state.clone();
    let shell_toolbar = Signal::derive(move || crate::native::board_toolbar_owned(&toolbar_state));
    let error_state = state.clone();
    let error_key = (host.clone(), project.clone());
    let server_error = Signal::derive(move || {
        error_state
            .board_errors
            .with(|errors| errors.get(&error_key).cloned())
    });
    let storage_failed = Signal::derive(move || {
        server_error
            .get()
            .is_some_and(|error| error.code == protocol::BoardErrorCode::Storage)
    });
    let error_text = move || {
        error
            .get()
            .or_else(|| server_error.get().map(|error| error.message))
    };
    let can_dismiss = move || error.get().is_some() || !storage_failed.get();
    let dismiss_state = state.clone();
    let dismiss_key = (host.clone(), project.clone());
    let dismiss = Callback::new(move |_| {
        error.set(None);
        dismiss_state.board_errors.update(|errors| {
            if errors
                .get(&dismiss_key)
                .is_some_and(|error| error.code != protocol::BoardErrorCode::Storage)
            {
                errors.remove(&dismiss_key);
            }
        });
    });
    let person_state = state.clone();
    let person_target = target.clone();
    let person_cards = Memo::new(move |_| {
        let host = &person_target.local_host_id;
        let person =
            person_state.with_profiles(host, |profiles| profiles.shown_person().cloned())?;
        let owned = person_state.agents.with(|agents| {
            agents
                .iter()
                .filter(|agent| {
                    agent.local_host_id == *host && agent.owner.as_ref() == Some(&person)
                })
                .map(|agent| agent.agent_id.clone())
                .collect::<HashSet<_>>()
        });
        Some(
            board
                .get()
                .map(|snapshot| {
                    snapshot
                        .navigation
                        .into_iter()
                        .filter(|entry| {
                            matches!(&entry.target, BoardNavigationTarget::Live { agent_id } if owned.contains(agent_id))
                        })
                        .map(|entry| entry.card_id)
                        .collect::<HashSet<_>>()
                })
                .unwrap_or_default(),
        )
    });
    let menu_target = StoredValue::new(target.clone());
    let content_state = state.clone();
    let content_target = target.clone();
    view! {
        <div class="view mobile-project-page" data-mobile-test="project-board">
            <div class="shell-header tws-header">
                <header class="board-toolbar" class:view-header=move || !shell_toolbar.get()>
                    <Show when=move || !shell_toolbar.get()>
                        <Button label="Back" variant=ButtonVariant::Ghost size=ButtonSize::Compact
                            on_click=go_back />
                    </Show>
                    <h1 class="board-title" class:view-title=move || !shell_toolbar.get()>{title}</h1>
                    <Show when=move || shell_toolbar.get()><PeopleFilterBar /></Show>
                    <Show when=move || board.get().is_some_and(|snapshot| !snapshot.lanes.is_empty())>
                        <span class="board-count" data-mobile-test="board-total-count">
                            {move || board.get().map(|snapshot| person_cards.with(|shown| match shown {
                                Some(shown) => shown.len(),
                                None => snapshot.cards.len(),
                            }))}
                        </span>
                        <FilterPopover open=filter_menu active=filter_applied label="Filter lanes" group_label="Visible lanes"
                            test_toggle="board-filter-toggle" test_popover="board-filter-popover">
                            {move || board.get().map(|snapshot| snapshot.lanes.into_iter().map(|lane| {
                                let lane_id = lane.id.clone();
                                view! {
                                    <label class="agents-filter-option">
                                        <span>{lane.name}</span>
                                        <input type="checkbox"
                                            prop:checked=move || !hidden.with(|hidden| hidden.contains(&lane_id))
                                            on:change=move |event| toggle_lane.run((lane.id.clone(), event_target_checked(&event))) />
                                    </label>
                                }
                            }).collect_view())}
                            <HideProjectOption host=menu_target.with_value(|target| target.local_host_id.clone())
                                project_id=menu_target.with_value(|target| target.project_id.clone()) />
                        </FilterPopover>
                    </Show>
                    <Show when=move || !shell_toolbar.get()>
                        <Button label="New agent" variant=ButtonVariant::Primary size=ButtonSize::Compact on_click=new_chat />
                    </Show>
                </header>
                <Show when=move || !shell_toolbar.get()><PeopleFilterBar /></Show>
                <super::ConnectionBanner inline=true />
                {move || error_text().map(|message| view! {
                    <div class="board-error" role="alert"><span>{message}</span>
                        <Show when=can_dismiss><Button label="Dismiss" variant=ButtonVariant::Ghost on_click=dismiss /></Show>
                    </div>
                })}
            </div>
            <div class="view-body"><div class="shell-flow board-lanes">
                {move || match board.get() {
                    None if storage_failed.get() => ().into_any(),
                    None => view! { <Spinner aria_label="Loading board".to_owned() /> }.into_any(),
                    Some(snapshot) => {
                        let hidden = hidden.get();
                        let shown = person_cards.get();
                        let shows = |card: &BoardCard| {
                            shown.as_ref().is_none_or(|shown| shown.contains(&card.id))
                        };
                        // A card nested under someone else's keeps its place.
                        let children_of = |id: &BoardCardId| {
                            snapshot.cards.iter().filter(|child| matches!(&child.location,
                                BoardLocation::Parent { card_id } if card_id == id) && shows(child)).cloned().collect::<Vec<_>>()
                        };
                        snapshot.lanes.iter().filter(|lane| !hidden.contains(&lane.id)).map(|lane| {
                            let roots = snapshot.cards.iter().filter(|card| matches!(&card.location,
                                BoardLocation::Lane { lane_id, .. } if lane_id == &lane.id)
                                && (shows(card) || !children_of(&card.id).is_empty())).cloned().collect::<Vec<_>>();
                            let count = roots.len() + roots.iter().map(|root| children_of(&root.id).len()).sum::<usize>();
                            let name = lane.name.clone();
                            view! { <section class="board-lane" aria-label=name.clone()>
                                <h2 class="board-lane-heading"><span>{name.clone()}</span><span class="board-count">{count}</span></h2>
                                {if roots.is_empty() { view! { <p class="board-empty">"No cards"</p> }.into_any() } else {
                                    roots.into_iter().map(|card| {
                                        let children = children_of(&card.id);
                                        view! { <article class="board-card-group">
                                            {card_row(&content_state, &content_target, &snapshot, card, moving, note, error)}
                                            {(!children.is_empty()).then(|| view! { <div class="board-children">
                                                {children.into_iter().map(|child| card_row(&content_state, &content_target, &snapshot, child, moving, note, error)).collect_view()}
                                            </div> })}
                                        </article> }
                                    }).collect_view().into_any()
                                }}
                            </section> }
                        }).collect_view().into_any()
                    }
                }}
            </div></div>
            {move || moving.get().map(|draft| view! {
                <MoveSheet target=target.clone() board=board draft=draft moving=moving note=note error=error />
            })}
        </div>
    }
}

fn card_row(
    state: &AppState,
    target: &ActiveProjectRef,
    board: &BoardStatePayload,
    card: BoardCard,
    moving: RwSignal<Option<(BoardCardId, u64)>>,
    note: RwSignal<String>,
    error: RwSignal<Option<String>>,
) -> AnyView {
    let Some(nav) = board
        .navigation
        .iter()
        .find(|entry| entry.card_id == card.id)
        .map(|entry| entry.target.clone())
    else {
        return view! { <div class="board-error" role="alert">{format!("{}: card navigation is missing", card.title)}</div> }.into_any();
    };
    let unavailable = matches!(nav, BoardNavigationTarget::Unavailable);
    let state_for_status = state.clone();
    let host_for_status = target.local_host_id.clone();
    let agent_id = card.agent_id.clone();
    let live = matches!(nav, BoardNavigationTarget::Live { .. });
    let status = move || {
        if !live {
            return if unavailable {
                "Chat unavailable"
            } else {
                "Closed"
            }
            .to_owned();
        }
        let agent_ref = AgentRef {
            local_host_id: host_for_status.clone(),
            agent_id: agent_id.clone(),
        };
        let info = state_for_status.agents.with(|agents| {
            agents
                .iter()
                .find(|agent| agent.agent_ref() == agent_ref)
                .cloned()
        });
        let label = match info {
            None => "Status unavailable",
            Some(agent) if agent.fatal_error.is_some() => "Failed",
            Some(agent) if !agent.started => "Starting",
            Some(agent)
                if state_for_status
                    .agent_awaiting_user
                    .with(|agents| agents.contains(&agent_ref)) =>
            {
                return awaiting_label(&state_for_status, &host_for_status, agent.owner.as_ref());
            }
            Some(_)
                if state_for_status
                    .agent_turn_active
                    .with(|agents| agents.get(&agent_ref).copied().unwrap_or(false)) =>
            {
                "Thinking"
            }
            Some(_)
                if state_for_status
                    .agents_with_background_work
                    .with(|agents| agents.contains(&agent_ref)) =>
            {
                "Background work"
            }
            Some(_) => "Idle",
        };
        label.to_owned()
    };
    let status = Signal::derive(status);
    let mark_state = state.clone();
    let mark_ref = AgentRef {
        local_host_id: target.local_host_id.clone(),
        agent_id: card.agent_id.clone(),
    };
    let mark = move || {
        let owner = mark_state.agents.with(|agents| {
            agents
                .iter()
                .find(|agent| live && agent.agent_ref() == mark_ref)
                .filter(|agent| can_be_assigned(agent))
                .map(|agent| agent.owner.clone())
        })?;
        owner_mark(&mark_state, &mark_ref.local_host_id, owner.as_ref())
    };
    let row_id = card.id.0.clone();
    let open_state = state.clone();
    let open_target = target.clone();
    let open = move |_| match nav.clone() {
        BoardNavigationTarget::Live { agent_id } => open_state.open_agent_chat(ActiveAgentRef {
            local_host_id: open_target.local_host_id.clone(),
            agent_id,
        }),
        BoardNavigationTarget::Saved { session_id, .. } => {
            let state = open_state.clone();
            let target = open_target.clone();
            spawn_local(async move {
                let Some(stream) = state.host_stream_untracked(&target.local_host_id) else {
                    error.set(Some("Host is not connected".into()));
                    return;
                };
                let payload = protocol::SpawnAgentPayload {
                    launch_context: protocol::AgentLaunchContext::Standard,
                    name: None,
                    custom_agent_id: None,
                    parent_agent_id: None,
                    project_id: None,
                    params: protocol::SpawnAgentParams::Resume {
                        session_id,
                        prompt: None,
                    },
                };
                if let Err(message) = crate::actions::spawn_chat(
                    &state,
                    &target.local_host_id,
                    stream,
                    &payload,
                    crate::actions::SpawnChatNavigation::Navigate,
                    None,
                )
                .await
                {
                    error.set(Some(message.to_string()));
                }
            });
        }
        BoardNavigationTarget::Unavailable => {}
    };
    let move_label = format!("Move {}", card.title);
    view! { <div class="board-card" data-board-card=row_id>
        <button class="board-card-chat" disabled=unavailable on:click=open>
            <span class="board-card-title">{card.title}</span>
            <span class="board-card-status" data-status=move || status.get()>{move || status.get()}</span>
        </button>
        {mark}
        <button class="board-card-move" aria-label=move_label on:click=move |_| {
            note.set(String::new()); moving.set(Some((card.id.clone(), card.version)));
        }>"Move"</button>
    </div> }
    .into_any()
}

#[component]
fn MoveSheet(
    target: ActiveProjectRef,
    board: Signal<Option<BoardStatePayload>>,
    draft: (BoardCardId, u64),
    moving: RwSignal<Option<(BoardCardId, u64)>>,
    note: RwSignal<String>,
    error: RwSignal<Option<String>>,
) -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let (id, version) = draft;
    let title_id = id.clone();
    let title = Signal::derive(move || {
        board.get().and_then(|board| {
            board
                .cards
                .iter()
                .find(|card| card.id == title_id)
                .map(|card| format!("Move {}", card.title))
        })
    });
    let action_id = id.clone();
    let action = Callback::new(move |destination| {
        let text = note.get_untracked();
        send(
            state.clone(),
            target.local_host_id.clone(),
            BoardCommandPayload::Move(BoardMovePayload {
                project_id: target.project_id.clone(),
                card_id: action_id.clone(),
                destination,
                note: (!text.trim().is_empty()).then_some(text),
                position: None,
                expected_version: version,
            }),
            error,
        );
        moving.set(None);
    });
    let focus: NodeRef<leptos::html::Div> = NodeRef::new();
    Effect::new(move |_| {
        if let Some(element) = focus.get() {
            let _ = element.focus();
        }
    });
    view! { <div class="project-sheet-backdrop" role="dialog" aria-modal="true" aria-label=move || title.get()
        tabindex="-1" node_ref=focus on:keydown=move |event| { if event.key() == "Escape" { moving.set(None); } }
        on:click=move |_| moving.set(None)>
        <div class="project-sheet board-move-sheet" on:click=|event| event.stop_propagation()>
            <div class="board-header-actions"><h2>{move || title.get()}</h2>
                <Button label="Cancel" variant=ButtonVariant::Ghost on_click=Callback::new(move |_| moving.set(None)) />
            </div>
            <label class="board-note">"Note"<textarea aria-label="Note" rows="2" prop:value=move || note.get()
                on:input=move |event| note.set(event_target_value(&event)) /></label>
            <div class="project-sheet-list">
                {move || match board.get() {
                    Some(board) => move_options(&board, &id, action),
                    None => view! { <p role="alert">"Board is unavailable"</p> }.into_any(),
                }}
            </div>
        </div>
    </div> }
}

fn move_options(
    board: &BoardStatePayload,
    id: &BoardCardId,
    action: Callback<BoardDestination>,
) -> AnyView {
    let Some(card) = board.cards.iter().find(|card| &card.id == id) else {
        return view! { <p role="alert">"Card is no longer on this board"</p> }.into_any();
    };
    let can_nest = !board.cards.iter().any(
        |child| matches!(&child.location, BoardLocation::Parent { card_id } if card_id == &card.id),
    );
    let (current_lane, current_parent) = match &card.location {
        BoardLocation::Lane { lane_id, .. } => (Some(lane_id), None),
        BoardLocation::Parent { card_id } => (None, Some(card_id)),
    };
    let unnest_lane = match &card.location {
        BoardLocation::Lane { .. } => None,
        BoardLocation::Parent { card_id } => board
            .cards
            .iter()
            .find(|parent| &parent.id == card_id)
            .and_then(|parent| match &parent.location {
                BoardLocation::Lane { lane_id, .. } => board
                    .lanes
                    .iter()
                    .find(|lane| &lane.id == lane_id)
                    .map(|lane| lane.name.clone()),
                BoardLocation::Parent { .. } => None,
            }),
    };
    view! {
        {unnest_lane.map(|name| view! { <button class="project-sheet-row" on:click=move |_| action.run(BoardDestination::Lane { name: name.clone() })>"Un-nest"</button> })}
        <h3>"Lanes"</h3>
        {board.lanes.iter().filter(|lane| Some(&lane.id) != current_lane).map(|lane| { let name = lane.name.clone(); view! {
            <button class="project-sheet-row" on:click=move |_| action.run(BoardDestination::Lane { name: name.clone() })>{lane.name.clone()}</button>
        }}).collect_view()}
        {can_nest.then(|| view! { <h3>"Nest in"</h3>
            {board.cards.iter().filter(|parent| parent.id != card.id && Some(&parent.id) != current_parent && matches!(parent.location, BoardLocation::Lane { .. }))
                .map(|parent| { let id = parent.id.clone(); view! { <button class="project-sheet-row" on:click=move |_| action.run(BoardDestination::Parent { card_id: id.clone() })>{parent.title.clone()}</button> }}).collect_view()}
        })}
    }.into_any()
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::ConnectionStatus;
    use protocol::{Envelope, FrameKind, StreamPath};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        wasm_bindgen_futures::JsFuture::from(promise).await.unwrap();
    }

    /// A board opened while its host reconnects waits for the new connection,
    /// and a move that failed meanwhile stops being reported once it is live.
    #[wasm_bindgen_test]
    async fn board_opened_while_reconnecting_recovers_without_a_stale_error() {
        let host = LocalHostId("board-reconnect".into());
        let project_id = protocol::ProjectId("board-reconnect-project".into());
        let state = AppState::new();
        let connect = |status: ConnectionStatus, stream: &str| {
            let stream = StreamPath(stream.into());
            state.host_streams.update(|streams| {
                streams.insert(host.clone(), stream.clone());
            });
            state.bootstrapped_host_streams.update(|streams| {
                streams.insert(host.clone(), stream);
            });
            state.connection_statuses.update(|statuses| {
                statuses.insert(host.clone(), status);
            });
        };
        connect(ConnectionStatus::Connecting, "/host/board-lost");
        let card = BoardCard {
            id: BoardCardId("card".into()),
            agent_id: protocol::AgentId("agent".into()),
            session_id: None,
            retained: true,
            title: "Kept card".into(),
            location: BoardLocation::Lane {
                project_id: project_id.clone(),
                lane_id: BoardLaneId("Active".into()),
            },
            position: 0,
            version: 1,
            history: vec![],
        };
        state.boards.update(|boards| {
            boards.insert(
                (host.clone(), project_id.clone()),
                BoardStatePayload {
                    project_id: project_id.clone(),
                    version: 1,
                    customized: false,
                    live_agents: vec![],
                    lanes: ["Active", "Done"]
                        .into_iter()
                        .enumerate()
                        .map(|(position, name)| protocol::BoardLane {
                            id: BoardLaneId(name.into()),
                            name: name.into(),
                            position: position as u64,
                            instructions: None,
                            keep_working: false,
                        })
                        .collect(),
                    navigation: vec![protocol::BoardCardNavigation {
                        card_id: card.id.clone(),
                        target: BoardNavigationTarget::Unavailable,
                    }],
                    cards: vec![card],
                },
            );
        });
        let lost = crate::bridge::test_reject_sends();
        let container: HtmlElement = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("div")
            .unwrap()
            .unchecked_into();
        web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .body()
            .unwrap()
            .append_child(&container)
            .unwrap();
        let mounted = state.clone();
        let target = ActiveProjectRef {
            local_host_id: host.clone(),
            project_id,
        };
        let handle = leptos::mount::mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <ProjectBoard target=target /> }
        });
        let alert = || {
            container
                .query_selector("[role='alert']")
                .unwrap()
                .and_then(|alert| alert.text_content())
        };
        next_tick().await;
        next_tick().await;
        assert!(container.text_content().unwrap().contains("Kept card"));
        assert_eq!(
            alert(),
            None,
            "opening a board mid-reconnect must not fail against the lost connection"
        );

        container
            .query_selector("button[aria-label='Move Kept card']")
            .unwrap()
            .unwrap()
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        container
            .query_selector(".project-sheet-list button")
            .unwrap()
            .unwrap()
            .unchecked_into::<HtmlElement>()
            .click();
        next_tick().await;
        next_tick().await;
        assert!(alert().is_some(), "a move that was not sent is reported");

        drop(lost);
        let _live = crate::bridge::test_capture_sends();
        connect(ConnectionStatus::Connected, "/host/board-live");
        next_tick().await;
        next_tick().await;
        assert_eq!(alert(), None, "reconnecting removes the disconnected error");
        let reads = crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str::<Envelope>(line).unwrap())
            .filter(|frame| {
                frame.kind == FrameKind::BoardCommand
                    && frame.stream.0 == "/host/board-live"
                    && matches!(frame.parse_payload(), Ok(BoardCommandPayload::Read(_)))
            })
            .count();
        assert_eq!(reads, 1, "the new connection refreshes the open board");
        drop(handle);
        container.remove();
    }
}
