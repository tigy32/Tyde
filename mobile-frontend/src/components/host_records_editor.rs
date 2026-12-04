use leptos::prelude::*;
use protocol::{
    BackendKind, CustomAgent, CustomAgentDeletePayload, CustomAgentId, CustomAgentUpsertPayload,
    FrameKind, LaunchProfileId, McpServerConfig, McpServerDeletePayload, McpServerId,
    McpServerUpsertPayload, McpTransportConfig, ReviewAspectConfig, SettingExpectation, SettingOp,
    SettingsRecordAction, SettingsRecordWritePayload, SettingsWriteId, Steering,
    SteeringDeletePayload, SteeringId, SteeringScope, SteeringUpsertPayload, ToolPolicy,
};
use serde_json::{Value, json};
use settings_model::HostLaunchProfileConfig;

use super::ui::ConfirmModal;
use crate::state::{AppState, ConnectionStatus, LocalHostId};

#[derive(Clone, Copy)]
enum Category {
    Agents,
    Steering,
    Mcp,
    Profiles,
    ReviewAspects,
}

#[derive(Clone, PartialEq, Eq)]
enum Record {
    Agent(CustomAgent),
    Steering(Steering),
    Mcp(McpServerConfig),
    Profile(HostLaunchProfileConfig),
    Aspect(String, ReviewAspectConfig),
}

impl Category {
    fn new_record(self) -> Record {
        let id = uuid::Uuid::new_v4().to_string();
        match self {
            Self::Agents => Record::Agent(CustomAgent {
                hidden: false,
                id: CustomAgentId(id),
                name: String::new(),
                description: String::new(),
                instructions: None,
                skill_ids: Vec::new(),
                mcp_server_ids: Vec::new(),
                tool_policy: ToolPolicy::Unrestricted,
            }),
            Self::Steering => Record::Steering(Steering {
                id: SteeringId(id),
                scope: SteeringScope::Host,
                title: String::new(),
                content: String::new(),
            }),
            Self::Profiles => Record::Profile(HostLaunchProfileConfig {
                id: LaunchProfileId(id),
                label: String::new(),
                description: None,
                backend_kind: BackendKind::Codex,
                session_settings: Default::default(),
                acp: None,
            }),
            Self::ReviewAspects => Record::Aspect(
                id,
                ReviewAspectConfig {
                    name: String::new(),
                    description: String::new(),
                    instructions: String::new(),
                    enabled: true,
                },
            ),
            Self::Mcp => Record::Mcp(McpServerConfig {
                id: McpServerId(id),
                name: String::new(),
                supports_parallel_tool_calls: false,
                transport: McpTransportConfig::Http {
                    url: String::new(),
                    headers: Default::default(),
                    bearer_token_env_var: None,
                },
            }),
        }
    }

    fn records(self, state: &AppState, host: &LocalHostId) -> Vec<Record> {
        match self {
            Self::Agents => state.custom_agents_by_host.with(|map| {
                map.get(host)
                    .into_iter()
                    .flat_map(|records| records.values().cloned().map(Record::Agent))
                    .collect()
            }),
            Self::Steering => state.steering_by_host.with(|map| {
                map.get(host)
                    .into_iter()
                    .flat_map(|records| records.values().cloned().map(Record::Steering))
                    .collect()
            }),
            Self::Profiles => state.host_settings_by_host.with(|map| {
                map.get(host)
                    .into_iter()
                    .flat_map(|settings| {
                        settings
                            .launch_profiles
                            .values()
                            .cloned()
                            .map(Record::Profile)
                    })
                    .collect()
            }),
            Self::ReviewAspects => state.host_settings_by_host.with(|map| {
                map.get(host)
                    .into_iter()
                    .flat_map(|settings| {
                        settings
                            .review
                            .aspects
                            .iter()
                            .map(|(id, value)| Record::Aspect(id.clone(), value.clone()))
                    })
                    .collect()
            }),
            Self::Mcp => state.mcp_servers_by_host.with(|map| {
                map.get(host)
                    .into_iter()
                    .flat_map(|records| records.values().cloned().map(Record::Mcp))
                    .collect()
            }),
        }
    }
}

impl Record {
    fn id(&self) -> &str {
        match self {
            Self::Agent(agent) => &agent.id.0,
            Self::Steering(steering) => &steering.id.0,
            Self::Mcp(server) => &server.id.0,
            Self::Profile(profile) => &profile.id.0,
            Self::Aspect(id, _) => id,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Agent(agent) => &agent.name,
            Self::Steering(steering) => &steering.title,
            Self::Mcp(server) => &server.name,
            Self::Profile(profile) => &profile.label,
            Self::Aspect(_, aspect) => &aspect.name,
        }
    }

    fn editable(&self) -> bool {
        !matches!(
            self,
            Self::Mcp(McpServerConfig {
                transport: McpTransportConfig::Stdio { .. },
                ..
            }) | Self::Profile(HostLaunchProfileConfig { acp: Some(_), .. })
        )
    }

    fn removable(&self) -> bool {
        !matches!(self, Self::Agent(agent) if agent.id.0 == protocol::OPERATOR_CUSTOM_AGENT_ID)
    }

    fn setting_value(&self) -> Option<(&'static str, Value)> {
        match self {
            Self::Profile(profile) => Some(("/launch_profiles", json!(profile))),
            Self::Aspect(_, aspect) => Some(("/review/aspects", json!(aspect))),
            _ => None,
        }
    }

    fn catalog_action(self, delete: bool) -> Option<SettingsRecordAction> {
        Some(match (self, delete) {
            (Self::Agent(custom_agent), false) => {
                SettingsRecordAction::UpsertAgent(CustomAgentUpsertPayload { custom_agent })
            }
            (Self::Agent(agent), true) => {
                SettingsRecordAction::DeleteAgent(CustomAgentDeletePayload { id: agent.id })
            }
            (Self::Steering(steering), false) => {
                SettingsRecordAction::UpsertSteering(SteeringUpsertPayload { steering })
            }
            (Self::Steering(steering), true) => {
                SettingsRecordAction::DeleteSteering(SteeringDeletePayload { id: steering.id })
            }
            (Self::Mcp(mcp_server), false) => {
                SettingsRecordAction::UpsertMcp(McpServerUpsertPayload { mcp_server })
            }
            (Self::Mcp(server), true) => {
                SettingsRecordAction::DeleteMcp(McpServerDeletePayload { id: server.id })
            }
            (Self::Profile(_) | Self::Aspect(..), _) => return None,
        })
    }
}

#[component]
pub(super) fn HostRecordsSettings() -> impl IntoView {
    let state = expect_context::<AppState>();
    view! {
        <For each=move || state.active_local_host_id.get() key=Clone::clone let:host>
            <div class="settings-group settings-record-categories">
                <RecordSection category=Category::Agents host=host.clone() />
                <RecordSection category=Category::Steering host=host.clone() />
                <RecordSection category=Category::Mcp host=host.clone() />
                <RecordSection category=Category::Profiles host=host.clone() />
                <RecordSection category=Category::ReviewAspects host />
            </div>
        </For>
    }
}

#[derive(Clone)]
struct Draft {
    original: Option<Record>,
    record: Record,
}

#[component]
fn RecordSection(category: Category, host: LocalHostId) -> impl IntoView {
    let state = expect_context::<AppState>();
    let records = {
        let state = state.clone();
        let host = host.clone();
        Memo::new(move |_| {
            let mut records = category.records(&state, &host);
            records.sort_by(|a, b| a.name().cmp(b.name()).then_with(|| a.id().cmp(b.id())));
            records
        })
    };
    let projects = {
        let host = host.clone();
        let projects = state.projects;
        Memo::new(move |_| {
            projects.with(|projects| {
                projects
                    .iter()
                    .filter(|entry| entry.local_host_id == host && !entry.project.is_workbench())
                    .map(|entry| (entry.project.id.clone(), entry.project.name.clone()))
                    .collect::<Vec<_>>()
            })
        })
    };
    let connected = {
        let state = state.clone();
        let host = host.clone();
        Signal::derive(move || {
            matches!(
                state.host_connection_status(&host),
                ConnectionStatus::Connected
            )
        })
    };
    let draft = RwSignal::new(None::<Draft>);
    let pending = RwSignal::new(None::<(SettingsWriteId, bool)>);
    let status = RwSignal::new(None::<String>);
    let confirm = RwSignal::new(false);

    Effect::new({
        let writes = state.settings_writes;
        let host = host.clone();
        move |_| {
            let Some((id, delete)) = pending.get() else {
                return;
            };
            let outcome = if !connected.get() {
                Some(Err(
                    "Connection lost before the host confirmed this change.".to_owned(),
                ))
            } else {
                writes.with(|writes| {
                    writes
                        .get(&host)
                        .filter(|write| write.id == id)
                        .and_then(|write| write.outcome.clone())
                })
            };
            if let Some(Err(message)) = &outcome {
                pending.set(None);
                status.set(Some(message.clone()));
                return;
            }
            if let Some(Ok(())) = outcome {
                pending.set(None);
                draft.set(None);
                status.set(Some(if delete { "Deleted" } else { "Saved" }.into()));
            }
        }
    });

    let save = Callback::new({
        let state = state.clone();
        let host = host.clone();
        move |delete: bool| {
            if !connected.get_untracked() || pending.with_untracked(Option::is_some) {
                return;
            }
            let Some(Draft { record, original }) = draft.get_untracked() else {
                return;
            };
            let current = records.with_untracked(|records| {
                records
                    .iter()
                    .find(|item| item.id() == record.id())
                    .cloned()
            });
            if current != original {
                status.set(Some("This item changed on the host. Cancel and reopen it to edit the current version.".into()));
                return;
            }
            if !delete && current.as_ref() == Some(&record) {
                draft.set(None);
                return;
            }
            if let Some((group, value)) = record.setting_value() {
                let path = format!(
                    "{group}/{}",
                    settings_model::escape_pointer_token(record.id())
                );
                let expected = SettingExpectation::Value {
                    value: original
                        .as_ref()
                        .and_then(Record::setting_value)
                        .map_or(Value::Null, |(_, value)| value),
                };
                let op = if delete {
                    SettingOp::Remove { path, expected }
                } else {
                    SettingOp::Replace {
                        path,
                        value,
                        expected,
                    }
                };
                match super::host_settings_editor::begin_write(&state, &host, vec![op]) {
                    Ok(id) => {
                        status.set(None);
                        pending.set(Some((id, delete)));
                    }
                    Err(message) => status.set(Some(message)),
                }
                return;
            }
            let Some(action) = record.catalog_action(delete) else {
                status.set(Some("This item cannot be saved.".into()));
                return;
            };
            match super::host_settings_editor::begin_mutation(
                &state,
                &host,
                FrameKind::SettingsRecordWrite,
                |write_id| SettingsRecordWritePayload { write_id, action },
            ) {
                Ok(id) => {
                    status.set(None);
                    pending.set(Some((id, delete)));
                }
                Err(message) => status.set(Some(message)),
            }
        }
    });

    let (title, section, list, row, empty, empty_text, add) = match category {
        Category::Agents => (
            "Custom agents",
            "settings-custom-agents",
            "settings-custom-agents-list",
            "settings-custom-agent-row",
            "settings-custom-agents-empty",
            "No custom agents configured",
            "Add custom agent",
        ),
        Category::Steering => (
            "Steering",
            "settings-steering",
            "settings-steering-list",
            "settings-steering-row",
            "settings-steering-empty",
            "No steering documents configured",
            "Add steering",
        ),
        Category::Profiles => (
            "Launch profiles",
            "settings-launch-profiles",
            "settings-launch-profiles-list",
            "settings-launch-profile-row",
            "settings-launch-profiles-empty",
            "No custom launch profiles",
            "Add launch profile",
        ),
        Category::ReviewAspects => (
            "Review aspects",
            "settings-review-aspects",
            "settings-review-aspects-list",
            "settings-review-aspect-row",
            "settings-review-aspects-empty",
            "No review aspects configured",
            "Add review aspect",
        ),
        Category::Mcp => (
            "MCP servers",
            "settings-mcp-servers",
            "settings-mcp-servers-list",
            "settings-mcp-server-row",
            "settings-mcp-servers-empty",
            "No MCP servers configured",
            "Add HTTP server",
        ),
    };
    let editing = Memo::new(move |_| draft.with(Option::is_some));
    let skill_map = state.skills_by_host;
    let mcp_map = state.mcp_servers_by_host;
    let has_data = {
        let snapshots = state.host_settings_by_host;
        let host = host.clone();
        move || {
            !matches!(category, Category::Profiles | Category::ReviewAspects)
                || snapshots.with(|snapshots| snapshots.contains_key(&host))
        }
    };
    let record_host = host.clone();
    view! {
        <details class="mobile-settings-category" data-mobile-test=section hidden=move || !has_data()>
            <summary>{title}</summary>
            <Show when=move || !editing.get()>
                <Show when=move || records.with(Vec::is_empty)>
                    <p class="settings-row" data-mobile-test=empty>{empty_text}</p>
                </Show>
                <div class="settings-group settings-list" data-mobile-test=list>
                    {move || records.get().into_iter().map(|record| {
                        let name = record.name().to_owned();
                        let detail = match &record {
                            Record::Agent(_) | Record::Aspect(..) => None,
                            Record::Profile(profile) => Some(super::chat_input::backend_label(profile.backend_kind).into()),
                            Record::Steering(item) => Some(match &item.scope {
                                SteeringScope::Host => "Host-wide".into(),
                                SteeringScope::Project(id) => format!("Project: {}", projects.with(|projects| projects.iter().find(|(project, _)| project == id).map(|(_, name)| name.clone()).unwrap_or_else(|| id.0.clone()))),
                            }),
                            Record::Mcp(item) => Some(match item.transport {
                                McpTransportConfig::Http { .. } => "HTTP".into(),
                                McpTransportConfig::Stdio { .. } => "stdio".into(),
                            }),
                        };
                        if record.editable() {
                            view! {
                                <button type="button" class="settings-item settings-record-button" data-mobile-test=row
                                    disabled=move || !connected.get()
                                    on:click=move |_| {
                                        status.set(None);
                                        draft.set(Some(Draft { original: Some(record.clone()), record: record.clone() }));
                                    }>
                                    <span class="settings-item-title">{name}</span>
                                    {detail.map(|label| view! { <span class="settings-item-subtitle">{label}</span> })}
                                </button>
                            }.into_any()
                        } else {
                            view! {
                                <div class="settings-item" data-mobile-test=row>
                                    <span class="settings-item-title">{name}</span>
                                    <span class="settings-item-subtitle">{detail}</span>
                                </div>
                            }.into_any()
                        }
                    }).collect_view()}
                    <button type="button" class="settings-item settings-record-button" disabled=move || !connected.get()
                        on:click=move |_| {
                            status.set(None);
                            draft.set(Some(Draft { original: None, record: category.new_record() }));
                        }>{add}</button>
                </div>
            </Show>
            <Show when=move || editing.get()>
                <fieldset class="settings-record-form" disabled=move || !connected.get() || pending.with(Option::is_some)>
                    <RecordFields draft projects skill_map mcp_map status host=record_host.clone() />
                    <div class="settings-row settings-edit-actions">
                        <Show when=move || draft.with(|draft| draft.as_ref().and_then(|draft| draft.original.as_ref()).is_some_and(Record::removable))>
                            <button type="button" class="settings-editor-button settings-editor-delete" on:click=move |_| confirm.set(true)>"Delete"</button>
                        </Show>
                        <button type="button" class="settings-editor-button" on:click=move |_| { draft.set(None); status.set(None); }>"Cancel"</button>
                        <button type="button" class="settings-editor-button settings-editor-save" on:click=move |_| save.run(false)>{move || if pending.with(Option::is_some) { "Saving…" } else { "Save" }}</button>
                    </div>
                </fieldset>
            </Show>
            <div class="settings-save-status" role="status">{move || status.get()}</div>
            <ConfirmModal open=confirm title="Delete item?" message="This removes it from the paired host."
                confirm_label="Delete" destructive=true on_confirm=move |_| { confirm.set(false); save.run(true); }
                on_cancel=move |_| confirm.set(false) />
        </details>
    }
}

#[component]
fn RecordFields(
    draft: RwSignal<Option<Draft>>,
    projects: Memo<Vec<(protocol::ProjectId, String)>>,
    skill_map: RwSignal<
        std::collections::HashMap<
            LocalHostId,
            std::collections::HashMap<protocol::SkillId, protocol::Skill>,
        >,
    >,
    mcp_map: RwSignal<
        std::collections::HashMap<
            LocalHostId,
            std::collections::HashMap<McpServerId, McpServerConfig>,
        >,
    >,
    host: LocalHostId,
    status: RwSignal<Option<String>>,
) -> impl IntoView {
    let Some(Draft { record, .. }) = draft.get_untracked() else {
        return ().into_any();
    };
    match record {
        Record::Agent(agent) => {
            let mcp_host = host.clone();
            view! {
                <RecordText label="Name" initial=agent.name on_input=move |value| edit_agent(draft, |agent| agent.name = value) />
                <RecordText label="Description" initial=agent.description on_input=move |value| edit_agent(draft, |agent| agent.description = value) />
                <RecordText label="Instructions" multiline=true initial=agent.instructions.unwrap_or_default()
                    on_input=move |value: String| edit_agent(draft, |agent| agent.instructions = (!value.trim().is_empty()).then_some(value)) />
                <label class="settings-row settings-row-toggle">
                    <span class="settings-label">"Hide from agent picker"</span>
                    <input type="checkbox" class="settings-toggle" checked=agent.hidden
                        on:change=move |event| edit_agent(draft, |agent| agent.hidden = event_target_checked(&event)) />
                </label>
                <label class="settings-row">
                    <span class="settings-label">"Tool policy"</span>
                    <select class="settings-select" on:change=move |event| {
                        edit_agent(draft, |agent| {
                            let tools = match &agent.tool_policy {
                                ToolPolicy::AllowList { tools } | ToolPolicy::DenyList { tools } => tools.clone(),
                                ToolPolicy::Unrestricted => Vec::new(),
                            };
                            agent.tool_policy = match event_target_value(&event).as_str() {
                                "allow" => ToolPolicy::AllowList { tools },
                                "deny" => ToolPolicy::DenyList { tools },
                                "unrestricted" => ToolPolicy::Unrestricted,
                                _ => {
                                    status.set(Some("That tool policy is unavailable.".into()));
                                    return;
                                }
                            };
                        });
                    }>
                        <option value="unrestricted" prop:selected=matches!(agent.tool_policy, ToolPolicy::Unrestricted)>"Unrestricted"</option>
                        <option value="allow" prop:selected=matches!(agent.tool_policy, ToolPolicy::AllowList { .. })>"Allow list"</option>
                        <option value="deny" prop:selected=matches!(agent.tool_policy, ToolPolicy::DenyList { .. })>"Deny list"</option>
                    </select>
                </label>
                <Show when=move || draft.with(|draft| matches!(draft, Some(Draft { record: Record::Agent(agent), .. }) if !matches!(agent.tool_policy, ToolPolicy::Unrestricted)))>
                    <RecordText label="Tools (one per line)" multiline=true initial=draft.with_untracked(|draft| match draft {
                        Some(Draft { record: Record::Agent(agent), .. }) => match &agent.tool_policy {
                            ToolPolicy::AllowList { tools } | ToolPolicy::DenyList { tools } => tools.join("\n"),
                            ToolPolicy::Unrestricted => String::new(),
                        },
                        _ => String::new(),
                    }) on_input=move |value: String| edit_agent(draft, |agent| {
                        if let ToolPolicy::AllowList { tools } | ToolPolicy::DenyList { tools } = &mut agent.tool_policy {
                            *tools = value.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_owned).collect();
                        }
                    }) />
                </Show>
                <details class="mobile-settings-category">
                    <summary>"Installed skills"</summary>
                    <div class="settings-editor-checklist">
                        {move || {
                            let mut skills = skill_map.with(|maps| maps.get(&host).into_iter()
                                .flat_map(|skills| skills.values().map(|skill| (skill.id.clone(), skill.title.clone().unwrap_or_else(|| skill.name.clone()))))
                                .collect::<Vec<_>>());
                            skills.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.0.cmp(&b.0.0)));
                            skills.into_iter().map(|(id, name)| {
                                let check_id = id.clone();
                                view! {
                                    <label>
                                        <input type="checkbox"
                                            prop:checked=move || draft.with(|draft| matches!(draft, Some(Draft { record: Record::Agent(agent), .. }) if agent.skill_ids.contains(&check_id)))
                                            on:change=move |event| edit_agent(draft, |agent| update_selection(&mut agent.skill_ids, &id, event_target_checked(&event))) />
                                        {name}
                                    </label>
                                }
                            }).collect_view()
                        }}
                    </div>
                </details>
                <details class="mobile-settings-category">
                    <summary>"MCP servers"</summary>
                    <div class="settings-editor-checklist">
                        {move || {
                            let mut servers = mcp_map.with(|maps| maps.get(&mcp_host).into_iter()
                                .flat_map(|servers| servers.values().map(|server| (server.id.clone(), server.name.clone())))
                                .collect::<Vec<_>>());
                            servers.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.0.cmp(&b.0.0)));
                            servers.into_iter().map(|(id, name)| {
                                let check_id = id.clone();
                                view! {
                                    <label>
                                        <input type="checkbox"
                                            prop:checked=move || draft.with(|draft| matches!(draft, Some(Draft { record: Record::Agent(agent), .. }) if agent.mcp_server_ids.contains(&check_id)))
                                            on:change=move |event| edit_agent(draft, |agent| update_selection(&mut agent.mcp_server_ids, &id, event_target_checked(&event))) />
                                        {name}
                                    </label>
                                }
                            }).collect_view()
                        }}
                    </div>
                </details>
            }.into_any()
        }
        Record::Steering(steering) => {
            let scope = match steering.scope {
                SteeringScope::Host => String::new(),
                SteeringScope::Project(id) => id.0,
            };
            view! {
                <RecordText label="Title" initial=steering.title on_input=move |value| edit_steering(draft, |item| item.title = value) />
                <label class="settings-row">
                    <span class="settings-label">"Scope"</span>
                    <select class="settings-select" on:change=move |event| {
                        let id = event_target_value(&event);
                        edit_steering(draft, |item| item.scope = if id.is_empty() { SteeringScope::Host } else { SteeringScope::Project(protocol::ProjectId(id)) });
                    }>
                        <option value="" prop:selected=scope.is_empty()>"Host-wide"</option>
                        {move || {
                            let mut options = projects.get();
                            if !scope.is_empty() && !options.iter().any(|(id, _)| id.0 == scope) {
                                options.push((protocol::ProjectId(scope.clone()), "Current project (unavailable)".into()));
                            }
                            options.into_iter().map(|(id, name)| view! {
                                <option prop:selected=id.0 == scope value=id.0>{name}</option>
                            }).collect_view()
                        }}
                    </select>
                </label>
                <RecordText label="Instructions" multiline=true initial=steering.content
                    on_input=move |value| edit_steering(draft, |item| item.content = value) />
            }.into_any()
        }
        Record::Profile(profile) => view! { <ProfileFields draft profile host status /> }.into_any(),
        Record::Aspect(_, aspect) => view! {
            <RecordText label="Name" initial=aspect.name on_input=move |value| edit_aspect(draft, |aspect| aspect.name = value) />
            <RecordText label="Description" initial=aspect.description on_input=move |value| edit_aspect(draft, |aspect| aspect.description = value) />
            <RecordText label="Instructions" multiline=true initial=aspect.instructions
                on_input=move |value| edit_aspect(draft, |aspect| aspect.instructions = value) />
            <label class="settings-row settings-row-toggle">
                <span class="settings-label">"Enabled"</span>
                <input type="checkbox" class="settings-toggle" checked=aspect.enabled
                    on:change=move |event| edit_aspect(draft, |aspect| aspect.enabled = event_target_checked(&event)) />
            </label>
        }.into_any(),
        Record::Mcp(server) => {
            let McpTransportConfig::Http {
                url,
                bearer_token_env_var,
                ..
            } = server.transport
            else {
                return ().into_any();
            };
            view! {
                <RecordText label="Name" initial=server.name on_input=move |value| edit_mcp(draft, |server| server.name = value) />
                <RecordText label="URL" initial=url on_input=move |value| edit_mcp(draft, |server| {
                    if let McpTransportConfig::Http { url, .. } = &mut server.transport { *url = value; }
                }) />
                <RecordText label="Bearer token environment variable" initial=bearer_token_env_var.unwrap_or_default()
                    on_input=move |value: String| edit_mcp(draft, |server| {
                        if let McpTransportConfig::Http { bearer_token_env_var, .. } = &mut server.transport {
                            *bearer_token_env_var = (!value.trim().is_empty()).then_some(value);
                        }
                    }) />
                <label class="settings-row settings-row-toggle">
                    <span class="settings-label">"Allow parallel tool calls"</span>
                    <input type="checkbox" class="settings-toggle" checked=server.supports_parallel_tool_calls
                        on:change=move |event| edit_mcp(draft, |server| server.supports_parallel_tool_calls = event_target_checked(&event)) />
                </label>
            }.into_any()
        }
    }
}

#[component]
fn ProfileFields(
    draft: RwSignal<Option<Draft>>,
    profile: HostLaunchProfileConfig,
    host: LocalHostId,
    status: RwSignal<Option<String>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let backend = Memo::new(move |_| {
        draft.with(|draft| match draft {
            Some(Draft {
                record: Record::Profile(profile),
                ..
            }) => Some(profile.backend_kind),
            _ => None,
        })
    });
    let values = Signal::derive(move || {
        draft.with(|draft| match draft {
            Some(Draft {
                record: Record::Profile(profile),
                ..
            }) => profile.session_settings.clone(),
            _ => Default::default(),
        })
    });
    let existing_profile = draft.with_untracked(|draft| match draft {
        Some(Draft {
            original: Some(Record::Profile(profile)),
            ..
        }) => Some((profile.backend_kind, profile.id.clone())),
        _ => None,
    });
    let schema = Memo::new(move |_| {
        let kind = backend.get()?;
        if let Some((original_backend, id)) = &existing_profile
            && *original_backend == kind
        {
            return state.launch_profile_catalog_by_host.with(|catalogs| {
                let schema = &catalogs
                    .get(&host)?
                    .custom_profile_schemas
                    .iter()
                    .find(|entry| &entry.launch_profile_id == id)?
                    .schema;
                match schema {
                    protocol::SessionSchemaEntry::Ready { schema } => Some(schema.clone()),
                    _ => None,
                }
            });
        }
        state
            .session_schemas_by_host
            .with(|schemas| match schemas.get(&host)?.get(&kind)? {
                protocol::SessionSchemaEntry::Ready { schema } => Some(schema.clone()),
                _ => None,
            })
    });
    let reset = RwSignal::new(0u32);
    view! {
        <RecordText label="Name" initial=profile.label on_input=move |value| edit_profile(draft, |profile| profile.label = value) />
        <RecordText label="Description" initial=profile.description.unwrap_or_default()
            on_input=move |value: String| edit_profile(draft, |profile| profile.description = (!value.trim().is_empty()).then_some(value)) />
        <label class="settings-row">
            <span class="settings-label">"Backend"</span>
            <select class="settings-select" on:change=move |event| {
                if let Ok(kind) = serde_json::from_str::<BackendKind>(&event_target_value(&event)) {
                    edit_profile(draft, |profile| {
                        if profile.backend_kind != kind {
                            profile.backend_kind = kind;
                            profile.session_settings = Default::default();
                        }
                    });
                } else {
                    status.set(Some("That backend is unavailable.".into()));
                }
            }>
                {super::host_settings_editor::BACKENDS.into_iter().filter(|kind| *kind != BackendKind::Kiro)
                    .map(|kind| view! {
                        <option value=json!(kind).to_string() prop:selected=kind == profile.backend_kind>
                            {super::chat_input::backend_label(kind)}
                        </option>
                    }).collect_view()}
            </select>
        </label>
        {move || match schema.get() {
            Some(schema) => view! {
                <super::session_settings::SessionSettingsControls schema values resync=Signal::from(reset)
                    on_change=Callback::new(move |settings| edit_profile(draft, |profile| profile.session_settings = settings)) />
            }.into_any(),
            None => view! { <p class="settings-row">"Session options are unavailable for this backend."</p> }.into_any(),
        }}
    }
}

fn edit_profile(draft: RwSignal<Option<Draft>>, edit: impl FnOnce(&mut HostLaunchProfileConfig)) {
    draft.update(|draft| {
        if let Some(Draft {
            record: Record::Profile(profile),
            ..
        }) = draft
        {
            edit(profile);
        }
    });
}

fn edit_aspect(draft: RwSignal<Option<Draft>>, edit: impl FnOnce(&mut ReviewAspectConfig)) {
    draft.update(|draft| {
        if let Some(Draft {
            record: Record::Aspect(_, aspect),
            ..
        }) = draft
        {
            edit(aspect);
        }
    });
}

fn edit_agent(draft: RwSignal<Option<Draft>>, edit: impl FnOnce(&mut CustomAgent)) {
    draft.update(|draft| {
        if let Some(Draft {
            record: Record::Agent(agent),
            ..
        }) = draft
        {
            edit(agent);
        }
    });
}

fn edit_steering(draft: RwSignal<Option<Draft>>, edit: impl FnOnce(&mut Steering)) {
    draft.update(|draft| {
        if let Some(Draft {
            record: Record::Steering(item),
            ..
        }) = draft
        {
            edit(item);
        }
    });
}

fn edit_mcp(draft: RwSignal<Option<Draft>>, edit: impl FnOnce(&mut McpServerConfig)) {
    draft.update(|draft| {
        if let Some(Draft {
            record: Record::Mcp(server),
            ..
        }) = draft
        {
            edit(server);
        }
    });
}

fn update_selection<T: Clone + PartialEq>(items: &mut Vec<T>, item: &T, selected: bool) {
    if selected {
        if !items.contains(item) {
            items.push(item.clone());
        }
    } else {
        items.retain(|existing| existing != item);
    }
}

#[component]
fn RecordText(
    label: &'static str,
    initial: String,
    #[prop(optional)] multiline: bool,
    #[prop(into)] on_input: Callback<String>,
) -> impl IntoView {
    view! {
        <label class="settings-editor-field">
            <span>{label}</span>
            {if multiline {
                view! { <textarea rows="5" prop:value=initial on:input=move |event| on_input.run(event_target_value(&event)) /> }.into_any()
            } else {
                view! { <input type="text" prop:value=initial on:input=move |event| on_input.run(event_target_value(&event)) /> }.into_any()
            }}
        </label>
    }
}
