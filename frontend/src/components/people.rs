//! People on a host: the avatars that filter by person, the marks on other
//! people's chats, the assign dialog and Settings → People.

use leptos::prelude::*;
use protocol::{
    ChatRef, OwnerMark, PeopleFilter, Profile, ProfileColor, ProfileCommandPayload, ProfileId,
    ProfileViewUpdate, ProjectId,
};
use wasm_bindgen_futures::spawn_local;

use crate::components::agents_panel::{DerivedAgentState, collapsed_folders_on, status_label};
use crate::components::card_menu::{CardContextMenu, CardMenuPosition, open_card_menu_below};
use crate::components::header::report_user_error;
use crate::state::AppState;

fn avatar(profile: &Profile) -> impl IntoView + use<> {
    view! {
        <span class="person-avatar" aria-hidden="true" style:background-color=profile.color.hex()>
            {profile.initial()}
        </span>
    }
}

/// One avatar per person; clicking one shows only their chats and projects, and
/// clicking it again shows everyone. Renders nothing until this device joined a
/// person and somebody else uses the host too.
#[component]
pub fn PeopleFilterBar(#[prop(into)] host_id: Signal<String>) -> impl IntoView {
    let state = expect_context::<AppState>();
    let people = {
        let state = state.clone();
        Memo::new(move |_| {
            host_id.with(|host| state.with_profiles(host, |profiles| profiles.people().to_vec()))
        })
    };
    let shown = {
        let state = state.clone();
        Memo::new(move |_| {
            host_id
                .with(|host| state.with_profiles(host, |profiles| profiles.shown_person().cloned()))
        })
    };
    let state = StoredValue::new(state);
    view! {
        <Show when=move || people.with(|people| !people.is_empty())>
            <div class="people-filter" role="group" aria-label="People">
                <For each=move || people.get() key=|person| person.clone() let:person>
                    {
                        let id = person.id.clone();
                        let pressed = Memo::new(move |_| shown.with(|shown| shown.as_ref() == Some(&id)));
                        let id = person.id.clone();
                        let name = person.name.clone();
                        view! {
                            <button
                                type="button"
                                class="person-filter"
                                class:person-filter-off=move || shown.with(Option::is_some) && !pressed.get()
                                aria-label=person.name.clone()
                                aria-pressed=move || pressed.get().to_string()
                                title=move || if pressed.get() { "Show everyone".to_owned() } else { format!("Show only {name}") }
                                on:click=move |ev: web_sys::MouseEvent| {
                                    ev.stop_propagation();
                                    let people = if pressed.get_untracked() {
                                        PeopleFilter::Everyone
                                    } else {
                                        PeopleFilter::Person { profile_id: id.clone() }
                                    };
                                    state.with_value(|state| {
                                        state.change_view(&host_id.get_untracked(), ProfileViewUpdate::SetPeople { people });
                                    });
                                }
                                on:keydown=|ev: web_sys::KeyboardEvent| ev.stop_propagation()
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
/// circle when nobody owns it.
#[component]
pub fn ChatOwnerMark(
    host_id: String,
    #[prop(into)] owner: Signal<Option<ProfileId>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let mark = Memo::new(move |_| {
        owner.with(|owner| {
            state.with_profiles(&host_id, |profiles| {
                profiles.owner_mark(owner.as_ref()).map(|mark| match mark {
                    OwnerMark::Person(person) => Some(person.clone()),
                    OwnerMark::Unassigned => None,
                })
            })
        })
    });
    move || {
        mark.get().map(|person| match person {
            Some(person) => view! {
                <span class="chat-owner" title=person.name.clone()>
                    {avatar(&person)}
                    <span class="visually-hidden">{person.name.clone()}</span>
                </span>
            }
            .into_any(),
            None => view! {
                <span class="chat-owner" title="Unassigned">
                    <span class="person-avatar person-avatar-none" aria-hidden="true"></span>
                    <span class="visually-hidden">"Unassigned"</span>
                </span>
            }
            .into_any(),
        })
    }
}

/// A chat waiting for its owner is not waiting for you.
pub fn chat_status_label(
    state: &AppState,
    host_id: &str,
    owner: Option<&ProfileId>,
    derived: &DerivedAgentState,
) -> String {
    if *derived == DerivedAgentState::AwaitingUser
        && let Some(label) =
            state.with_profiles(host_id, |profiles| match profiles.owner_mark(owner) {
                Some(OwnerMark::Person(person)) => Some(format!("Waiting for {}", person.name)),
                Some(OwnerMark::Unassigned) | None => None,
            })
    {
        return label;
    }
    status_label(derived).to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssignTarget {
    Chat {
        host_id: String,
        chat: ChatRef,
        owner: Option<ProfileId>,
    },
    /// Every chat in a project that nobody owns yet.
    UnassignedChats {
        host_id: String,
        project_id: ProjectId,
    },
}

impl AssignTarget {
    fn host_id(&self) -> &str {
        match self {
            Self::Chat { host_id, .. } | Self::UnassignedChats { host_id, .. } => host_id,
        }
    }
}

/// The dialog behind every "Assign" menu item. Mounted once.
#[component]
pub fn AssignOwnerDialog() -> impl IntoView {
    let state = expect_context::<AppState>();
    let target = state.assigning_owner;
    move || {
        target.get().map(|assign| {
            let dialog = NodeRef::<leptos::html::Dialog>::new();
            Effect::new(move |_| {
                if let Some(element) = dialog.get()
                    && let Err(error) = element.show_modal()
                {
                    report_user_error(format!("Could not open Assign: {error:?}"));
                    target.set(None);
                }
            });
            let people = state.with_profiles(assign.host_id(), |profiles| profiles.people().to_vec());
            let (title, current, none) = match &assign {
                AssignTarget::Chat { owner, .. } => ("Assign chat", owner.clone(), true),
                AssignTarget::UnassignedChats { .. } => ("Assign unassigned chats", None, false),
            };
            let choose = {
                let state = state.clone();
                Callback::new(move |owner: Option<ProfileId>| {
                    let command = match (assign.clone(), owner) {
                        (AssignTarget::Chat { chat, .. }, owner) => {
                            ProfileCommandPayload::AssignChat { chat, owner }
                        }
                        (AssignTarget::UnassignedChats { project_id, .. }, Some(owner)) => {
                            ProfileCommandPayload::AssignUnassignedChats { project_id, owner }
                        }
                        (AssignTarget::UnassignedChats { .. }, None) => return,
                    };
                    state.profile_command(assign.host_id(), command);
                    target.set(None);
                })
            };
            let choice = move |person: Option<Profile>, current: &Option<ProfileId>| {
                let id = person.as_ref().map(|person| person.id.clone());
                let selected = none && *current == id;
                view! {
                    <button type="button" class="assign-choice" aria-pressed=selected.to_string()
                        autofocus=selected
                        on:click=move |_| choose.run(id.clone())>
                        {match &person {
                            Some(person) => avatar(person).into_any(),
                            None => view! { <span class="person-avatar person-avatar-none" aria-hidden="true"></span> }.into_any(),
                        }}
                        <span>{person.map_or_else(|| "Unassigned".to_owned(), |person| person.name)}</span>
                    </button>
                }
            };
            view! {
                <dialog class="pp-dialog pp-inventory assign-dialog" aria-label=title node_ref=dialog
                    on:close=move |_| target.set(None)>
                    <div class="pp-inventory-head"><h2>{title}</h2></div>
                    <div class="assign-choices">
                        {people.into_iter().map(|person| choice(Some(person), &current)).collect_view()}
                        {none.then(|| choice(None, &current))}
                    </div>
                    <div class="pp-dialog-foot">
                        <button type="button" class="pp-btn pp-btn-plain" on:click=move |_| target.set(None)>"Cancel"</button>
                    </div>
                </dialog>
            }
        })
    }
}

/// Settings → People, for the host the settings apply to.
#[component]
pub fn PeopleTab() -> impl IntoView {
    let state = expect_context::<AppState>();
    let host_id = {
        let selected = state.selected_host_id;
        Memo::new(move |_| selected.get().unwrap_or_default())
    };
    let snapshot = {
        let state = state.clone();
        Memo::new(move |_| host_id.with(|host| state.with_profiles(host, Clone::clone)))
    };
    let people = Memo::new(move |_| snapshot.with(|snapshot| snapshot.profiles.clone()));
    let own = Memo::new(move |_| {
        snapshot.with(|snapshot| {
            snapshot
                .membership
                .as_ref()
                .map(|own| own.profile_id.clone())
        })
    });
    let load_error = Memo::new(move |_| snapshot.with(|snapshot| snapshot.load_error.clone()));
    let state = StoredValue::new(state);
    let send = Callback::new(move |command: ProfileCommandPayload| {
        state.with_value(|state| state.profile_command(&host_id.get_untracked(), command));
    });

    let adding = RwSignal::new(false);
    let new_name = RwSignal::new(String::new());
    let name_input = NodeRef::<leptos::html::Input>::new();
    Effect::new(move |_| {
        if let Some(input) = name_input.get() {
            let _ = input.focus();
        }
    });
    let add = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        let name = new_name.get_untracked().trim().to_owned();
        if name.is_empty() {
            return;
        }
        send.run(ProfileCommandPayload::Create { name });
        new_name.set(String::new());
        adding.set(false);
    };
    let join = Callback::new(move |profile_id: ProfileId| {
        let device_view = state.with_value(|state| {
            let host_id = host_id.get_untracked();
            state.device_view(&host_id, collapsed_folders_on(&host_id))
        });
        send.run(ProfileCommandPayload::Join {
            profile_id,
            device_view,
        });
    });

    view! {
        <h2 class="settings-panel-title">"People"</h2>
        {move || load_error.get().map(|error| view! { <p class="people-error" role="alert">{error}</p> })}
        <div class="people-list">
            <For each=move || people.get() key=|person| person.clone() let:person>
                <PersonRow person own send join />
            </For>
        </div>
        <Show
            when=move || adding.get()
            fallback=move || view! {
                <button type="button" class="settings-btn" disabled=move || load_error.with(Option::is_some)
                    on:click=move |_| adding.set(true)>"Add person"</button>
            }
        >
            <form class="settings-input-row people-form" on:submit=add>
                <input class="settings-input" aria-label="Name" placeholder="Name" maxlength="40" node_ref=name_input
                    prop:value=move || new_name.get()
                    on:input=move |ev| new_name.set(event_target_value(&ev))
                    on:keydown=move |ev: web_sys::KeyboardEvent| if ev.key() == "Escape" {
                        ev.prevent_default();
                        ev.stop_propagation();
                        adding.set(false);
                    } />
                <button type="submit" class="settings-btn settings-btn-primary"
                    disabled=move || new_name.with(|name| name.trim().is_empty())>"Add"</button>
                <button type="button" class="settings-btn" on:click=move |_| adding.set(false)>"Cancel"</button>
            </form>
        </Show>
    }
}

#[component]
fn PersonRow(
    person: Profile,
    own: Memo<Option<ProfileId>>,
    send: Callback<ProfileCommandPayload>,
    join: Callback<ProfileId>,
) -> impl IntoView {
    let person = StoredValue::new(person);
    let editing = RwSignal::new(false);
    let name = RwSignal::new(person.with_value(|person| person.name.clone()));
    let color = RwSignal::new(person.with_value(|person| person.color));
    let menu: CardMenuPosition = RwSignal::new(None);
    let anchor = NodeRef::<leptos::html::Div>::new();
    let joined = Memo::new(move |_| {
        own.with(|own| person.with_value(|person| Some(&person.id) == own.as_ref()))
    });
    let save = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        send.run(ProfileCommandPayload::Update {
            profile_id: person.with_value(|person| person.id.clone()),
            name: name.get_untracked(),
            color: color.get_untracked(),
        });
        editing.set(false);
    };
    let edit = move |_| {
        menu.set(None);
        person.with_value(|person| {
            name.set(person.name.clone());
            color.set(person.color);
        });
        editing.set(true);
    };
    let delete = move |_| {
        menu.set(None);
        let person = person.get_value();
        spawn_local(async move {
            let message = format!(
                "Delete {}? Their chats stay and become unassigned, and their saved view is removed.",
                person.name
            );
            if crate::bridge::confirm_dialog("Delete person", &message).await {
                send.run(ProfileCommandPayload::Delete {
                    profile_id: person.id,
                });
            }
        });
    };
    view! {
        <div class="person-row" node_ref=anchor tabindex="-1">
            <Show
                when=move || editing.get()
                fallback=move || view! {
                    {person.with_value(avatar)}
                    <span class="person-name">{person.with_value(|person| person.name.clone())}</span>
                    <span class="person-devices">{person.with_value(|person| person.devices.join(" · "))}</span>
                    {move || if joined.get() {
                        view! {
                            <button type="button" class="settings-btn" on:click=move |_| send.run(ProfileCommandPayload::Leave)>
                                "Stop using on this device"
                            </button>
                        }.into_any()
                    } else {
                        view! {
                            <button type="button" class="settings-btn"
                                on:click=move |_| join.run(person.with_value(|person| person.id.clone()))>
                                "Use on this device"
                            </button>
                        }.into_any()
                    }}
                    <button type="button" class="settings-btn settings-icon-btn" aria-haspopup="menu"
                        aria-label=person.with_value(|person| format!("Actions for {}", person.name))
                        aria-expanded=move || menu.with(Option::is_some).to_string()
                        on:click=move |ev| open_card_menu_below(menu, &ev)>"⋯"</button>
                }
            >
                <form class="settings-input-row person-edit" on:submit=save>
                    <input class="settings-input" aria-label="Name" maxlength="40" autofocus
                        prop:value=move || name.get()
                        on:input=move |ev| name.set(event_target_value(&ev)) />
                    <div class="person-colors" role="radiogroup" aria-label="Color">
                        {ProfileColor::ALL.into_iter().map(|choice| view! {
                            <button type="button" class="person-color" role="radio" title=choice.label() aria-label=choice.label()
                                aria-checked=move || (color.get() == choice).to_string()
                                style:background-color=choice.hex()
                                on:click=move |_| color.set(choice)></button>
                        }).collect_view()}
                    </div>
                    <button type="submit" class="settings-btn settings-btn-primary"
                        disabled=move || name.with(|name| name.trim().is_empty())>"Save"</button>
                    <button type="button" class="settings-btn" on:click=move |_| editing.set(false)>"Cancel"</button>
                </form>
            </Show>
            <CardContextMenu menu label=person.with_value(|person| format!("Actions for {}", person.name)) anchor>
                <button type="button" class="context-menu-item" role="menuitem" on:click=edit>"Edit"</button>
                <button type="button" class="context-menu-item" role="menuitem" on:click=delete>"Delete"</button>
            </CardContextMenu>
        </div>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::components::agents_panel::AgentsPanel;
    use crate::state::AgentInfo;
    use crate::wasm_test_support::mount_to;
    use protocol::{
        AgentId, AgentOrigin, AgentOwnerChangedPayload, BackendKind, Envelope, FrameKind,
        ProfileMembership, ProfileView, ProfilesState, StreamPath,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::{Element, HtmlElement};

    wasm_bindgen_test_configure!(run_in_browser);

    const HOST: &str = "people-host";

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        if document.get_element_by_id("people-test-css").is_none() {
            let style = document.create_element("style").unwrap();
            style.set_id("people-test-css");
            style.set_text_content(Some(include_str!("../../styles.css")));
            document.head().unwrap().append_child(&style).unwrap();
        }
        let container = document.create_element("div").unwrap();
        container
            .set_attribute(
                "style",
                "position:fixed;inset:0 auto auto 0;width:600px;height:800px;overflow:auto;",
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

    fn id(name: &str) -> ProfileId {
        ProfileId(name.to_owned())
    }

    fn person(name: &str, color: ProfileColor) -> Profile {
        Profile {
            id: id(name),
            name: name.to_owned(),
            color,
            devices: Vec::new(),
        }
    }

    fn agent(name: &str, owner: Option<&str>) -> AgentInfo {
        AgentInfo {
            owner: owner.map(id),
            tyde_permissions: Default::default(),
            host_id: HOST.to_owned(),
            agent_id: AgentId(name.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            team_member_id: None,
            session_id: None,
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 1,
            instance_stream: StreamPath(format!("/agent/{name}/inst")),
            started: true,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: false,
        }
    }

    struct Host {
        state: AppState,
        seq: u64,
        people: ProfilesState,
    }

    impl Host {
        async fn send<T: serde::Serialize>(&mut self, kind: FrameKind, payload: &T) {
            crate::dispatch::dispatch_envelope(
                &self.state,
                HOST,
                Envelope::from_payload(
                    StreamPath(format!("/host/{HOST}")),
                    kind,
                    self.seq,
                    payload,
                )
                .unwrap(),
            );
            self.seq += 1;
            next_tick().await;
        }

        async fn publish(&mut self, change: impl FnOnce(&mut ProfilesState)) {
            change(&mut self.people);
            let people = self.people.clone();
            self.send(FrameKind::ProfilesState, &people).await;
        }

        async fn show(&mut self, people: PeopleFilter) {
            self.publish(|state| state.membership.as_mut().unwrap().view.people = people)
                .await;
        }

        /// The one command a click just sent to the host.
        async fn command(&self) -> ProfileCommandPayload {
            next_tick().await;
            let stream = self.state.host_stream_untracked(HOST).unwrap();
            crate::send::settle_stream(HOST, &stream).await;
            let frames: Vec<Envelope> = serde_json::from_str(
                &js_sys::eval("JSON.stringify(window.__people_frames.splice(0))")
                    .unwrap()
                    .as_string()
                    .unwrap(),
            )
            .unwrap();
            let [command] = &frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::ProfileCommand)
                .collect::<Vec<_>>()[..]
            else {
                panic!("one click sends one command");
            };
            command.parse_payload().unwrap()
        }
    }

    fn all(container: &HtmlElement, selector: &str) -> Vec<Element> {
        let nodes = container.query_selector_all(selector).unwrap();
        (0..nodes.length())
            .filter_map(|index| nodes.item(index)?.dyn_into().ok())
            .collect()
    }

    fn rows(container: &HtmlElement) -> Vec<String> {
        all(container, ".agent-card .agent-card-name")
            .iter()
            .map(|name| name.text_content().unwrap_or_default())
            .collect()
    }

    fn row(container: &HtmlElement, name: &str) -> Element {
        all(container, ".agent-card")
            .into_iter()
            .find(|row| row.text_content().unwrap_or_default().contains(name))
            .unwrap_or_else(|| panic!("no row named {name}"))
    }

    fn mark(container: &HtmlElement, name: &str) -> Option<String> {
        row(container, name)
            .query_selector("[title='Ben'], [title='Ana'], [title='Unassigned']")
            .unwrap()
            .and_then(|mark| mark.get_attribute("title"))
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

    #[wasm_bindgen_test]
    async fn people_change_nothing_until_this_device_joins_one() {
        js_sys::eval(
            r#"
            window.__people_frames = [];
            window.__TAURI__ = window.__TAURI__ || {};
            window.__TAURI__.core = window.__TAURI__.core || {};
            window.__TAURI__.core.invoke = (cmd, args) => {
                if (cmd === 'send_host_line') window.__people_frames.push(JSON.parse(args.line));
                return Promise.resolve();
            };
        "#,
        )
        .unwrap();
        let state = AppState::new();
        crate::dispatch::prime_host_for_tests(&state, HOST);
        state.host_streams.update(|streams| {
            streams.insert(HOST.to_owned(), StreamPath(format!("/host/{HOST}")));
        });
        state
            .configured_hosts
            .set(vec![crate::bridge::ConfiguredHost {
                id: HOST.to_owned(),
                label: "Shared host".to_owned(),
                transport: crate::bridge::HostTransportConfig::LocalEmbedded,
                auto_connect: true,
            }]);
        state.selected_host_id.set(Some(HOST.to_owned()));
        state.agents.set(vec![
            agent("Mine", Some("Ana")),
            agent("Theirs", Some("Ben")),
            agent("Loose", None),
        ]);
        state.agent_awaiting_user.update(|awaiting| {
            awaiting.insert(AgentId("Theirs".to_owned()));
        });
        let sidebar = make_container();
        let settings = make_container();
        settings
            .set_attribute(
                "style",
                "position:fixed;left:600px;top:0;width:600px;height:800px;",
            )
            .unwrap();
        let mounted = state.clone();
        let _sidebar = mount_to(sidebar.clone(), move || {
            provide_context(mounted.clone());
            view! { <AgentsPanel /><AssignOwnerDialog /> }
        });
        let mounted = state.clone();
        let _settings = mount_to(settings.clone(), move || {
            provide_context(mounted.clone());
            view! { <PeopleTab /> }
        });
        let mut host = Host {
            state,
            seq: 0,
            people: ProfilesState::default(),
        };
        next_tick().await;

        let untouched = |when: &str| {
            assert_eq!(rows(&sidebar).len(), 3, "{when}: every chat is listed");
            assert!(
                all(&sidebar, "[aria-label='People'] button").is_empty(),
                "{when}: no person filter"
            );
            for name in ["Mine", "Theirs", "Loose"] {
                assert_eq!(mark(&sidebar, name), None, "{when}: {name} has no mark");
            }
            assert!(
                row(&sidebar, "Theirs")
                    .text_content()
                    .unwrap_or_default()
                    .contains("Needs your answer"),
                "{when}: status is unchanged"
            );
        };
        untouched("without people");

        host.publish(|state| {
            state.profiles = vec![
                person("Ana", ProfileColor::Teal),
                person("Ben", ProfileColor::Purple),
            ];
        })
        .await;
        untouched("after others added people");

        click(&settings, "Use on this device");
        let ProfileCommandPayload::Join { profile_id, .. } = host.command().await else {
            panic!("Use on this device joins the person");
        };
        assert_eq!(profile_id, id("Ana"));
        untouched("until the host confirms");
        host.publish(|state| {
            state.membership = Some(ProfileMembership {
                profile_id: id("Ana"),
                view: ProfileView::default(),
            });
        })
        .await;
        assert_eq!(rows(&sidebar).len(), 3);
        assert_eq!(mark(&sidebar, "Mine"), None, "own chats look as before");
        assert_eq!(mark(&sidebar, "Theirs").as_deref(), Some("Ben"));
        assert_eq!(mark(&sidebar, "Loose").as_deref(), Some("Unassigned"));
        assert!(
            row(&sidebar, "Theirs")
                .text_content()
                .unwrap_or_default()
                .contains("Waiting for Ben"),
            "a chat waiting for Ben does not ask Ana"
        );
        let bounds = row(&sidebar, "Theirs").get_bounding_client_rect();
        let avatar = row(&sidebar, "Theirs")
            .query_selector("[title='Ben']")
            .unwrap()
            .unwrap()
            .get_bounding_client_rect();
        assert!(
            avatar.width() >= 16.0
                && avatar.right() <= bounds.right()
                && avatar.top() >= bounds.top()
                && avatar.bottom() <= bounds.bottom(),
            "the avatar sits inside its row"
        );

        click(&sidebar, "Ben");
        let person = |name: &str| PeopleFilter::Person {
            profile_id: id(name),
        };
        assert_eq!(
            host.command().await,
            ProfileCommandPayload::SetView {
                update: ProfileViewUpdate::SetPeople {
                    people: person("Ben")
                }
            }
        );
        host.show(person("Ben")).await;
        assert_eq!(rows(&sidebar), ["Theirs"]);
        click(&sidebar, "Ben");
        assert_eq!(
            host.command().await,
            ProfileCommandPayload::SetView {
                update: ProfileViewUpdate::SetPeople {
                    people: PeopleFilter::Everyone
                }
            },
            "the same avatar shows everyone again"
        );
        host.show(PeopleFilter::Everyone).await;

        row(&sidebar, "Loose")
            .query_selector("[aria-haspopup='menu']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        click(&sidebar, "Assign…");
        next_tick().await;
        let choice = all(&sidebar, "dialog[open] button")
            .into_iter()
            .find(|choice| choice.text_content().unwrap_or_default().ends_with("Ben"))
            .expect("the dialog offers Ben");
        choice.dyn_into::<HtmlElement>().unwrap().click();
        assert_eq!(
            host.command().await,
            ProfileCommandPayload::AssignChat {
                chat: ChatRef::Agent {
                    agent_id: AgentId("Loose".to_owned())
                },
                owner: Some(id("Ben")),
            }
        );
        host.send(
            FrameKind::AgentOwnerChanged,
            &AgentOwnerChangedPayload {
                agent_id: AgentId("Loose".to_owned()),
                owner: Some(id("Ben")),
            },
        )
        .await;
        assert_eq!(mark(&sidebar, "Loose").as_deref(), Some("Ben"));

        host.send(
            FrameKind::AgentOwnerChanged,
            &AgentOwnerChangedPayload {
                agent_id: AgentId("Mine".to_owned()),
                owner: Some(id("Ben")),
            },
        )
        .await;
        host.show(person("Ana")).await;
        assert!(rows(&sidebar).is_empty(), "Ana has no chats left");
        click(&sidebar, "Ana");
        assert_eq!(
            host.command().await,
            ProfileCommandPayload::SetView {
                update: ProfileViewUpdate::SetPeople {
                    people: PeopleFilter::Everyone
                }
            },
            "a person with nothing to list still leaves the way back"
        );

        host.show(person("Ben")).await;
        click(&settings, "Stop using on this device");
        assert_eq!(host.command().await, ProfileCommandPayload::Leave);
        host.publish(|state| state.membership = None).await;
        untouched("after leaving");
        sidebar.remove();
        settings.remove();
    }
}
