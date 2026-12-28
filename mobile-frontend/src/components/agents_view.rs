use std::collections::{HashMap, HashSet};

use crate::components::people::{HiddenProjects, PeopleFilterBar, owner_mark};
use crate::components::swarms_view::{LegacyTeams, SwarmsView};
use crate::components::ui::{
    Button, ButtonSize, ButtonVariant, Card, EmptyState, Pill, PillTone, Spinner, StatusDot,
    StatusTone,
};
use crate::profiles::{awaiting_label, can_be_assigned};
use crate::state::{
    ActiveAgentRef, ActiveProjectRef, AgentInfo, AgentRef, AppState, LocalHostId, MobileShellError,
    ProjectInfo,
};
use leptos::prelude::*;
use protocol::{
    AgentControlStatus, AgentId, AgentOrigin, AgentsSidebarPreferences, ProfileViewUpdate,
    ProjectId, Swarm, SwarmId, SwarmLifecycle, SwarmMemberState,
};
use wasm_bindgen::JsCast;

const STORAGE_HIDE_SUB_AGENTS: &str = "tyde-mobile-agents-hide-sub-agents";
const STORAGE_SHOW_WORKBENCHES: &str = "tyde-mobile-agents-show-workbenches";
const STORAGE_HIDDEN_LANES: &str = "tyde-mobile-agents-hidden-lanes";
const BOOL_TRUE: &str = "true";
const BOOL_FALSE: &str = "false";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentsSegment {
    Agents,
    Swarms,
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn bool_to_str(value: bool) -> &'static str {
    if value { BOOL_TRUE } else { BOOL_FALSE }
}

fn bool_from_str(value: &str) -> Option<bool> {
    match value {
        BOOL_TRUE => Some(true),
        BOOL_FALSE => Some(false),
        _ => None,
    }
}

pub(crate) fn persist_bool_pref(key: &str, value: bool) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(key, bool_to_str(value));
    }
}

pub(crate) fn restore_bool_pref(key: &str, default: bool) -> bool {
    let Some(storage) = local_storage() else {
        return default;
    };
    match storage.get_item(key) {
        Ok(Some(raw)) => match bool_from_str(&raw) {
            Some(value) => value,
            None => {
                log::warn!(
                    "unrecognized agents preference {key} in localStorage: {raw:?}; resetting to default"
                );
                persist_bool_pref(key, default);
                default
            }
        },
        Ok(None) => {
            persist_bool_pref(key, default);
            default
        }
        Err(error) => {
            log::warn!("failed to read agents preference {key} from localStorage: {error:?}");
            default
        }
    }
}

fn persist_hidden_lanes(lanes: &[String]) -> Result<(), String> {
    let raw = serde_json::to_string(lanes).map_err(|error| error.to_string())?;
    local_storage()
        .ok_or("storage is unavailable")?
        .set_item(STORAGE_HIDDEN_LANES, &raw)
        .map_err(|error| format!("{error:?}"))
}

fn restore_hidden_lanes() -> Result<Vec<String>, String> {
    let saved = local_storage()
        .ok_or("storage is unavailable")?
        .get_item(STORAGE_HIDDEN_LANES)
        .map_err(|error| format!("{error:?}"))?;
    saved.map_or(Ok(Vec::new()), |raw| {
        serde_json::from_str(&raw).map_err(|error| error.to_string())
    })
}

pub(crate) fn report_lane_storage_error(state: &AppState, message: String) {
    log::error!("{message}");
    state.mobile_shell_error.set(Some(MobileShellError {
        code: protocol::MobileAccessErrorCode::Internal,
        message,
    }));
}

/// This phone's own list switches, used wherever it joined nobody.
pub(crate) fn own_sidebar_preferences() -> Result<AgentsSidebarPreferences, String> {
    Ok(AgentsSidebarPreferences {
        hidden_lanes: restore_hidden_lanes()?,
        ..own_bool_preferences()
    })
}

fn own_bool_preferences() -> AgentsSidebarPreferences {
    AgentsSidebarPreferences {
        hide_sub_agents: restore_bool_pref(STORAGE_HIDE_SUB_AGENTS, true),
        show_workbenches: restore_bool_pref(STORAGE_SHOW_WORKBENCHES, false),
        ..Default::default()
    }
}

/// Per-host agent list. Status dots carry semantic labels so screen
/// readers (and color-blind users) get the same information sighted
/// users get from color. Empty state guides a first-time user to
/// spawn a chat.
///
/// The segmented control toggles between Agents and Swarms — Swarms
/// share the same host context, so it's natural to colocate them
/// rather than spend a sixth bottom-nav tab.
#[component]
pub fn AgentsView() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let segment: RwSignal<AgentsSegment> = RwSignal::new(AgentsSegment::Agents);
    let own_sidebar = RwSignal::new(own_sidebar_preferences().unwrap_or_else(|error| {
        report_lane_storage_error(
            &state,
            format!("Could not read which lanes are hidden, so all are shown: {error}"),
        );
        own_bool_preferences()
    }));
    // A person's switches travel with them; without one the phone keeps its own.
    let sidebar = {
        let state = state.clone();
        Memo::new(move |_| {
            state
                .active_local_host_id
                .get()
                .and_then(|host| {
                    state.with_profiles(&host, |profiles| {
                        profiles.view().map(|view| view.sidebar.clone())
                    })
                })
                .unwrap_or_else(|| own_sidebar.get())
        })
    };
    let save_sidebar = {
        let state = state.clone();
        Callback::new(move |next: AgentsSidebarPreferences| {
            let joined = state
                .active_local_host_id
                .get_untracked()
                .filter(|host| untrack(|| state.joined_host(host)));
            match joined {
                Some(host) => {
                    state.change_view(&host, ProfileViewUpdate::SetSidebar { sidebar: next })
                }
                None => {
                    if next.hidden_lanes
                        != own_sidebar.with_untracked(|own| own.hidden_lanes.clone())
                        && let Err(error) = persist_hidden_lanes(&next.hidden_lanes)
                    {
                        report_lane_storage_error(
                            &state,
                            format!("Could not save which lanes are hidden: {error}"),
                        );
                    }
                    persist_bool_pref(STORAGE_HIDE_SUB_AGENTS, next.hide_sub_agents);
                    persist_bool_pref(STORAGE_SHOW_WORKBENCHES, next.show_workbenches);
                    own_sidebar.set(next);
                }
            }
        })
    };
    let search = RwSignal::new(String::new());
    let collapsed_parents: RwSignal<HashSet<AgentId>> = RwSignal::new(HashSet::new());
    let selected_swarm = RwSignal::new(None::<(LocalHostId, SwarmId)>);
    let open_swarm = Callback::new(move |target: (LocalHostId, SwarmId)| {
        selected_swarm.set(Some(target));
        segment.set(AgentsSegment::Swarms);
    });

    let swarm_state = state.clone();
    let has_swarms = Memo::new(move |_| {
        swarm_state.active_local_host_id.get().is_some_and(|host| {
            swarm_state
                .swarms_by_host
                .with(|hosts| hosts.get(&host).is_some_and(|swarms| !swarms.is_empty()))
        })
    });
    Effect::new(move |_| {
        if !has_swarms.get() {
            segment.set(AgentsSegment::Agents);
            selected_swarm.set(None);
        }
    });

    let on_new_chat = crate::components::new_chat_callback(&state);
    let rail_state = state.clone();
    let rail_owned = Signal::derive(move || crate::native::activity_rail_owned(&rail_state));
    view! {
        <div class="view agents-view" data-mobile-test="agents-view">
            <div class="shell-header tws-header">
            <header class="view-header">
                <h1 class="view-title">{move || if segment.get() == AgentsSegment::Swarms { "Swarms" } else { "Agents" }}</h1>
                <Show when=move || segment.get() == AgentsSegment::Agents>
                <Show when=move || !rail_owned.get()>
                <Button
                    label="New chat"
                    variant=ButtonVariant::Primary
                    size=ButtonSize::Compact
                    data_mobile_test="agents-new-chat"
                    on_click=on_new_chat
                />
                </Show>
                {(!crate::native::is_native()).then(|| view! {
                    <PeopleFilterBar />
                    <AgentFilters sidebar save_sidebar />
                })}
                </Show>
            </header>
            {crate::native::is_native().then(|| view! {
                <div class="search-bar native-agents-tools" hidden=move || segment.get() != AgentsSegment::Agents>
                    <input type="search" placeholder="Filter agents" aria-label="Filter agents"
                        autocapitalize="none" autocomplete="off" spellcheck="false"
                        data-mobile-test="agents-search" prop:value=move || search.get()
                        on:input=move |event| search.set(event_target_value(&event)) />
                    <PeopleFilterBar />
                    <AgentFilters sidebar save_sidebar />
                </div>
            })}
            <Show when=move || has_swarms.get()>
            <div class="agents-segmented" role="tablist" aria-label="Agents and swarms" data-mobile-test="agents-segmented">
                {
                    let on_agents = move |_| segment.set(AgentsSegment::Agents);
                    let on_swarms = move |_| segment.set(AgentsSegment::Swarms);
                    view! {
                        <button
                            type="button"
                            class="agents-segmented-button"
                            class:active=move || segment.get() == AgentsSegment::Agents
                            role="tab"
                            aria-selected=move || (segment.get() == AgentsSegment::Agents).to_string()
                            data-mobile-test="agents-segment-agents"
                            on:click=on_agents
                        >
                            "Agents"
                        </button>
                        <button
                            type="button"
                            class="agents-segmented-button"
                            class:active=move || segment.get() == AgentsSegment::Swarms
                            role="tab"
                            aria-selected=move || (segment.get() == AgentsSegment::Swarms).to_string()
                            data-mobile-test="agents-segment-swarms"
                            on:click=on_swarms
                        >
                            "Swarms"
                        </button>
                    }
                }
            </div>
            </Show>
            </div>
            <div class="view-body">
                <div class="shell-flow">
                {move || {
                    if segment.get() == AgentsSegment::Swarms {
                        return view! { <SwarmsView selected=selected_swarm /> }.into_any();
                    }
                    view! {
                        <AgentRestorationNotice />
                        {render_agents_body(&state, sidebar, collapsed_parents, open_swarm, search)}
                        <Show when=move || !has_swarms.get()>
                            <LegacyTeams />
                        </Show>
                    }
                    .into_any()
                }}
                </div>
            </div>
        </div>
    }
}

#[component]
pub(super) fn FilterIcon() -> impl IntoView {
    view! {
        <svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true" fill="none"
            stroke="currentColor" stroke-width="2" stroke-linecap="round">
            <path d="M4 7h16M7 12h10M10 17h4" />
        </svg>
    }
}

#[component]
pub(super) fn FilterPopover(
    open: RwSignal<bool>,
    label: &'static str,
    group_label: &'static str,
    test_toggle: &'static str,
    test_popover: &'static str,
    #[prop(optional)] active: Signal<bool>,
    children: ChildrenFn,
) -> impl IntoView {
    let trigger = NodeRef::<leptos::html::Button>::new();
    let menu: NodeRef<leptos::html::Div> = NodeRef::new();
    let outside_press = window_event_listener(leptos::ev::pointerdown, move |event| {
        if !open.get_untracked() {
            return;
        }
        let inside = menu.get_untracked().is_some_and(|menu| {
            event
                .target()
                .and_then(|target| target.dyn_into::<web_sys::Node>().ok())
                .is_some_and(|target| menu.contains(Some(&target)))
        });
        if !inside {
            open.set(false);
        }
    });
    on_cleanup(move || outside_press.remove());
    view! {
        <div class="agents-filter-menu" node_ref=menu on:keydown=move |event| {
            if event.key() == "Escape" && open.get_untracked() {
                event.stop_propagation();
                open.set(false);
                if let Some(button) = trigger.get_untracked() {
                    let _ = button.focus();
                }
            }
        }>
            <button
                type="button"
                class="agents-filter-toggle"
                class:filter-applied=move || active.get()
                node_ref=trigger
                aria-label=label
                aria-expanded=move || open.get().to_string()
                data-mobile-test=test_toggle
                on:click=move |_| open.update(|open| *open = !*open)
            >
                <FilterIcon />
            </button>
            <Show when=move || open.get()>
                <div class="agents-filter-popover" role="group" aria-label=group_label
                    data-mobile-test=test_popover>
                    {children()}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn AgentFilters(
    sidebar: Memo<AgentsSidebarPreferences>,
    save_sidebar: Callback<AgentsSidebarPreferences>,
) -> impl IntoView {
    let toggle_sub_agents = move |event| {
        save_sidebar.run(AgentsSidebarPreferences {
            hide_sub_agents: !event_target_checked(&event),
            ..sidebar.get_untracked()
        });
    };
    let toggle_workbenches = move |event| {
        save_sidebar.run(AgentsSidebarPreferences {
            show_workbenches: event_target_checked(&event),
            ..sidebar.get_untracked()
        });
    };
    let state = expect_context::<AppState>();
    let error_state = state.clone();
    let lanes_error = Memo::new(move |_| {
        error_state.active_local_host_id.get().and_then(|host| {
            error_state
                .agent_lanes_by_host
                .with(|hosts| hosts.get(&host).and_then(|lanes| lanes.error.clone()))
        })
    });
    // A hidden lane stays listed when no agent uses it, so it can be shown again.
    let lanes = Memo::new(move |_| {
        let mut lanes = state
            .active_local_host_id
            .get()
            .and_then(|host| {
                state
                    .agent_lanes_by_host
                    .with(|hosts| hosts.get(&host).map(|lanes| lanes.lanes.clone()))
            })
            .unwrap_or_default();
        sidebar.with(|sidebar| {
            for lane in &sidebar.hidden_lanes {
                if !lanes.contains(lane) {
                    lanes.push(lane.clone());
                }
            }
        });
        lanes
    });
    let toggle_lane = Callback::new(move |(lane, shown): (String, bool)| {
        let mut next = sidebar.get_untracked();
        next.set_lane_shown(&lane, shown);
        save_sidebar.run(next);
    });
    let lanes_hidden =
        Signal::derive(move || sidebar.with(|sidebar| !sidebar.hidden_lanes.is_empty()));
    view! {
        <FilterPopover open=RwSignal::new(false) active=lanes_hidden label="Filters" group_label="Agent filters"
            test_toggle="agents-filter-toggle" test_popover="agents-filter-popover">
            <label class="agents-filter-option">
                <span>"Sub-agents"</span>
                <input type="checkbox" aria-label="Show sub-agents"
                    data-mobile-test="agents-filter-sub-agents"
                    prop:checked=move || !sidebar.with(|sidebar| sidebar.hide_sub_agents)
                    on:change=toggle_sub_agents />
            </label>
            <label class="agents-filter-option">
                <span>"Workbenches"</span>
                <input type="checkbox" aria-label="Show workbenches"
                    data-mobile-test="agents-filter-workbenches"
                    prop:checked=move || sidebar.with(|sidebar| sidebar.show_workbenches)
                    on:change=toggle_workbenches />
            </label>
            <Show when=move || lanes_error.with(Option::is_some) || lanes.with(|lanes| !lanes.is_empty())>
                <div class="agents-filter-lanes" role="group" aria-labelledby="agents-filter-lanes-title">
                    <div class="agents-filter-heading" id="agents-filter-lanes-title">"Lanes"</div>
                    {move || lanes_error.get().map(|error| view! {
                        <div class="agents-filter-error" role="alert">{format!("Lanes could not be read: {error}")}</div>
                    })}
                    <For each=move || lanes.get() key=|lane| lane.clone() let:lane>
                        {
                            let hidden_name = lane.clone();
                            let toggled = lane.clone();
                            view! {
                                <label class="agents-filter-option">
                                    <span>{lane.clone()}</span>
                                    <input type="checkbox" aria-label=lane
                                        prop:checked=move || sidebar.with(|sidebar| !sidebar.hidden_lanes.contains(&hidden_name))
                                        on:change=move |event| toggle_lane.run((toggled.clone(), event_target_checked(&event))) />
                                </label>
                            }
                        }
                    </For>
                </div>
            </Show>
            <HiddenProjects />
        </FilterPopover>
    }
}

fn restored_agent_label(agent: &protocol::RestoredAgentRef) -> String {
    match agent {
        protocol::RestoredAgentRef::Session {
            session_id, name, ..
        } => name
            .clone()
            .unwrap_or_else(|| format!("session {}", session_id.0)),
        protocol::RestoredAgentRef::StartupReservation { agent_id, name } => {
            name.clone().unwrap_or_else(|| format!("agent {agent_id}"))
        }
    }
}

fn restoration_failure_text(failure: &protocol::AgentRestorationFailure) -> String {
    let reason = match &failure.reason {
        protocol::AgentRestorationFailureReason::ReconstructFailed { message } => message.clone(),
        protocol::AgentRestorationFailureReason::ParentNotRestored => {
            "its parent agent was not restored".to_owned()
        }
    };
    let mut text = format!("{}: {reason}.", restored_agent_label(&failure.agent));
    if !failure.skipped.is_empty() {
        let skipped = failure
            .skipped
            .iter()
            .map(restored_agent_label)
            .collect::<Vec<_>>()
            .join(", ");
        text.push_str(&format!(" Also not restored: {skipped}."));
    }
    text.push_str(match failure.retry {
        protocol::AgentRestorationRetry::NextLaunch => " Restore will be retried on next launch.",
        protocol::AgentRestorationRetry::Abandoned => " It will not be restored.",
    });
    text
}

#[component]
fn AgentRestorationNotice() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    move || {
        let host = state.active_local_host_id.get()?;
        let failures = state
            .agent_restoration_failures_by_host
            .with(|map| map.get(&host).cloned())?;
        Some(view! {
            <div
                class="agent-restoration-notice"
                role="alert"
                data-mobile-test="agent-restoration-notice"
            >
                <p class="agent-restoration-notice-title">
                    "Some open agents could not be restored."
                </p>
                <ul class="agent-restoration-notice-list">
                    {failures
                        .iter()
                        .map(|failure| view! { <li>{restoration_failure_text(failure)}</li> })
                        .collect_view()}
                </ul>
            </div>
        })
    }
}

/// Swarm members and every agent they own belong to the Swarms segment,
/// which lists the members and opens their conversations. `agents` is one
/// host's list.
fn swarm_owned_agents(agents: &[AgentInfo]) -> HashSet<AgentId> {
    let by_id: HashMap<&AgentId, &AgentInfo> = agents
        .iter()
        .map(|agent| (&agent.agent_id, agent))
        .collect();
    agents
        .iter()
        .filter(|agent| {
            let mut current = Some(*agent);
            for _ in 0..=agents.len() {
                let Some(agent) = current else {
                    return false;
                };
                if agent.origin == AgentOrigin::SwarmMember {
                    return true;
                }
                current = agent
                    .parent_agent_id
                    .as_ref()
                    .and_then(|parent_id| by_id.get(parent_id).copied());
            }
            false
        })
        .map(|agent| agent.agent_id.clone())
        .collect()
}

fn group_agents(agents: Vec<AgentInfo>) -> Vec<(AgentInfo, Vec<AgentInfo>)> {
    let visible_ids: HashSet<AgentId> = agents.iter().map(|agent| agent.agent_id.clone()).collect();
    let mut children_by_parent: HashMap<AgentId, Vec<AgentInfo>> = HashMap::new();
    let mut top_level = Vec::new();
    let mut orphans = Vec::new();

    for agent in agents {
        match &agent.parent_agent_id {
            Some(parent_id) if visible_ids.contains(parent_id) => {
                children_by_parent
                    .entry(parent_id.clone())
                    .or_default()
                    .push(agent);
            }
            Some(_) => orphans.push(agent),
            None => top_level.push(agent),
        }
    }

    let mut grouped = Vec::with_capacity(top_level.len() + orphans.len());
    for parent in top_level {
        let children = children_by_parent
            .remove(&parent.agent_id)
            .unwrap_or_default();
        grouped.push((parent, children));
    }
    for orphan in orphans {
        grouped.push((orphan, Vec::new()));
    }
    grouped
}

/// One project's worth of the agent list: the heading the user reads and the
/// parent/child groups filed under it.
struct ProjectSection {
    target: Option<ActiveProjectRef>,
    label: String,
    swarms: Vec<Swarm>,
    groups: Vec<(AgentInfo, Vec<AgentInfo>)>,
}

/// File the host's agents under the project each one was spawned in, in the
/// order the project list itself is in, with unscoped agents last under
/// "No project".
///
/// Desktop has had this in its agents sidebar since it had a sidebar; mobile
/// rendered one flat list, so a phone with agents across four repositories gave
/// no way to tell which was which. `AgentInfo::project_id` was already on the
/// wire — nothing read it.
///
/// A project id an agent carries that the project list does not know about
/// still gets a section, keyed by the raw id: dropping those agents on the
/// floor would hide running work.
///
/// Unless `show_workbenches` is set, work in a workbench is filed under the
/// project the workbench was cut from.
fn project_sections(
    agents: Vec<AgentInfo>,
    swarms: Vec<Swarm>,
    projects: &[ProjectInfo],
    show_workbenches: bool,
) -> Vec<ProjectSection> {
    let by_id: HashMap<&ProjectId, &ProjectInfo> = projects
        .iter()
        .map(|info| (&info.project.id, info))
        .collect();
    let parents: HashMap<&ProjectId, &ProjectId> = projects
        .iter()
        .filter_map(|info| Some((&info.project.id, info.project.parent_project_id()?)))
        .collect();
    let section_key = |id: &ProjectId| -> ProjectId {
        if show_workbenches {
            return id.clone();
        }
        let mut current = id;
        for _ in 0..=parents.len() {
            match parents.get(current) {
                Some(parent) => current = parent,
                None => break,
            }
        }
        current.clone()
    };

    let mut order: Vec<Option<ProjectId>> = projects
        .iter()
        .filter(|info| show_workbenches || info.project.parent_project_id().is_none())
        .map(|info| Some(info.project.id.clone()))
        .collect();
    let swarm_projects = swarms
        .iter()
        .map(|swarm| Some(section_key(&swarm.constraints.project_id)));
    let agent_projects = agents
        .iter()
        .map(|agent| agent.project_id.as_ref().map(section_key));
    for key in swarm_projects.chain(agent_projects) {
        if key.is_some() && !order.contains(&key) {
            order.push(key);
        }
    }
    // Unscoped agents read as the leftovers of the list, not its headline.
    order.push(None);

    let mut by_project: HashMap<Option<ProjectId>, Vec<AgentInfo>> = HashMap::new();
    for agent in agents {
        by_project
            .entry(agent.project_id.as_ref().map(section_key))
            .or_default()
            .push(agent);
    }
    let mut swarms_by_project: HashMap<Option<ProjectId>, Vec<Swarm>> = HashMap::new();
    for swarm in swarms {
        swarms_by_project
            .entry(Some(section_key(&swarm.constraints.project_id)))
            .or_default()
            .push(swarm);
    }

    order
        .into_iter()
        .filter_map(|project_id| {
            let members = by_project.remove(&project_id).unwrap_or_default();
            let swarms = swarms_by_project.remove(&project_id).unwrap_or_default();
            if members.is_empty() && swarms.is_empty() {
                return None;
            }
            let info = project_id.as_ref().and_then(|id| by_id.get(id));
            let label = match (info, project_id) {
                (Some(info), _) => info.project.name.clone(),
                (None, Some(id)) => id.0,
                (None, None) => "No project".to_owned(),
            };
            Some(ProjectSection {
                target: info.map(|info| ActiveProjectRef {
                    local_host_id: info.local_host_id.clone(),
                    project_id: info.project.id.clone(),
                }),
                label,
                swarms,
                groups: group_agents(members),
            })
        })
        .collect()
}

fn render_agents_body(
    state: &AppState,
    sidebar: Memo<AgentsSidebarPreferences>,
    collapsed_parents: RwSignal<HashSet<AgentId>>,
    open_swarm: Callback<(LocalHostId, SwarmId)>,
    search: RwSignal<String>,
) -> AnyView {
    let state = state.clone();
    view! {
        <div data-mobile-test="agents-body">
            {move || {
                    let active_host = state.active_local_host_id.get();
                    let agents: Vec<_> = state
                        .agents
                        .get()
                        .into_iter()
                        .filter(|a| {
                            active_host
                                .as_ref()
                                .is_some_and(|h| a.local_host_id == *h)
                        })
                        .collect();
                    let swarm_owned = swarm_owned_agents(&agents);
                    let agents: Vec<_> = agents
                        .into_iter()
                        .filter(|agent| !swarm_owned.contains(&agent.agent_id) && state.shows_agent(agent))
                        .collect();
                    let mut swarms: Vec<Swarm> = active_host
                        .as_ref()
                        .and_then(|host| {
                            state
                                .swarms_by_host
                                .with(|by_host| by_host.get(host).map(|swarms| {
                                    let shown = state.with_profiles(host, |profiles| profiles.shows_chat_of(None));
                                    swarms
                                        .values()
                                        .filter(|swarm| {
                                            shown && !state.hides_project_id(host, &swarm.constraints.project_id)
                                        })
                                        .cloned()
                                        .collect()
                                }))
                        })
                        .unwrap_or_default();
                    swarms.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.0.cmp(&b.id.0)));

                    if agents.is_empty() && swarms.is_empty() {
                        // The agent list arrives in the host snapshot. While the
                        // host is connecting and that snapshot hasn't landed,
                        // show a spinner rather than the "no agents" empty state
                        // — which would otherwise flash as if nothing is running.
                        if state.host_snapshot_pending() {
                            return view! {
                                <div class="view-loading" data-mobile-test="agents-loading">
                                    <Spinner
                                        large=true
                                        aria_label="Loading agents".to_string()
                                        data_mobile_test="agents-loading-spinner"
                                    />
                                </div>
                            }.into_any();
                        }
                        if let Some(name) = state.shown_person_name() {
                            return view! {
                                <EmptyState title=format!("No agents for {name}") data_mobile_test="agents-person-empty" />
                            }.into_any();
                        }
                        let on_cta = crate::components::new_chat_callback(&state);
                        return view! {
                            <EmptyState
                                title="No agents running"
                                icon="\u{1F916}"
                                cta_label="Start a chat"
                                cta_test="agents-empty-cta"
                                on_cta=on_cta
                                data_mobile_test="agents-empty"
                            />
                        }.into_any();
                    }

                    let visible_agents: Vec<_> = sidebar.with(|sidebar| {
                        state.agent_lanes_by_host.with(|hosts| {
                            agents
                                .into_iter()
                                .filter(|agent| {
                                    !(sidebar.hide_sub_agents && agent.parent_agent_id.is_some())
                                        && !hosts.get(&agent.local_host_id).is_some_and(|lanes| {
                                            lanes.hides(&sidebar.hidden_lanes, &agent.agent_id)
                                        })
                                })
                                .collect()
                        })
                    });
                    if visible_agents.is_empty() && swarms.is_empty() {
                        return view! { <EmptyState title="No agents match your filters" data_mobile_test="agents-filtered-empty" /> }.into_any();
                    }
                    let projects: Vec<ProjectInfo> = active_host
                        .as_ref()
                        .map(|host| {
                            let mut projects: Vec<ProjectInfo> = state
                                .projects
                                .get()
                                .into_iter()
                                .filter(|info| info.local_host_id == *host)
                                .collect();
                            state.sort_projects(&mut projects);
                            projects
                        })
                        .unwrap_or_default();
                    let mut sections = project_sections(visible_agents, swarms, &projects, sidebar.with(|sidebar| sidebar.show_workbenches));
                    let query = search.get().trim().to_lowercase();
                    if !query.is_empty() {
                        for section in &mut sections {
                            if section.label.to_lowercase().contains(&query) {
                                continue;
                            }
                            section.groups.retain(|(parent, children)| {
                                parent.name.to_lowercase().contains(&query)
                                    || children.iter().any(|child| child.name.to_lowercase().contains(&query))
                            });
                            section.swarms.retain(|swarm| swarm.name.to_lowercase().contains(&query));
                        }
                        sections.retain(|section| !section.groups.is_empty() || !section.swarms.is_empty());
                        if sections.is_empty() {
                            return view! { <EmptyState title="No matching agents" data_mobile_test="agents-search-empty" /> }.into_any();
                        }
                    }

                    view! {
                        <div>
                            <div class="agent-list" data-mobile-test="agents-list">
                                {sections.into_iter().map(|section| {
                                    let agent_count = section.swarms.len()
                                        + section.groups.iter()
                                            .map(|(_, children)| 1 + children.len())
                                            .sum::<usize>();
                                    let label = section.label;
                                    let aria_label = format!("{label} agents");
                                    let heading = match section.target {
                                        Some(target) => {
                                            let state = state.clone();
                                            view! {
                                                <button type="button" class="agent-project-name agent-project-link"
                                                    on:click=move |_| state.open_project_board(target.clone())>{label}</button>
                                            }.into_any()
                                        }
                                        None => view! { <span class="agent-project-name">{label}</span> }.into_any(),
                                    };
                                    let swarm_rows = section.swarms.into_iter().map(|swarm| {
                                        swarm_row(active_host.clone(), swarm, open_swarm)
                                    }).collect::<Vec<_>>();
                                    let rows = section.groups.into_iter().map(|(parent, children)| {
                                        let parent_id = parent.agent_id.clone();
                                        let child_count = children.len();
                                        let parent_row = agent_row(
                                            &state,
                                            parent,
                                            false,
                                            child_count,
                                            collapsed_parents,
                                        );
                                        let children_visible = !collapsed_parents.with(|collapsed| collapsed.contains(&parent_id));
                                        view! {
                                            <div class="agent-row-group" data-mobile-test="agent-row-group">
                                                {parent_row}
                                                {if children_visible {
                                                    children.into_iter().map(|child| {
                                                        agent_row(&state, child, true, 0, collapsed_parents)
                                                    }).collect::<Vec<_>>().into_any()
                                                } else {
                                                    view! { <div></div> }.into_any()
                                                }}
                                            </div>
                                        }
                                    }).collect::<Vec<_>>();
                                    view! {
                                        <section
                                            class="agent-project-section"
                                            data-mobile-test="agent-project-section"
                                            aria-label=aria_label
                                        >
                                            <h2 class="agent-project-heading" data-mobile-test="agent-project-heading">
                                                {heading}
                                                <span class="agent-project-count">{agent_count.to_string()}</span>
                                            </h2>
                                            {swarm_rows}
                                            {rows}
                                        </section>
                                    }
                                }).collect::<Vec<_>>()}
                            </div>
                        </div>
                    }.into_any()
                }}
        </div>
    }.into_any()
}

fn swarm_working_count(swarm: &Swarm) -> usize {
    swarm
        .members
        .iter()
        .filter(|member| {
            member.state == SwarmMemberState::Live
                && member.runtime_status == Some(AgentControlStatus::Thinking)
        })
        .count()
}

/// One row standing in for a swarm's hidden members. The lifecycle wins when
/// it stops the swarm from working; otherwise any working member makes the
/// whole swarm working.
fn swarm_row(
    host: Option<LocalHostId>,
    swarm: Swarm,
    open_swarm: Callback<(LocalHostId, SwarmId)>,
) -> AnyView {
    let working = swarm_working_count(&swarm);
    let members = swarm
        .members
        .iter()
        .filter(|member| member.state != SwarmMemberState::Retired)
        .count();
    let (status, tone, pill) = match swarm.lifecycle {
        SwarmLifecycle::Pausing => ("Pausing", StatusTone::Muted, PillTone::Neutral),
        SwarmLifecycle::Paused => ("Paused", StatusTone::Muted, PillTone::Neutral),
        SwarmLifecycle::AttentionRequired => {
            ("Needs attention", StatusTone::Pending, PillTone::Warning)
        }
        SwarmLifecycle::Running | SwarmLifecycle::Transitioning if working > 0 => {
            ("Working", StatusTone::Active, PillTone::Accent)
        }
        SwarmLifecycle::Running | SwarmLifecycle::Transitioning => {
            ("Idle", StatusTone::Online, PillTone::Success)
        }
    };
    let counts = format!(
        "{members} agent{} · {working} working",
        if members == 1 { "" } else { "s" }
    );
    let name = swarm.name.clone();
    let swarm_id = swarm.id.clone();
    let on_click = Callback::new(move |_: ()| {
        if let Some(host) = host.clone() {
            open_swarm.run((host, swarm_id.clone()));
        }
    });
    view! {
        <div class="agent-row-group" data-mobile-test="agent-swarm-row">
            <Card
                data_mobile_test="agent-swarm-open"
                interactive=true
                dense=true
                on_click=on_click
                aria_label=format!("Open swarm {name}")
            >
                <div class="list-row list-row-flush">
                    <StatusDot label=status.to_string() tone=tone />
                    <div class="list-row-primary">
                        <div class="list-row-title">{format!("Swarm: {name}")}</div>
                        <div class="list-row-subtitle">
                            <Pill
                                label=status.to_string()
                                tone=pill
                                data_mobile_test="agent-swarm-status"
                            />
                            <span style="margin-left: var(--space-2);">{counts}</span>
                        </div>
                    </div>
                    <span class="list-row-chevron" aria-hidden="true">"\u{203A}"</span>
                </div>
            </Card>
        </div>
    }
    .into_any()
}

fn agent_row(
    state: &AppState,
    agent: AgentInfo,
    indent: bool,
    child_count: usize,
    collapsed_parents: RwSignal<HashSet<AgentId>>,
) -> AnyView {
    let agent_id = agent.agent_id.clone();
    let host_id = agent.local_host_id.clone();
    let name = agent.name.clone();
    let backend = format!("{:?}", agent.backend_kind);
    let is_active = agent.started && agent.fatal_error.is_none();
    let has_error = agent.fatal_error.is_some();
    let error_msg = agent.fatal_error.clone().unwrap_or_default();
    let is_sub = agent.parent_agent_id.is_some();
    let agent_ref = AgentRef {
        local_host_id: host_id.clone(),
        agent_id: agent_id.clone(),
    };
    let turn_active = state
        .agent_turn_active
        .with(|m| m.get(&agent_ref).copied().unwrap_or(false));

    let awaiting_user = is_active
        && state
            .agent_awaiting_user
            .with(|agents| agents.contains(&agent_ref));
    let background_work = is_active
        && state
            .agents_with_background_work
            .with(|agents| agents.contains(&agent_ref));
    let tone = if has_error {
        StatusTone::Error
    } else if awaiting_user {
        StatusTone::Pending
    } else if turn_active {
        StatusTone::Active
    } else if background_work {
        StatusTone::Pending
    } else if is_active {
        StatusTone::Online
    } else {
        StatusTone::Muted
    };
    let awaiting = awaiting_label(state, &host_id, agent.owner.as_ref());
    let status_label = if has_error {
        "Error"
    } else if awaiting_user {
        awaiting.as_str()
    } else if turn_active {
        "Thinking"
    } else if background_work {
        "⧗ Background work"
    } else if is_active {
        "Idle"
    } else {
        "Stopped"
    }
    .to_owned();

    // A bare colored dot makes the user pick the one state they're hunting
    // for out of a column of near-identical glyphs. Pair it with a readable
    // pill so every row spells its status out; Idle gets the Success tone so
    // "which agents can I kick forward" pops on a scan.
    let status_pill_tone = if has_error {
        PillTone::Error
    } else if awaiting_user {
        PillTone::Warning
    } else if turn_active {
        PillTone::Accent
    } else if background_work {
        PillTone::Warning
    } else if is_active {
        PillTone::Success
    } else {
        PillTone::Neutral
    };

    let test_selector: &'static str = if has_error {
        "agent-row-error"
    } else if awaiting_user {
        "agent-row-awaiting-user"
    } else if turn_active {
        "agent-row-active"
    } else if background_work {
        "agent-row-background"
    } else if is_active {
        "agent-row-idle"
    } else {
        "agent-row-stopped"
    };

    let state_for_click = state.clone();
    let host_id_click = host_id.clone();
    let agent_id_click = agent_id.clone();
    let on_click = Callback::new(move |_: ()| {
        state_for_click.open_agent_chat(ActiveAgentRef {
            local_host_id: host_id_click.clone(),
            agent_id: agent_id_click.clone(),
        });
    });

    let selected_state = state.clone();
    let selected_agent = agent_ref.clone();
    let selected = move || {
        (crate::native::is_native()
            && crate::native::chat_visible(&selected_state)
            && selected_state
                .active_agent
                .get()
                .is_some_and(|active| active.as_agent_ref() == selected_agent))
        .then_some("page")
    };
    // A sub-agent belongs to whoever owns the chat above it.
    let mark = (!is_sub && can_be_assigned(&agent))
        .then(|| owner_mark(state, &host_id, agent.owner.as_ref()))
        .flatten();
    let row_class = if indent {
        "list-row list-row-flush agent-child-row"
    } else {
        "list-row list-row-flush"
    };

    view! {
        <Card
            data_mobile_test=test_selector
            interactive=true
            dense=true
            on_click=on_click
            aria_label=format!("Open chat with {name}")
        >
            <div class=row_class aria-current=selected>
                <StatusDot
                    label=status_label.to_string()
                    tone=tone
                    data_mobile_test="agent-row-status"
                />
                <div class="list-row-primary">
                    <div class="list-row-title">
                        {name}
                    </div>
                    <div class="list-row-subtitle">
                        <Pill
                            label=status_label.to_string()
                            tone=status_pill_tone
                            data_mobile_test="agent-row-status-label"
                        />
                        <span style="margin-left: var(--space-2);">{backend}</span>
                        {is_sub.then(|| {
                            view! {
                                <span style="margin-left: var(--space-2);">
                                    <Pill
                                        label="Sub-agent".to_string()
                                        tone=PillTone::Neutral
                                    />
                                </span>
                            }
                        })}
                    </div>
                    <Show when=move || has_error>
                        <div
                            class="agent-card-error"
                            data-mobile-test="agent-row-error-msg"
                        >
                            {error_msg.clone()}
                        </div>
                    </Show>
                </div>
                {mark}
                {(child_count > 0).then(|| {
                    let agent_id_for_toggle = agent_id.clone();
                    let agent_id_for_icon = agent_id.clone();
                    let agent_id_for_expanded = agent_id.clone();
                    let on_toggle = move |ev: web_sys::MouseEvent| {
                        ev.stop_propagation();
                        let id = agent_id_for_toggle.clone();
                        collapsed_parents.update(|collapsed| {
                            if collapsed.contains(&id) {
                                collapsed.remove(&id);
                            } else {
                                collapsed.insert(id);
                            }
                        });
                    };
                    view! {
                        <span class="agent-child-controls" data-mobile-test="agent-child-controls">
                            <span class="agent-child-count-badge" data-mobile-test="agent-child-count">
                                {child_count}
                            </span>
                            <button
                                type="button"
                                class="agent-child-collapse"
                                aria-label="Toggle sub-agents"
                                aria-expanded=move || (!collapsed_parents.with(|collapsed| collapsed.contains(&agent_id_for_expanded))).to_string()
                                data-mobile-test="agent-child-collapse"
                                on:click=on_toggle
                                on:keydown=|ev: web_sys::KeyboardEvent| ev.stop_propagation()
                            >
                                {move || if collapsed_parents.with(|collapsed| collapsed.contains(&agent_id_for_icon)) {
                                    "\u{25B6}"
                                } else {
                                    "\u{25BE}"
                                }}
                            </button>
                        </span>
                    }
                })}
                <span class="list-row-chevron" aria-hidden="true">"\u{203A}"</span>
            </div>
        </Card>
    }.into_any()
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{AgentInfo, AppState, ConnectionStatus, LocalHostId};
    use leptos::mount::mount_to;
    use protocol::{AgentId, AgentOrigin, BackendKind, StreamPath};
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

    fn test_storage() -> web_sys::Storage {
        web_sys::window()
            .unwrap()
            .local_storage()
            .unwrap()
            .expect("localStorage")
    }

    fn set_hide_sub_agents_pref(hidden: bool) {
        test_storage()
            .set_item(STORAGE_HIDE_SUB_AGENTS, bool_to_str(hidden))
            .expect("set hide sub-agents preference");
    }

    fn clear_hide_sub_agents_pref() {
        test_storage()
            .remove_item(STORAGE_HIDE_SUB_AGENTS)
            .expect("remove hide sub-agents preference");
    }

    fn fixture(host: &LocalHostId, id: &str, name: &str, fatal: Option<&str>) -> AgentInfo {
        AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: AgentId(id.to_owned()),
            name: name.to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath(format!("/agent/{id}")),
            started: fatal.is_none(),
            fatal_error: fatal.map(String::from),
            review_recipient: false,
        }
    }

    fn child_fixture(host: &LocalHostId, id: &str, name: &str, parent_id: &str) -> AgentInfo {
        let mut agent = fixture(host, id, name, None);
        agent.parent_agent_id = Some(AgentId(parent_id.to_owned()));
        agent
    }

    #[wasm_bindgen_test]
    async fn agents_has_no_projects_navigation() {
        let container = make_container();
        let _handle = mount_to(container.clone(), move || {
            provide_context(AppState::new());
            view! { <AgentsView /> }
        });
        next_tick().await;
        let buttons = container.query_selector_all("button").unwrap();
        for index in 0..buttons.length() {
            assert_ne!(
                buttons
                    .item(index)
                    .unwrap()
                    .text_content()
                    .unwrap_or_default()
                    .trim(),
                "Projects"
            );
        }
        container.remove();
    }

    /// A BTW fork is a stand-alone top-level chat, so none of the sub-agent
    /// treatment may reach it. Two things are checked against the same
    /// fixture, in which "Owned child" is a genuine sub-agent acting as the
    /// control: the fork survives the hide-sub-agents pref (the failure that
    /// loses work — the chat vanishes from the phone), and it never renders
    /// the "Sub-agent" pill that the real child does.
    #[wasm_bindgen_test]
    async fn agents_forked_row_is_not_treated_as_a_sub_agent() {
        let host = LocalHostId("host-1".to_owned());
        let mount_fixture = |container: web_sys::HtmlElement, host: LocalHostId| {
            mount_to(container, move || {
                let state = AppState::new();
                state.active_local_host_id.set(Some(host.clone()));
                let source = fixture(&host, "source", "Source agent", None);
                let owned = child_fixture(&host, "owned-1", "Owned child", "source");
                let btw = fixture(&host, "btw-1", "BTW: why is this slow?", None);
                state.agents.set(vec![source, owned, btw]);
                provide_context(state);
                view! { <AgentsView /> }
            })
        };

        set_hide_sub_agents_pref(true);
        let hidden_container = make_container();
        let _hidden = mount_fixture(hidden_container.clone(), host.clone());
        next_tick().await;
        let hidden_text = hidden_container.text_content().unwrap_or_default();
        assert!(
            !hidden_text.contains("Owned child"),
            "control: hide-sub-agents must be hiding the genuinely owned child: {hidden_text}"
        );
        assert!(
            hidden_text.contains("BTW: why is this slow?"),
            "a fork must stay visible when sub-agents are hidden: {hidden_text}"
        );

        set_hide_sub_agents_pref(false);
        let shown_container = make_container();
        let _shown = mount_fixture(shown_container.clone(), host.clone());
        next_tick().await;
        let shown_text = shown_container.text_content().unwrap_or_default();
        assert!(
            shown_text.contains("Owned child") && shown_text.contains("BTW: why is this slow?"),
            "control: both rows must render once sub-agents are shown: {shown_text}"
        );
        let pills = shown_container
            .query_selector_all("[data-mobile-test=\"pill\"]")
            .unwrap();
        let mut sub_agent_pills = 0;
        for index in 0..pills.length() {
            let pill = pills.item(index).expect("pill node");
            if pill.text_content().unwrap_or_default().trim() == "Sub-agent" {
                sub_agent_pills += 1;
            }
        }
        assert_eq!(
            sub_agent_pills, 1,
            "exactly one row is a sub-agent — the owned child, never the fork"
        );
        let owned_row = shown_container
            .query_selector_all(".list-row-primary")
            .unwrap();
        for index in 0..owned_row.length() {
            let row = owned_row.item(index).expect("row node");
            let text = row.text_content().unwrap_or_default();
            if text.contains("BTW: why is this slow?") {
                assert!(
                    !text.contains("Sub-agent"),
                    "the fork row must not carry the sub-agent tag: {text}"
                );
            }
        }
        clear_hide_sub_agents_pref();
    }

    /// While the host is connected but its snapshot (the source of the
    /// agent list) hasn't landed, a loading spinner shows instead of the
    /// "no agents" empty state — which would otherwise read as "nothing is
    /// running" during the connect handshake.
    #[wasm_bindgen_test]
    async fn agents_loading_spinner_shows_before_host_snapshot() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            // Connected, but HostSettings (written with the host snapshot)
            // hasn't arrived, so the agent list is still loading.
            state.connection_statuses.set(HashMap::from([(
                host_for_mount.clone(),
                ConnectionStatus::Connected,
            )]));
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='agents-loading']")
                .unwrap()
                .is_some(),
            "loading spinner must show while the host snapshot is in flight"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='agents-empty']")
                .unwrap()
                .is_none(),
            "empty state must not show while the list is still loading"
        );
    }

    /// Every agent row spells its status out in a visible pill — not just a
    /// color dot. The state the user hunts for (Idle, ready to be kicked
    /// forward) must be readable on a scan.
    #[wasm_bindgen_test]
    async fn agents_row_shows_visible_idle_status_label() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state
                .agents
                .set(vec![fixture(&host_for_mount, "a-1", "Idle agent", None)]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;
        let pill = container
            .query_selector("[data-mobile-test='agent-row-status-label']")
            .unwrap()
            .expect("every agent row must render a visible status label");
        assert_eq!(
            pill.text_content().unwrap_or_default().trim(),
            "Idle",
            "an idle agent must spell its status out, not just show a color dot"
        );
    }

    /// Project bootstrap supplies the row's initial liveness, then both an
    /// attached agent's chat events and an unattached agent's host-stream
    /// notifications update `agent_turn_active`. The visible row must follow
    /// those live edges without requiring the agent record to be replaced.
    #[wasm_bindgen_test]
    async fn agents_row_tracks_live_turn_status_changes() {
        let host = LocalHostId("host-live-status".to_owned());
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("a-live".to_owned()),
        };
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        state
            .agents
            .set(vec![fixture(&host, "a-live", "Live agent", None)]);

        let container = make_container();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <AgentsView /> }
        });
        next_tick().await;

        let status_text = || {
            container
                .query_selector("[data-mobile-test='agent-row-status-label']")
                .unwrap()
                .expect("visible agent status label")
                .text_content()
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        assert_eq!(status_text(), "Idle", "control: the agent begins idle");
        let background_update = |has_background_work, seq| {
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    StreamPath("/host/mobile-background".to_owned()),
                    protocol::FrameKind::AgentBackgroundWorkNotify,
                    seq,
                    &protocol::AgentBackgroundWorkNotifyPayload {
                        agent_id: agent_ref.agent_id.clone(),
                        has_background_work,
                    },
                )
                .unwrap(),
            );
        };
        background_update(true, 0);
        next_tick().await;
        assert_eq!(
            status_text(),
            "⧗ Background work",
            "waiting agents show the hourglass and background work label"
        );

        state.agent_turn_active.update(|turns| {
            turns.insert(agent_ref.clone(), true);
        });
        next_tick().await;
        assert_eq!(
            status_text(),
            "Thinking",
            "a live turn-start edge must update the visible row"
        );

        state.agent_turn_active.update(|turns| {
            turns.remove(&agent_ref);
        });
        next_tick().await;
        assert_eq!(
            status_text(),
            "⧗ Background work",
            "turn completion is not readiness while work remains"
        );
        background_update(false, 1);
        next_tick().await;
        assert_eq!(
            status_text(),
            "Idle",
            "a live turn-end edge must settle the visible row back to idle"
        );

        // The server's activity is the only source of "awaiting the user"; it
        // must read differently from both a running turn and a finished one.
        let activity_update = |activity, seq| {
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    StreamPath("/host/mobile-background".to_owned()),
                    protocol::FrameKind::AgentTurnStateNotify,
                    seq,
                    &protocol::AgentTurnStateNotifyPayload {
                        agent_id: agent_ref.agent_id.clone(),
                        activity,
                    },
                )
                .unwrap(),
            );
        };
        activity_update(protocol::AgentActivity::Thinking, 2);
        next_tick().await;
        assert_eq!(status_text(), "Thinking");
        activity_update(protocol::AgentActivity::AwaitingUser, 3);
        next_tick().await;
        assert_eq!(
            status_text(),
            "Needs your answer",
            "an agent parked on the user's answer is neither thinking nor idle"
        );
        activity_update(protocol::AgentActivity::Idle, 4);
        next_tick().await;
        assert_eq!(
            status_text(),
            "Idle",
            "answering or cancelling settles the row back to idle"
        );
    }

    /// A restoration pass that could not bring an agent back is announced on
    /// the agents list, naming the failed agent, its skipped children and the
    /// deferred retry, whether the host reports it in its bootstrap or as a
    /// live status, and the notice disappears when the host reports no
    /// failures.
    #[wasm_bindgen_test]
    async fn agents_restoration_failures_name_the_skipped_subtree_until_cleared() {
        let host = LocalHostId("host-restore".to_owned());
        let failure = protocol::AgentRestorationFailure {
            agent: protocol::RestoredAgentRef::Session {
                session_id: protocol::SessionId("parent-session".to_owned()),
                agent_id: Some(AgentId("parent-agent".to_owned())),
                name: Some("failing parent".to_owned()),
            },
            reason: protocol::AgentRestorationFailureReason::ReconstructFailed {
                message: "backend refused the resume".to_owned(),
            },
            retry: protocol::AgentRestorationRetry::NextLaunch,
            skipped: vec![protocol::RestoredAgentRef::Session {
                session_id: protocol::SessionId("child-session".to_owned()),
                agent_id: None,
                name: None,
            }],
        };
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        let bootstrap_failure = failure.clone();
        crate::dispatch::prime_host_with_bootstrap_for_tests(&state, &host, move |bootstrap| {
            bootstrap.agent_restoration_failures = vec![bootstrap_failure];
        });

        let container = make_container();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <AgentsView /> }
        });
        next_tick().await;

        let expected = "Some open agents could not be restored.\
             failing parent: backend refused the resume. \
             Also not restored: session child-session. \
             Restore will be retried on next launch.";
        let notice_text = || {
            container
                .query_selector("[role='alert']")
                .unwrap()
                .map(|alert| alert.text_content().unwrap_or_default())
        };
        assert_eq!(
            notice_text().as_deref(),
            Some(expected),
            "the bootstrap's restoration failure is announced"
        );

        let restoration_status = |failures, seq| {
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    StreamPath(format!("/host/{}", host.0)),
                    protocol::FrameKind::AgentRestorationStatus,
                    seq,
                    &protocol::AgentRestorationStatusPayload { failures },
                )
                .unwrap(),
            );
        };
        restoration_status(vec![], 0);
        next_tick().await;
        assert_eq!(notice_text(), None, "a cleared status removes the notice");

        restoration_status(vec![failure], 1);
        next_tick().await;
        assert_eq!(
            notice_text().as_deref(),
            Some(expected),
            "a live restoration status is announced"
        );
    }

    /// Empty list renders the dedicated empty state with a CTA, not a
    /// bare list.
    #[wasm_bindgen_test]
    async fn agents_empty_state_renders_when_no_agents() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;
        let empty = container
            .query_selector("[data-mobile-test='agents-empty']")
            .unwrap();
        assert!(empty.is_some(), "empty state must render when no agents");
        let empty = empty.unwrap();
        assert_eq!(
            empty
                .query_selector("h2")
                .unwrap()
                .unwrap()
                .text_content()
                .as_deref(),
            Some("No agents running")
        );
        assert!(
            empty.query_selector("p").unwrap().is_none(),
            "The clear empty title and Start a chat action must not carry redundant device-specific helper copy"
        );
        let cta = container
            .query_selector("[data-mobile-test='agents-empty-cta']")
            .unwrap();
        assert!(
            cta.is_some(),
            "empty state must surface a 'Start a chat' CTA"
        );
    }

    /// Errored agent renders with the error status selector + error
    /// message visible (color isn't the only signal).
    #[wasm_bindgen_test]
    async fn agents_errored_row_surfaces_error_status_and_message() {
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.agents.set(vec![fixture(
                &host_for_mount,
                "a-1",
                "Errored agent",
                Some("backend exited non-zero"),
            )]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;
        let row = container
            .query_selector("[data-mobile-test='agent-row-error']")
            .unwrap()
            .expect("error row must use its semantic test selector");
        let dot = row
            .query_selector("[data-mobile-test='agent-row-status']")
            .unwrap()
            .unwrap();
        assert_eq!(
            dot.get_attribute("aria-label").as_deref(),
            Some("Error"),
            "status dot must carry an accessible label"
        );
        let msg = container
            .query_selector("[data-mobile-test='agent-row-error-msg']")
            .unwrap()
            .expect("fatal error message must be visible on the row");
        assert!(
            msg.text_content()
                .unwrap_or_default()
                .contains("backend exited"),
            "error text must surface the fatal_error string"
        );
    }

    fn open_filters(container: &HtmlElement) {
        let toggle: HtmlElement = container
            .query_selector("[data-mobile-test='agents-filter-toggle']")
            .unwrap()
            .expect("filter menu button")
            .dyn_into()
            .unwrap();
        toggle.click();
    }

    fn filter_checkbox(container: &HtmlElement, test_id: &str) -> web_sys::HtmlInputElement {
        container
            .query_selector(&format!("[data-mobile-test='{test_id}']"))
            .unwrap()
            .unwrap_or_else(|| panic!("{test_id} checkbox in the open filter menu"))
            .dyn_into()
            .unwrap()
    }

    /// Sub-agents are hidden by default; the filter menu shows them and the
    /// selection persists.
    #[wasm_bindgen_test]
    async fn agents_hide_subagents_toggle_shows_child_rows_and_persists() {
        clear_hide_sub_agents_pref();
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.agents.set(vec![
                fixture(&host_for_mount, "parent", "Parent agent", None),
                child_fixture(&host_for_mount, "child", "Child agent", "parent"),
            ]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;
        let initial_text = container.text_content().unwrap_or_default();
        assert!(
            initial_text.contains("Parent agent") && !initial_text.contains("Child agent"),
            "child should be hidden by default: {initial_text}"
        );
        assert!(
            !initial_text.contains("sub-agent"),
            "the list carries no sub-agent count label: {initial_text}"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='agents-filter-popover']")
                .unwrap()
                .is_none(),
            "filter options stay closed until the menu is opened"
        );

        open_filters(&container);
        next_tick().await;
        let sub_agents = filter_checkbox(&container, "agents-filter-sub-agents");
        assert!(!sub_agents.checked(), "Sub-agents starts unchecked");
        sub_agents.click();
        next_tick().await;

        let shown_text = container.text_content().unwrap_or_default();
        assert!(
            shown_text.contains("Parent agent") && shown_text.contains("Child agent"),
            "showing sub-agents should reveal the child row: {shown_text}"
        );
        assert!(sub_agents.checked(), "Sub-agents reads as shown");
        assert!(
            container
                .query_selector("[data-mobile-test='agents-filter-popover']")
                .unwrap()
                .is_some(),
            "toggling an option keeps the menu open"
        );

        let outside = web_sys::PointerEvent::new_with_event_init_dict("pointerdown", &{
            let init = web_sys::PointerEventInit::new();
            init.set_bubbles(true);
            init
        })
        .unwrap();
        container
            .query_selector("[data-mobile-test='agents-list']")
            .unwrap()
            .expect("agent list")
            .dispatch_event(&outside)
            .unwrap();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='agents-filter-popover']")
                .unwrap()
                .is_none(),
            "pressing outside the menu closes it"
        );
        assert_eq!(
            test_storage()
                .get_item(STORAGE_HIDE_SUB_AGENTS)
                .expect("read stored preference")
                .as_deref(),
            Some(BOOL_FALSE),
            "showing sub-agents must persist the selection"
        );
    }

    fn lane_checkbox(container: &HtmlElement, lane: &str) -> web_sys::HtmlInputElement {
        container
            .query_selector(&format!("input[aria-label='{lane}']"))
            .unwrap()
            .unwrap_or_else(|| panic!("{lane} checkbox in the open filter menu"))
            .dyn_into()
            .unwrap()
    }

    /// Each lane has a checkbox; unchecking it hides that lane's agents here,
    /// follows live moves, and survives reopening the app.
    #[wasm_bindgen_test]
    async fn agents_lane_checkboxes_hide_lanes_and_persist() {
        set_hide_sub_agents_pref(false);
        test_storage().remove_item(STORAGE_HIDDEN_LANES).unwrap();
        let host = LocalHostId("lane-filter-host".to_owned());
        let lanes = |working: &str| protocol::AgentLanes {
            lanes: vec!["In Progress".into(), "Done".into()],
            agents: [
                (AgentId("working".into()), working.to_owned()),
                (AgentId("finished".into()), "Done".to_owned()),
                (AgentId("helper".into()), "Done".to_owned()),
            ]
            .into(),
            error: None,
        };
        let mount = |container: &HtmlElement| {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host.clone()));
            state.agents.set(vec![
                fixture(&host, "working", "Working chat", None),
                fixture(&host, "finished", "Finished chat", None),
                child_fixture(&host, "helper", "Finished helper", "finished"),
                fixture(&host, "loose", "Loose chat", None),
            ]);
            state.agent_lanes_by_host.update(|hosts| {
                hosts.insert(host.clone(), lanes("In Progress"));
            });
            let provided = state.clone();
            let handle = mount_to(container.clone(), move || {
                provide_context(provided);
                view! { <AgentsView /> }
            });
            (state, handle)
        };
        let text = |container: &HtmlElement| container.text_content().unwrap_or_default();

        let container = make_container();
        let (state, handle) = mount(&container);
        next_tick().await;
        open_filters(&container);
        next_tick().await;
        assert!(lane_checkbox(&container, "In Progress").checked());
        let done = lane_checkbox(&container, "Done");
        assert!(done.checked(), "lanes start shown");
        done.click();
        next_tick().await;
        let shown = text(&container);
        assert!(!shown.contains("Finished chat") && !shown.contains("Finished helper"));
        assert!(
            shown.contains("Working chat") && shown.contains("Loose chat"),
            "other lanes and chats without a board stay: {shown}"
        );

        state.agent_lanes_by_host.update(|hosts| {
            hosts.insert(host.clone(), lanes("Done"));
        });
        next_tick().await;
        assert!(
            !text(&container).contains("Working chat"),
            "a chat moved to a hidden lane leaves the list"
        );
        state
            .agents
            .update(|agents| agents.retain(|agent| agent.name != "Loose chat"));
        next_tick().await;
        assert!(text(&container).contains("No agents match your filters"));
        state.agent_lanes_by_host.update(|hosts| {
            hosts.insert(
                host.clone(),
                protocol::AgentLanes {
                    error: Some("board storage".into()),
                    ..Default::default()
                },
            );
        });
        next_tick().await;
        let unread = text(&container);
        assert!(
            unread.contains("Lanes could not be read") && unread.contains("Finished chat"),
            "an unreadable board says so and hides nothing: {unread}"
        );
        drop(handle);
        container.remove();

        let container = make_container();
        let (_state, _handle) = mount(&container);
        next_tick().await;
        assert!(!text(&container).contains("Finished chat"));
        open_filters(&container);
        next_tick().await;
        let done = lane_checkbox(&container, "Done");
        assert!(!done.checked(), "the hidden lane is remembered");
        done.click();
        next_tick().await;
        assert!(text(&container).contains("Finished chat"));
    }

    #[wasm_bindgen_test]
    async fn agents_restore_persisted_show_subagents_selection() {
        set_hide_sub_agents_pref(false);
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.agents.set(vec![
                fixture(&host_for_mount, "parent", "Parent agent", None),
                child_fixture(&host_for_mount, "child", "Child agent", "parent"),
            ]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("Parent agent") && text.contains("Child agent"),
            "persisted show-sub-agents selection should be restored: {text}"
        );
        open_filters(&container);
        next_tick().await;
        assert!(
            filter_checkbox(&container, "agents-filter-sub-agents").checked(),
            "restored selection reads as shown in the filter menu"
        );
    }

    /// Parents with visible children get a child count plus a collapse
    /// control so crowded mobile lists can be folded without hiding all
    /// sub-agents globally.
    #[wasm_bindgen_test]
    async fn agents_parent_child_count_can_collapse_children() {
        set_hide_sub_agents_pref(false);
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let host_for_mount = host.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.agents.set(vec![
                fixture(&host_for_mount, "parent", "Parent agent", None),
                child_fixture(&host_for_mount, "child-a", "Child Alpha", "parent"),
                child_fixture(&host_for_mount, "child-b", "Child Beta", "parent"),
            ]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;

        let count = container
            .query_selector("[data-mobile-test='agent-child-count']")
            .unwrap()
            .expect("child count badge");
        assert_eq!(
            count.text_content().unwrap_or_default().trim(),
            "2",
            "parent badge must show visible child count"
        );
        let expanded_text = container.text_content().unwrap_or_default();
        assert!(
            expanded_text.contains("Child Alpha") && expanded_text.contains("Child Beta"),
            "children should be visible before collapse: {expanded_text}"
        );

        let collapse: HtmlElement = container
            .query_selector("[data-mobile-test='agent-child-collapse']")
            .unwrap()
            .expect("child collapse control")
            .dyn_into()
            .unwrap();
        collapse.click();
        next_tick().await;

        let collapsed_text = container.text_content().unwrap_or_default();
        assert!(
            collapsed_text.contains("Parent agent")
                && !collapsed_text.contains("Child Alpha")
                && !collapsed_text.contains("Child Beta"),
            "collapse should remove child rows but keep parent: {collapsed_text}"
        );
    }

    /// **The list says which project each agent is running in.**
    ///
    /// Mobile rendered one flat list, so agents from four repositories were
    /// indistinguishable — `AgentInfo::project_id` arrived on the wire and
    /// nothing read it. Sections follow the project list's own order, an
    /// unrecognised project id still gets a section rather than dropping its
    /// agents, and unscoped agents land under "No project" last.
    ///
    /// Sub-agents stay nested inside their section: grouping by project must
    /// not flatten the parent/child tree it sits on top of.
    #[wasm_bindgen_test]
    async fn agents_are_filed_under_the_project_they_run_in() {
        set_hide_sub_agents_pref(false);
        test_storage()
            .remove_item(STORAGE_SHOW_WORKBENCHES)
            .expect("clear workbench preference");
        let host = LocalHostId("host-1".to_owned());
        let container = make_container();
        let mount_host = host.clone();
        let _mount = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.active_local_host_id.set(Some(mount_host.clone()));
            state.projects.set(vec![
                ProjectInfo {
                    local_host_id: mount_host.clone(),
                    project: protocol::Project {
                        id: ProjectId("tyde".to_owned()),
                        name: "Tyde".to_owned(),
                        sort_order: 0,
                        source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                    },
                },
                ProjectInfo {
                    local_host_id: mount_host.clone(),
                    project: protocol::Project {
                        id: ProjectId("tyde-wb".to_owned()),
                        name: "Tyde workbench".to_owned(),
                        sort_order: 0,
                        source: protocol::ProjectSource::GitWorkbench {
                            environment: Default::default(),
                            parent_project_id: ProjectId("tyde".to_owned()),
                            branch: protocol::GitBranchName("wb".to_owned()),
                            roots: Vec::new(),
                        },
                    },
                },
                ProjectInfo {
                    local_host_id: mount_host.clone(),
                    project: protocol::Project {
                        id: ProjectId("tychat".to_owned()),
                        name: "Tychat".to_owned(),
                        sort_order: 1,
                        source: protocol::ProjectSource::Standalone { roots: Vec::new() },
                    },
                },
            ]);

            let mut scoped = fixture(&mount_host, "scoped", "Tychat agent", None);
            scoped.project_id = Some(ProjectId("tychat".to_owned()));
            let mut parent = fixture(&mount_host, "parent", "Tyde parent", None);
            parent.project_id = Some(ProjectId("tyde".to_owned()));
            let mut child = child_fixture(&mount_host, "child", "Tyde child", "parent");
            child.project_id = Some(ProjectId("tyde".to_owned()));
            let mut stranger = fixture(&mount_host, "stranger", "Unknown project agent", None);
            stranger.project_id = Some(ProjectId("not-in-the-list".to_owned()));
            let loose = fixture(&mount_host, "loose", "Unscoped agent", None);
            let mut benched = fixture(&mount_host, "benched", "Workbench agent", None);
            benched.project_id = Some(ProjectId("tyde-wb".to_owned()));

            state
                .agents
                .set(vec![loose, stranger, child, benched, parent, scoped]);
            provide_context(state);
            view! { <AgentsView /> }
        });
        next_tick().await;

        let headings = container
            .query_selector_all("[data-mobile-test='agent-project-heading']")
            .unwrap();
        let heading_names: Vec<String> = (0..headings.length())
            .map(|index| {
                headings
                    .item(index)
                    .unwrap()
                    .text_content()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            heading_names.len(),
            4,
            "one heading per project the host is running agents in: {heading_names:?}"
        );
        assert!(
            heading_names[0].contains("Tyde") && heading_names[0].contains('3'),
            "sections follow the project list's order, count the agents in them, and fold workbench work into its project by default: {heading_names:?}"
        );
        assert!(
            heading_names[1].contains("Tychat"),
            "the second project keeps its place in the list: {heading_names:?}"
        );
        assert!(
            heading_names[2].contains("not-in-the-list"),
            "an unrecognised project id still gets a section: {heading_names:?}"
        );
        assert!(
            heading_names[3].contains("No project"),
            "unscoped agents come last, under their own heading: {heading_names:?}"
        );

        // Every agent survived the regrouping, and the parent/child tree did
        // too: the child is nested in the same row group as its parent.
        let text = container.text_content().unwrap_or_default();
        for name in [
            "Tychat agent",
            "Tyde parent",
            "Tyde child",
            "Unknown project agent",
            "Unscoped agent",
            "Workbench agent",
        ] {
            assert!(text.contains(name), "{name} must still be listed: {text}");
        }
        let sections = container
            .query_selector_all("[data-mobile-test='agent-project-section']")
            .unwrap();
        let tyde_section = sections.item(0).unwrap();
        let tyde_groups = tyde_section
            .dyn_ref::<web_sys::Element>()
            .unwrap()
            .query_selector_all("[data-mobile-test='agent-row-group']")
            .unwrap();
        assert_eq!(
            tyde_groups.length(),
            2,
            "the sub-agent stays nested under its parent inside the section"
        );

        open_filters(&container);
        next_tick().await;
        let workbenches = filter_checkbox(&container, "agents-filter-workbenches");
        assert!(!workbenches.checked(), "Workbenches starts unchecked");
        workbenches.click();
        next_tick().await;
        let headings = container
            .query_selector_all("[data-mobile-test='agent-project-heading']")
            .unwrap();
        let heading_names: Vec<String> = (0..headings.length())
            .map(|index| {
                headings
                    .item(index)
                    .unwrap()
                    .text_content()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            heading_names.len(),
            5,
            "showing workbenches gives the workbench its own section: {heading_names:?}"
        );
        assert!(
            heading_names[0].contains("Tyde") && heading_names[0].contains('2'),
            "the parent project keeps only its own agents: {heading_names:?}"
        );
        assert!(
            heading_names[1].contains("Tyde workbench") && heading_names[1].contains('1'),
            "the workbench section follows the project list's order: {heading_names:?}"
        );
        assert_eq!(
            test_storage()
                .get_item(STORAGE_SHOW_WORKBENCHES)
                .expect("read stored preference")
                .as_deref(),
            Some(BOOL_TRUE),
            "showing workbenches must persist the selection"
        );

        clear_hide_sub_agents_pref();
        test_storage()
            .remove_item(STORAGE_SHOW_WORKBENCHES)
            .expect("clear workbench preference");
    }
    /// Swarm members (and agents they own) are replaced in the Agents list by
    /// one summary row per swarm, filed under the swarm's project. Project
    /// counts only reflect rendered rows, the row's
    /// status follows member runtime status and the swarm lifecycle, and
    /// tapping it opens that swarm.
    #[wasm_bindgen_test]
    async fn agents_replace_swarm_members_with_a_swarm_row() {
        set_hide_sub_agents_pref(false);
        let _sends = crate::bridge::test_capture_sends();
        let host = LocalHostId("host-swarm-row".to_owned());
        let state = AppState::new();
        let project = |id: &str, name: &str, sort_order| ProjectInfo {
            local_host_id: host.clone(),
            project: protocol::Project {
                id: ProjectId(id.to_owned()),
                name: name.to_owned(),
                sort_order,
                source: protocol::ProjectSource::Standalone { roots: Vec::new() },
            },
        };
        let projects = vec![project("tyde", "Tyde", 0), project("bamboo", "Bamboo", 1)];

        let mut normal = fixture(&host, "normal", "Normal agent", None);
        normal.project_id = Some(ProjectId("tyde".to_owned()));
        let mut fable = fixture(&host, "fable", "Fable", None);
        fable.origin = AgentOrigin::SwarmMember;
        fable.project_id = Some(ProjectId("bamboo".to_owned()));
        let mut helper = child_fixture(&host, "helper", "Fable helper", "fable");
        helper.origin = AgentOrigin::AgentControl;
        helper.project_id = Some(ProjectId("bamboo".to_owned()));
        let mut sol = fixture(&host, "sol", "Sol", None);
        sol.origin = AgentOrigin::SwarmMember;
        sol.project_id = Some(ProjectId("bamboo".to_owned()));
        let agents = vec![normal, fable, helper, sol];

        let mut swarm = crate::components::swarms_view::wasm_tests::fixture_swarm();
        swarm.name = "Bamboo crew".to_owned();
        swarm.constraints.project_id = ProjectId("bamboo".to_owned());
        let template = swarm.members[0].clone();
        swarm.members = [
            ("fable", "Fable", AgentControlStatus::Thinking),
            ("sol", "Sol", AgentControlStatus::Idle),
        ]
        .into_iter()
        .map(|(id, name, status)| {
            let mut member = template.clone();
            member.spec.id = protocol::SwarmMemberId(id.to_owned());
            member.spec.name = name.to_owned();
            member.state = SwarmMemberState::Live;
            member.agent_id = Some(AgentId(id.to_owned()));
            member.runtime_status = Some(status);
            member
        })
        .collect();
        let swarm_id = swarm.id.clone();
        let team = protocol::Team {
            id: protocol::TeamId("legacy".to_owned()),
            name: "Legacy crew".to_owned(),
            manager_member_id: protocol::TeamMemberId("legacy-lead".to_owned()),
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let member = protocol::TeamMember {
            id: team.manager_member_id.clone(),
            team_id: team.id.clone(),
            role: protocol::TeamMemberRole::Manager,
            state: protocol::TeamMemberState::Active,
            name: "Legacy lead".to_owned(),
            description: String::new(),
            profile: None,
            custom_agent_id: None,
            backend_kind: protocol::BackendKind::Claude,
            cost_hint: None,
            session_id: None,
            project_ids: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        crate::dispatch::prime_host_with_bootstrap_for_tests(&state, &host, |bootstrap| {
            bootstrap.swarms = vec![swarm.clone()];
            bootstrap.teams = vec![team.clone()];
            bootstrap.team_members = vec![member.clone()];
        });
        state.active_local_host_id.set(Some(host.clone()));
        state.projects.set(projects);
        state.agents.set(agents);
        let update_swarm = |update: &dyn Fn(&mut Swarm)| {
            state.swarms_by_host.update(|by_host| {
                update(
                    by_host
                        .get_mut(&host)
                        .and_then(|swarms| swarms.get_mut(&swarm_id))
                        .unwrap(),
                )
            });
        };

        let container = make_container();
        let mount_state = state.clone();
        let _mount = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <AgentsView /> }
        });
        next_tick().await;

        let switch = || {
            container
                .query_selector("[data-mobile-test='agents-segmented']")
                .unwrap()
        };
        assert!(switch().is_some(), "a populated host exposes the switch");
        let other_host = LocalHostId("host-without-swarms".to_owned());
        state.active_local_host_id.set(Some(other_host.clone()));
        next_tick().await;
        assert!(switch().is_none());
        assert!(
            container
                .query_selector("[data-mobile-test='legacy-teams']")
                .unwrap()
                .is_none(),
            "an empty host has neither swarm navigation nor a legacy entry"
        );
        crate::dispatch::prime_host_with_bootstrap_for_tests(&state, &other_host, |bootstrap| {
            bootstrap.teams = vec![team.clone()];
            bootstrap.team_members = vec![member.clone()];
        });
        state.active_local_host_id.set(Some(other_host.clone()));
        next_tick().await;
        assert!(
            switch().is_none(),
            "another host's swarm must not expose the switch"
        );
        let open_legacy = || {
            let summary = container
                .query_selector("[data-mobile-test='legacy-teams'] summary")
                .unwrap()
                .expect("team-only hosts retain a quiet legacy entry");
            assert_eq!(summary.text_content().unwrap(), "Legacy teams");
            summary.dyn_into::<HtmlElement>().unwrap().click();
        };
        let assert_legacy_controls = || {
            let roster = container
                .query_selector("[data-mobile-test='teams-view']")
                .unwrap()
                .unwrap();
            let text = roster.text_content().unwrap();
            assert!(text.contains("Legacy crew") && text.contains("Legacy lead"));
            for control in ["teams-member-open-chat", "teams-row-compact-button"] {
                let button = roster
                    .query_selector(&format!("[data-mobile-test='{control}']"))
                    .unwrap()
                    .unwrap();
                assert!(button.get_bounding_client_rect().height() > 0.0);
                assert!(!button.has_attribute("disabled"));
            }
        };
        open_legacy();
        next_tick().await;
        assert_legacy_controls();
        state.active_local_host_id.set(Some(host.clone()));
        next_tick().await;
        assert!(switch().is_some());

        let text = container.text_content().unwrap_or_default();
        assert!(
            text.contains("Normal agent"),
            "normal agent stays listed: {text}"
        );
        for hidden in ["Fable", "Sol", "sub-agent"] {
            assert!(
                !text.contains(hidden),
                "{hidden:?} is swarm-owned and must not appear in the Agents list: {text}"
            );
        }
        let headings = container
            .query_selector_all("[data-mobile-test='agent-project-heading']")
            .unwrap();
        let headings: Vec<String> = (0..headings.length())
            .map(|index| {
                headings
                    .item(index)
                    .unwrap()
                    .text_content()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            headings,
            vec!["Tyde1".to_owned(), "Bamboo1".to_owned()],
            "each project counts only its rendered rows: one agent, one swarm"
        );
        let row_text = || {
            container
                .query_selector("[data-mobile-test='agent-swarm-row']")
                .unwrap()
                .expect("the swarm row renders")
                .text_content()
                .unwrap_or_default()
        };
        let bamboo_section = container
            .query_selector_all("[data-mobile-test='agent-project-section']")
            .unwrap()
            .item(1)
            .unwrap()
            .text_content()
            .unwrap_or_default();
        assert!(
            bamboo_section.contains("Bamboo crew"),
            "the swarm row sits in the members' project: {bamboo_section}"
        );
        assert!(
            row_text().contains("Working") && row_text().contains("2 agents · 1 working"),
            "a working member makes the swarm working: {}",
            row_text()
        );

        update_swarm(&|swarm| swarm.members[0].runtime_status = Some(AgentControlStatus::Idle));
        next_tick().await;
        assert!(
            row_text().contains("Idle") && row_text().contains("2 agents · 0 working"),
            "with no working member the swarm reads idle: {}",
            row_text()
        );
        update_swarm(&|swarm| swarm.members[1].runtime_status = Some(AgentControlStatus::Thinking));
        next_tick().await;
        assert!(
            row_text().contains("Working") && row_text().contains("2 agents · 1 working"),
            "the row flips back to working: {}",
            row_text()
        );
        update_swarm(&|swarm| swarm.lifecycle = SwarmLifecycle::Paused);
        next_tick().await;
        assert!(
            row_text().contains("Paused") && !row_text().contains("Working"),
            "a paused swarm reads paused: {}",
            row_text()
        );

        container
            .query_selector("[data-mobile-test='agent-swarm-open']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='swarm-briefing']")
                .unwrap()
                .is_some(),
            "tapping the swarm row opens that swarm's conversation"
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Bamboo crew"),
            "the opened swarm is the one tapped"
        );
        let active_before = state.active_agent.get_untracked();
        state.set_chat_input("keep this draft".to_owned());
        state.swarms_by_host.update(|hosts| {
            hosts.get_mut(&host).unwrap().clear();
        });
        next_tick().await;
        assert!(switch().is_none(), "last removal removes the entire switch");
        assert!(
            container
                .query_selector("[data-mobile-test='swarms-view']")
                .unwrap()
                .is_none()
        );
        assert!(container.text_content().unwrap().contains("Normal agent"));
        assert!(state.active_agent.get_untracked() == active_before);
        assert!(state.chat_input.get_untracked() == "keep this draft");
        open_legacy();
        next_tick().await;
        assert_legacy_controls();

        state.swarms_by_host.update(|hosts| {
            hosts
                .get_mut(&host)
                .unwrap()
                .insert(swarm_id.clone(), swarm.clone());
        });
        next_tick().await;
        assert!(switch().is_some(), "a new swarm restores the switch");
        assert!(
            container
                .query_selector("[data-mobile-test='swarms-view']")
                .unwrap()
                .is_none(),
            "reappearance must not reopen a removed selection"
        );

        update_swarm(&|swarm| swarm.legacy_team_id = Some(team.id.clone()));
        container
            .query_selector("[data-mobile-test='agents-segment-swarms']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='legacy-teams']")
                .unwrap()
                .is_none()
        );
        update_swarm(&|swarm| swarm.legacy_team_id = None);
        next_tick().await;
        open_legacy();
        next_tick().await;
        assert_legacy_controls();
        state.teams_by_host.update(|hosts| {
            hosts.get_mut(&host).unwrap().clear();
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='legacy-teams']")
                .unwrap()
                .is_none()
        );
        assert!(switch().is_some(), "team removal does not hide real swarms");
        state.active_local_host_id.set(Some(other_host.clone()));
        next_tick().await;
        assert!(switch().is_none());
        open_legacy();
        next_tick().await;
        assert_legacy_controls();
        state.teams_by_host.update(|hosts| {
            hosts.get_mut(&other_host).unwrap().clear();
        });
        next_tick().await;
        assert!(switch().is_none());
        assert!(
            container
                .query_selector("[data-mobile-test='legacy-teams']")
                .unwrap()
                .is_none()
        );
        assert!(state.active_agent.get_untracked() == active_before);
        assert!(state.chat_input.get_untracked() == "keep this draft");

        clear_hide_sub_agents_pref();
    }
}
