//! People on the active host: the avatars that filter by person, the marks on
//! other people's chats, and Settings → People.

use leptos::prelude::*;
use protocol::{
    ChatRef, OwnerMark, PeopleFilter, Profile, ProfileCommandPayload, ProfileId, ProfileViewUpdate,
    ProjectId,
};

use super::ui::{Button, ButtonVariant};
use crate::state::{ActiveAgentRef, AppState, LocalHostId, ProjectInfo};

fn avatar(profile: &Profile) -> impl IntoView + use<> {
    view! {
        <span class="person-avatar" aria-hidden="true" style:background-color=profile.color.hex()>
            {profile.initial()}
        </span>
    }
}

fn active_profiles<T: Default>(
    state: &AppState,
    read: impl FnOnce(&protocol::ProfilesState) -> T,
) -> T {
    state
        .active_local_host_id
        .get()
        .map(|host| state.with_profiles(&host, read))
        .unwrap_or_default()
}

/// One avatar per person; tapping one shows only their chats and projects, and
/// tapping it again shows everyone. Renders nothing until this phone joined a
/// person and somebody else uses the host too.
#[component]
pub fn PeopleFilterBar() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let people = {
        let state = state.clone();
        Memo::new(move |_| active_profiles(&state, |profiles| profiles.people().to_vec()))
    };
    let shown = {
        let state = state.clone();
        Memo::new(move |_| active_profiles(&state, |profiles| profiles.shown_person().cloned()))
    };
    let state = StoredValue::new(state);
    view! {
        <Show when=move || people.with(|people| !people.is_empty())>
            <div class="people-filter" role="group" aria-label="People" data-mobile-test="people-filter">
                <For each=move || people.get() key=|person| person.clone() let:person>
                    {
                        let id = person.id.clone();
                        let pressed = Memo::new(move |_| shown.with(|shown| shown.as_ref() == Some(&id)));
                        let id = person.id.clone();
                        view! {
                            <button
                                type="button"
                                class="person-filter"
                                class:person-filter-off=move || shown.with(Option::is_some) && !pressed.get()
                                aria-label=person.name.clone()
                                aria-pressed=move || pressed.get().to_string()
                                on:click=move |_| {
                                    let people = if pressed.get_untracked() {
                                        PeopleFilter::Everyone
                                    } else {
                                        PeopleFilter::Person { profile_id: id.clone() }
                                    };
                                    state.with_value(|state| {
                                        if let Some(host) = state.active_local_host_id.get_untracked() {
                                            state.change_view(&host, ProfileViewUpdate::SetPeople { people });
                                        }
                                    });
                                }
                            >
                                {avatar(&person)}
                            </button>
                        }
                    }
                </For>
            </div>
        </Show>
    }
}

/// Marks a chat that is not this person's: its owner's avatar, or an empty
/// circle when nobody owns it. Reads the profiles when called.
pub fn owner_mark(
    state: &AppState,
    host: &LocalHostId,
    owner: Option<&ProfileId>,
) -> Option<AnyView> {
    state.with_profiles(host, |profiles| {
        profiles.owner_mark(owner).map(|mark| match mark {
            OwnerMark::Person(person) => view! {
                <span class="chat-owner" role="img" aria-label=person.name.clone()>{avatar(person)}</span>
            }
            .into_any(),
            OwnerMark::Unassigned => view! {
                <span class="chat-owner" role="img" aria-label="Unassigned">
                    <span class="person-avatar person-avatar-none"></span>
                </span>
            }
            .into_any(),
        })
    })
}

/// Who a chat belongs to, once this phone tells people apart.
#[component]
pub fn OwnerField(chat: Signal<Option<ActiveAgentRef>>) -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let field = {
        let state = state.clone();
        Memo::new(move |_| {
            let chat = chat.get()?;
            let owner = state.agents.with(|agents| {
                agents
                    .iter()
                    .find(|agent| agent.agent_ref() == chat.as_agent_ref())
                    .filter(|agent| crate::profiles::can_be_assigned(agent))
                    .map(|agent| agent.owner.clone())
            })?;
            let people =
                state.with_profiles(&chat.local_host_id, |profiles| profiles.people().to_vec());
            (!people.is_empty()).then_some((chat, owner, people))
        })
    };
    move || {
        field.get().map(|(chat, owner, people)| {
            let state = state.clone();
            let selected = owner
                .filter(|owner| people.iter().any(|person| &person.id == owner))
                .map(|owner| owner.0)
                .unwrap_or_default();
            let value = selected.clone();
            view! {
                <label class="chat-owner-field">
                    <span>"Person"</span>
                    <select class="settings-select" data-mobile-test="chat-owner"
                        prop:value=value
                        on:change=move |event| {
                            let picked = event_target_value(&event);
                            state.profile_command(&chat.local_host_id, ProfileCommandPayload::AssignChat {
                                chat: ChatRef::Agent { agent_id: chat.agent_id.clone() },
                                owner: (!picked.is_empty()).then_some(ProfileId(picked)),
                            });
                        }>
                        <option value="" selected=selected.is_empty()>"Unassigned"</option>
                        {people.into_iter().map(|person| view! {
                            <option value=person.id.0.clone() selected=person.id.0 == selected>{person.name}</option>
                        }).collect_view()}
                    </select>
                </label>
            }
        })
    }
}

/// Buttons in the filter menu that bring back projects this person hid.
#[component]
pub fn HiddenProjects() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    move || {
        let host = state.active_local_host_id.get()?;
        let hidden: Vec<ProjectInfo> = state.projects.with(|projects| {
            state.with_profiles(&host, |profiles| {
                projects
                    .iter()
                    .filter(|info| {
                        info.local_host_id == host
                            && !info.project.is_workbench()
                            && profiles.hides_project(&info.project)
                    })
                    .cloned()
                    .collect()
            })
        });
        Some(
            hidden
                .into_iter()
                .map(|info| {
                    let state = state.clone();
                    view! {
                        <button type="button" class="agents-filter-option agents-filter-action"
                            data-mobile-test="show-project"
                            on:click=move |_| state.change_view(&info.local_host_id, ProfileViewUpdate::SetProjectHidden {
                                project_id: info.project.id.clone(),
                                hidden: false,
                            })>
                            {format!("Show {}", info.project.name)}
                        </button>
                    }
                })
                .collect_view(),
        )
    }
}

/// Hides or shows one project for the person this phone joined.
#[component]
pub fn HideProjectOption(host: LocalHostId, project_id: ProjectId) -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let hidden = {
        let state = state.clone();
        let host = host.clone();
        let project_id = project_id.clone();
        Memo::new(move |_| {
            state.with_profiles(&host, |profiles| {
                profiles
                    .view()
                    .map(|view| view.hidden_projects.contains(&project_id))
            })
        })
    };
    move || {
        hidden.get().map(|hidden| {
            let state = state.clone();
            let host = host.clone();
            let project_id = project_id.clone();
            view! {
                <button type="button" class="agents-filter-option agents-filter-action"
                    data-mobile-test="board-hide-project"
                    on:click=move |_| state.change_view(&host, ProfileViewUpdate::SetProjectHidden {
                        project_id: project_id.clone(),
                        hidden: !hidden,
                    })>
                    {if hidden { "Show project" } else { "Hide project" }}
                </button>
            }
        })
    }
}

/// Settings → People for the active host.
#[component]
pub fn PeopleSection() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let snapshot = {
        let state = state.clone();
        Memo::new(move |_| active_profiles(&state, |profiles| Some(profiles.clone())))
    };
    let people = Memo::new(move |_| {
        snapshot
            .with(|snapshot| snapshot.as_ref().map(|snapshot| snapshot.profiles.clone()))
            .unwrap_or_default()
    });
    let own = Memo::new(move |_| {
        snapshot.with(|snapshot| Some(snapshot.as_ref()?.membership.as_ref()?.profile_id.clone()))
    });
    let load_error =
        Memo::new(move |_| snapshot.with(|snapshot| snapshot.as_ref()?.load_error.clone()));
    let has_host = Memo::new(move |_| snapshot.with(Option::is_some));
    let state = StoredValue::new(state);
    let send = Callback::new(move |command: ProfileCommandPayload| {
        state.with_value(|state| {
            if let Some(host) = state.active_local_host_id.get_untracked() {
                state.profile_command(&host, command);
            }
        });
    });
    let join = Callback::new(move |profile_id: ProfileId| {
        state.with_value(|state| {
            if let Some(host) = state.active_local_host_id.get_untracked() {
                let sidebar = match super::agents_view::own_sidebar_preferences() {
                    Ok(sidebar) => sidebar,
                    Err(error) => {
                        super::agents_view::report_lane_storage_error(
                            state,
                            format!("Could not join. Pick your lanes in the Agents filters and try again: {error}"),
                        );
                        return;
                    }
                };
                let device_view = state.device_view(&host, sidebar);
                state.profile_command(
                    &host,
                    ProfileCommandPayload::Join {
                        profile_id,
                        device_view,
                    },
                );
            }
        });
    });
    let new_name = RwSignal::new(String::new());
    let add = move |event: web_sys::SubmitEvent| {
        event.prevent_default();
        let name = new_name.get_untracked().trim().to_owned();
        if !name.is_empty() {
            send.run(ProfileCommandPayload::Create { name });
            new_name.set(String::new());
        }
    };
    view! {
        <Show when=move || has_host.get()>
            <section class="settings-section" data-mobile-test="settings-people">
                <h2 class="settings-section-title">"People"</h2>
                <div class="settings-group">
                    {move || load_error.get().map(|error| view! { <p class="settings-error" role="alert">{error}</p> })}
                    <For each=move || people.get() key=|person| person.clone() let:person>
                        {
                            let id = person.id.clone();
                            let joined = Memo::new(move |_| own.with(|own| own.as_ref() == Some(&id)));
                            let id = StoredValue::new(person.id.clone());
                            view! {
                                <div class="settings-row person-row" data-mobile-test="person-row">
                                    {avatar(&person)}
                                    <span class="person-text">
                                        <span class="settings-label">{person.name.clone()}</span>
                                        {(!person.devices.is_empty()).then(|| view! {
                                            <span class="person-devices">{person.devices.join(" · ")}</span>
                                        })}
                                    </span>
                                    {move || if joined.get() {
                                        view! {
                                            <Button label="Stop using" variant=ButtonVariant::Secondary
                                                data_mobile_test="person-leave"
                                                on_click=Callback::new(move |()| send.run(ProfileCommandPayload::Leave)) />
                                        }.into_any()
                                    } else {
                                        view! {
                                            <Button label="Use here" variant=ButtonVariant::Secondary
                                                data_mobile_test="person-join"
                                                on_click=Callback::new(move |()| join.run(id.get_value())) />
                                        }.into_any()
                                    }}
                                </div>
                            }
                        }
                    </For>
                    <form class="settings-row person-add" on:submit=add>
                        <input class="settings-select" aria-label="Name" placeholder="Name" maxlength="40"
                            autocomplete="off" data-mobile-test="person-name"
                            prop:value=move || new_name.get()
                            on:input=move |event| new_name.set(event_target_value(&event)) />
                        <button type="submit" class="ui-button ui-button-secondary"
                            data-mobile-test="person-add"
                            disabled=move || load_error.with(Option::is_some) || new_name.with(|name| name.trim().is_empty())>
                            "Add person"
                        </button>
                    </form>
                </div>
            </section>
        </Show>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::components::{AgentsView, HomeView, SessionsView};
    use crate::state::{AgentInfo, AgentRef, SessionInfo};
    use leptos::mount::mount_to;
    use protocol::{
        AgentId, AgentOrigin, AgentOwnerChangedPayload, BackendKind, Envelope, FrameKind,
        ProfileColor, ProfileMembership, ProfileView, ProfilesState, Project, ProjectPeople,
        ProjectSource, SessionId, SessionSummary, StreamPath,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::{Element, HtmlElement};

    wasm_bindgen_test_configure!(run_in_browser);

    fn host_id() -> LocalHostId {
        LocalHostId("people-phone-host".to_owned())
    }

    fn stream() -> StreamPath {
        StreamPath(format!("/host/{}", host_id().0))
    }

    fn id(name: &str) -> ProfileId {
        ProfileId(name.to_owned())
    }

    fn agent(name: &str, project: &str, owner: Option<&str>) -> AgentInfo {
        AgentInfo {
            owner: owner.map(id),
            local_host_id: host_id(),
            agent_id: AgentId(name.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: Some(ProjectId(project.to_owned())),
            parent_agent_id: None,
            session_id: None,
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath(format!("/agent/{name}")),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }
    }

    fn session(name: &str, owner: Option<&str>) -> SessionInfo {
        SessionInfo {
            local_host_id: host_id(),
            summary: SessionSummary {
                owner: owner.map(id),
                id: SessionId(name.to_owned()),
                backend_kind: BackendKind::Claude,
                launch_profile_id: None,
                workspace_roots: Vec::new(),
                project_id: None,
                alias: Some(name.to_owned()),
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

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn all(container: &HtmlElement, selector: &str) -> Vec<Element> {
        let nodes = container.query_selector_all(selector).unwrap();
        (0..nodes.length())
            .filter_map(|index| nodes.item(index)?.dyn_into().ok())
            .collect()
    }

    fn text(container: &HtmlElement) -> String {
        container.text_content().unwrap_or_default()
    }

    fn click(container: &HtmlElement, label: &str) {
        all(container, "button")
            .into_iter()
            .find(|button| {
                button.text_content().unwrap_or_default().trim() == label
                    || button.get_attribute("aria-label").as_deref() == Some(label)
            })
            .unwrap_or_else(|| panic!("no button labelled {label}"))
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
    }

    fn commands() -> Vec<ProfileCommandPayload> {
        crate::bridge::test_sent_lines()
            .iter()
            .filter_map(|line| serde_json::from_str::<Envelope>(line).ok())
            .filter(|frame| frame.kind == FrameKind::ProfileCommand)
            .map(|frame| frame.parse_payload().unwrap())
            .collect()
    }

    async fn mount(state: &AppState, view: fn() -> AnyView) -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        let container = container.dyn_into::<HtmlElement>().unwrap();
        container.style().set_property("width", "390px").unwrap();
        let state = state.clone();
        mount_to(container.clone(), move || {
            provide_context(state);
            view()
        })
        .forget();
        next_tick().await;
        container
    }

    #[wasm_bindgen_test]
    async fn people_reach_every_list_only_after_this_phone_joins_one() {
        crate::components::test_styles::ensure_styles_loaded();
        let _guard = crate::bridge::test_capture_sends();
        let host = host_id();
        let state = AppState::new();
        crate::dispatch::prime_host_for_tests(&state, &host);
        state.active_local_host_id.set(Some(host.clone()));
        state.projects.set(
            ["Alpha", "Bravo"]
                .map(|name| ProjectInfo {
                    local_host_id: host.clone(),
                    project: Project {
                        id: ProjectId(name.to_owned()),
                        name: name.to_owned(),
                        sort_order: 0,
                        source: ProjectSource::Standalone { roots: vec![] },
                    },
                })
                .to_vec(),
        );
        state.agents.set(vec![
            agent("Mine", "Alpha", Some("Ana")),
            agent("Theirs", "Bravo", Some("Ben")),
            agent("Loose", "Alpha", None),
        ]);
        state.agent_awaiting_user.update(|awaiting| {
            awaiting.insert(AgentRef {
                local_host_id: host.clone(),
                agent_id: AgentId("Theirs".to_owned()),
            });
        });
        state.sessions.set(vec![
            session("Old mine", Some("Ana")),
            session("Old theirs", Some("Ben")),
        ]);
        let agents = mount(&state, || view! { <AgentsView /> }.into_any()).await;
        let home = mount(&state, || view! { <HomeView /> }.into_any()).await;
        let history = mount(&state, || view! { <SessionsView /> }.into_any()).await;
        let settings = mount(&state, || view! { <PeopleSection /> }.into_any()).await;
        let mut seq = 0;
        let mut send = |kind, payload: serde_json::Value| {
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                Envelope {
                    stream: stream(),
                    kind,
                    seq,
                    payload,
                },
            );
            seq += 1;
        };
        let untouched = |when: &str| {
            for name in ["Mine", "Theirs", "Loose", "Needs your answer"] {
                assert!(text(&agents).contains(name), "{when}: Agents shows {name}");
            }
            assert!(text(&home).contains("Alpha") && text(&home).contains("Bravo"));
            assert!(text(&history).contains("Old mine") && text(&history).contains("Old theirs"));
            for screen in [&agents, &home, &history] {
                assert!(
                    all(screen, "[aria-label='People'], [aria-label='Unassigned']").is_empty(),
                    "{when}: no people on any list"
                );
            }
        };
        untouched("without people");

        let mut people = ProfilesState {
            profiles: ["Ana", "Ben"]
                .map(|name| Profile {
                    id: id(name),
                    name: name.to_owned(),
                    color: ProfileColor::Blue,
                    devices: vec![format!("{name}'s laptop")],
                })
                .to_vec(),
            project_people: vec![
                ProjectPeople {
                    project_id: ProjectId("Alpha".to_owned()),
                    people: vec![id("Ana")],
                },
                ProjectPeople {
                    project_id: ProjectId("Bravo".to_owned()),
                    people: vec![id("Ben")],
                },
            ],
            ..Default::default()
        };
        send(
            FrameKind::ProfilesState,
            serde_json::to_value(&people).unwrap(),
        );
        next_tick().await;
        untouched("after others added people");
        assert!(text(&settings).contains("Ben's laptop"));

        click(&settings, "Use here");
        next_tick().await;
        assert!(
            matches!(&commands()[..], [ProfileCommandPayload::Join { profile_id, .. }] if *profile_id == id("Ana"))
        );
        people.membership = Some(ProfileMembership {
            profile_id: id("Ana"),
            view: ProfileView::default(),
        });
        send(
            FrameKind::ProfilesState,
            serde_json::to_value(&people).unwrap(),
        );
        next_tick().await;
        assert!(
            text(&agents).contains("Waiting for Ben")
                && !text(&agents).contains("Needs your answer"),
            "a chat waiting for Ben does not ask Ana"
        );
        assert_eq!(all(&agents, "[role='img'][aria-label='Ben']").len(), 1);
        assert_eq!(
            all(&agents, "[role='img'][aria-label='Unassigned']").len(),
            1
        );
        for (screen, controls) in [(&agents, 2), (&home, 2), (&history, 2), (&settings, 4)] {
            let targets = all(
                screen,
                "[aria-label='People'] button, [data-mobile-test='settings-people'] :is(button, input)",
            );
            assert_eq!(targets.len(), controls);
            for target in targets {
                let rect = target.get_bounding_client_rect();
                assert!(
                    rect.width() >= 44.0 && rect.height() >= 44.0,
                    "every person control is a full touch target, got {}x{}",
                    rect.width(),
                    rect.height()
                );
            }
        }

        click(&agents, "Ben");
        next_tick().await;
        let ben = PeopleFilter::Person {
            profile_id: id("Ben"),
        };
        assert_eq!(
            commands().last(),
            Some(&ProfileCommandPayload::SetView {
                update: ProfileViewUpdate::SetPeople {
                    people: ben.clone()
                }
            })
        );
        people.membership.as_mut().unwrap().view.people = ben;
        send(
            FrameKind::ProfilesState,
            serde_json::to_value(&people).unwrap(),
        );
        next_tick().await;
        for (screen, shown, filtered) in [
            (&agents, "Theirs", ["Mine", "Loose"]),
            (&home, "Bravo", ["Alpha", "Mine"]),
            (&history, "Old theirs", ["Old mine", "Mine"]),
        ] {
            assert!(text(screen).contains(shown));
            assert!(filtered.iter().all(|name| !text(screen).contains(name)));
            assert_eq!(
                all(screen, "[aria-label='People'] [aria-pressed='true']").len(),
                1,
                "every screen says who it is filtered to"
            );
        }
        send(
            FrameKind::AgentOwnerChanged,
            serde_json::to_value(AgentOwnerChangedPayload {
                agent_id: AgentId("Theirs".to_owned()),
                owner: Some(id("Ana")),
            })
            .unwrap(),
        );
        next_tick().await;
        assert!(
            text(&agents).contains("No agents for Ben"),
            "a reassigned chat leaves the previous person's list"
        );
        assert!(
            !all(&agents, "[aria-label='People'] button").is_empty(),
            "an empty list still offers everyone"
        );

        click(&settings, "Stop using");
        next_tick().await;
        assert_eq!(commands().last(), Some(&ProfileCommandPayload::Leave));
        people.membership = None;
        send(
            FrameKind::ProfilesState,
            serde_json::to_value(&people).unwrap(),
        );
        next_tick().await;
        untouched("after leaving");
        for container in [agents, home, history, settings] {
            container.remove();
        }
    }
}
