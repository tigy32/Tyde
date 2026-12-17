use std::collections::BTreeMap;

use leptos::prelude::*;
use protocol::{
    BackendKind, FrameKind, SettingExpectation, SettingOp, SettingsWriteId, SettingsWritePayload,
};
use serde_json::{Value, json};
use wasm_bindgen_futures::spawn_local;

use super::chat_input::backend_label;
use crate::state::{AppState, ConnectionStatus, LocalHostId, SettingsWrite};

pub(super) const BACKENDS: [BackendKind; 9] = [
    BackendKind::Codex,
    BackendKind::Claude,
    BackendKind::Antigravity,
    BackendKind::Hermes,
    BackendKind::Grok,
    BackendKind::Bob,
    BackendKind::Opencode,
    BackendKind::Kiro,
    BackendKind::Muse,
];

type Choices = Vec<(Value, String)>;

#[derive(Clone)]
enum Control {
    Toggle,
    Number,
    Text,
    OptionalText,
    Select(Signal<Choices>),
    Checklist(Signal<Choices>),
    DefaultLaunch(Signal<Vec<protocol::LaunchProfileEntry>>),
    Ordered(Signal<Choices>),
}

#[derive(Clone)]
struct Field {
    label: &'static str,
    path: &'static str,
    control: Control,
}

fn toggle(label: &'static str, path: &'static str) -> Field {
    Field {
        label,
        path,
        control: Control::Toggle,
    }
}

fn number(label: &'static str, path: &'static str) -> Field {
    Field {
        label,
        path,
        control: Control::Number,
    }
}

fn text(label: &'static str, path: &'static str, optional: bool) -> Field {
    Field {
        label,
        path,
        control: if optional {
            Control::OptionalText
        } else {
            Control::Text
        },
    }
}

fn select(label: &'static str, path: &'static str, choices: Choices) -> Field {
    Field {
        label,
        path,
        control: Control::Select(Signal::derive(move || choices.clone())),
    }
}

fn choices<T: serde::Serialize>(values: impl IntoIterator<Item = (T, &'static str)>) -> Choices {
    values
        .into_iter()
        .map(|(value, label)| (json!(value), label.into()))
        .collect()
}

#[component]
pub(super) fn HostSettingsEditor() -> impl IntoView {
    let state = expect_context::<AppState>();
    view! {
        <section class="settings-section mobile-host-section" data-mobile-test="settings-host">
            <h2 class="settings-section-title">{let state = state.clone(); move || state.active_host_label().map_or_else(|| "Host settings".into(), |label| format!("Host settings · {label}"))}</h2>
            <For
                each=move || state.active_local_host_id.get()
                key=Clone::clone
                let:host
            >
                <HostSettingsPages host />
            </For>
            <super::host_records_editor::HostRecordsSettings />
        </section>
    }
}

#[component]
fn HostSettingsPages(host: LocalHostId) -> impl IntoView {
    let state = expect_context::<AppState>();
    let settings = {
        let host = host.clone();
        let source = state.host_settings_by_host;
        Memo::new(move |_| source.with(|map| map.get(&host).map(|settings| json!(settings))))
    };
    let backend_options = choices(BACKENDS.map(|kind| (kind, backend_label(kind))));
    let profiles = {
        let host = host.clone();
        let catalogs = state.launch_profile_catalog_by_host;
        Signal::derive(move || {
            catalogs.with(|map| {
                map.get(&host)
                    .map(|catalog| catalog.entries.clone())
                    .unwrap_or_default()
            })
        })
    };
    let delegation_choices = Signal::derive(move || {
        profiles
            .get()
            .into_iter()
            .filter_map(|entry| match entry {
                protocol::LaunchProfileEntry::Ready { profile } => {
                    Some((json!(profile.id), profile.label))
                }
                protocol::LaunchProfileEntry::Unavailable { .. } => None,
            })
            .collect()
    });
    use protocol::{LearningMode, ReviewMode, ReviewTeamLayout};
    use settings_model::{SupervisorCostTier, VoiceEndpointingSensitivity};
    let groups = [
        (
            "Backends",
            vec![
                Field {
                    label: "Enabled backends",
                    path: "/enabled_backends",
                    control: Control::Checklist(Signal::derive(move || backend_options.clone())),
                },
                Field {
                    label: "Default for new chats",
                    path: "/default_backend",
                    control: Control::DefaultLaunch(profiles),
                },
            ],
        ),
        (
            "Reviews",
            vec![
                toggle("Enable reviews", "/review/enabled"),
                select(
                    "Default review mode",
                    "/review/default_mode",
                    choices(
                        [
                            ReviewMode::Inline,
                            ReviewMode::SingleReviewer,
                            ReviewMode::ReviewTeam,
                        ]
                        .map(|mode| (mode, mode.label())),
                    ),
                ),
                select(
                    "Team layout",
                    "/review/team/layout",
                    choices(
                        [
                            ReviewTeamLayout::PerAspect,
                            ReviewTeamLayout::PerReviewer,
                            ReviewTeamLayout::EveryCombination,
                        ]
                        .map(|mode| (mode, mode.label())),
                    ),
                ),
            ],
        ),
        (
            "Subagents",
            vec![
                toggle("Agent delegation", "/tyde_agent_control_mcp_enabled"),
                number("Maximum delegation depth", "/tyde_agent_control_max_depth"),
                toggle("Complexity tiers", "/complexity_tiers_enabled"),
                Field {
                    label: "Preferred launch profiles",
                    path: "/delegation_launch_profile_order",
                    control: Control::Ordered(delegation_choices),
                },
            ],
        ),
        (
            "AI summaries",
            vec![
                toggle(
                    "Generate agent names",
                    "/background_agent_features/auto_generate_agent_names",
                ),
                toggle(
                    "Agent activity summaries",
                    "/background_agent_features/agent_activity_summaries",
                ),
            ],
        ),
        (
            "Supervisor",
            vec![
                toggle("Enable supervisor", "/supervisor/enabled"),
                toggle(
                    "Supervise restored agents",
                    "/supervisor/supervise_restored_agents",
                ),
                select(
                    "Model tier",
                    "/supervisor/cost_tier",
                    choices([
                        (SupervisorCostTier::Low, "Low"),
                        (SupervisorCostTier::Default, "Default"),
                        (SupervisorCostTier::High, "High"),
                    ]),
                ),
                number(
                    "Maximum follow-ups per task",
                    "/supervisor/max_kicks_per_task",
                ),
                number("Retry attempts", "/supervisor/retry_attempts"),
                toggle(
                    "Interrupt stalled turns",
                    "/supervisor/stall_timeout_enabled",
                ),
                number(
                    "Stall timeout (seconds)",
                    "/supervisor/stall_timeout_seconds",
                ),
                toggle(
                    "Compact completed chats",
                    "/supervisor/auto_compact_on_success",
                ),
                number(
                    "Compaction delay (seconds)",
                    "/supervisor/auto_compact_inactivity_delay_seconds",
                ),
                number(
                    "Minimum context tokens",
                    "/supervisor/auto_compact_min_context_tokens",
                ),
            ],
        ),
        (
            "Usage limits",
            vec![
                toggle("Stop at usage limit", "/usage_limits/enabled"),
                number("Stop at usage (%)", "/usage_limits/stop_used_percent"),
                toggle("Compact at context limit", "/usage_limits/compact_enabled"),
                number(
                    "Compact at context (%)",
                    "/usage_limits/compact_context_percent",
                ),
                toggle(
                    "Auto-start short usage windows",
                    "/usage_limits/auto_start_short_windows",
                ),
                toggle(
                    "Auto-start weekly usage windows",
                    "/usage_limits/auto_start_weekly_windows",
                ),
            ],
        ),
        (
            "Self-improvement",
            vec![
                toggle("Enable self-improvement", "/self_improvement/host/enabled"),
                select(
                    "Mode",
                    "/self_improvement/host/mode",
                    choices([
                        (LearningMode::Suggest, "Suggest"),
                        (LearningMode::Automatic, "Automatic"),
                    ]),
                ),
                toggle("Learn steering", "/self_improvement/host/steering"),
                toggle(
                    "Learn review aspects",
                    "/self_improvement/host/review_aspects",
                ),
            ],
        ),
        (
            "Voice",
            vec![
                toggle("Voice chat", "/voice/enabled"),
                select(
                    "Voice model",
                    "/voice/nova_model",
                    choices([
                        ("amazon.nova-2-sonic-v1:0", "Nova 2 Sonic"),
                        ("amazon.nova-sonic-v1:0", "Nova Sonic v1"),
                    ]),
                ),
                text("AWS profile", "/voice/aws_profile", true),
                text("AWS region", "/voice/aws_region", true),
                select(
                    "Turn ending",
                    "/voice/endpointing_sensitivity",
                    choices([
                        (VoiceEndpointingSensitivity::High, "Fast"),
                        (VoiceEndpointingSensitivity::Medium, "Balanced"),
                        (VoiceEndpointingSensitivity::Low, "Patient"),
                    ]),
                ),
                toggle("Dictation", "/voice/dictation_enabled"),
                text("Dictation region", "/voice/dictation_region", true),
                text(
                    "Dictation language code",
                    "/voice/dictation_language_code",
                    false,
                ),
            ],
        ),
        (
            "Host preferences",
            vec![
                toggle("Restore agents on restart", "/resume_previous_agents"),
                toggle("Pause swarms on restart", "/pause_swarms_on_restart"),
                toggle("Code intelligence", "/code_intel/enabled"),
            ],
        ),
    ];
    let group_views = groups
        .into_iter()
        .map(|(title, fields)| {
            let host = host.clone();
            view! { <SettingsGroup title fields host settings /> }
        })
        .collect_view();
    view! {
        <div class="settings-group mobile-host-settings" hidden=move || settings.with(Option::is_none)>{group_views}</div>
    }
}

#[derive(Clone)]
struct Edit {
    before: Value,
    after: Value,
    number_label: Option<&'static str>,
}

impl Edit {
    fn value(&self) -> Result<Value, String> {
        if let Some(label) = self.number_label {
            let parsed = self.after.as_str().and_then(|raw| raw.parse::<u64>().ok());
            parsed
                .map(|number| json!(number))
                .ok_or_else(|| format!("{label} needs a whole number."))
        } else {
            Ok(self.after.clone())
        }
    }
}

#[component]
fn SettingsGroup(
    title: &'static str,
    fields: Vec<Field>,
    host: LocalHostId,
    settings: Memo<Option<Value>>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let draft = RwSignal::new(BTreeMap::<&'static str, Edit>::new());
    let write_id = RwSignal::new(None::<SettingsWriteId>);
    let status = RwSignal::new(None::<Result<(), String>>);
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
    let busy = {
        let writes = state.settings_writes;
        let host = host.clone();
        Signal::derive(move || {
            writes.with(|writes| {
                writes
                    .get(&host)
                    .is_some_and(|write| write.outcome.is_none())
            })
        })
    };
    Effect::new({
        let host = host.clone();
        let writes = state.settings_writes;
        move |_| {
            let Some(id) = write_id.get() else {
                return;
            };
            if !connected.get() {
                let message = "Connection lost before the host confirmed this save.";
                write_id.set(None);
                status.set(Some(Err(message.into())));
                writes.update(|entries| {
                    if let Some(write) = entries.get_mut(&host)
                        && write.id == id
                        && write.outcome.is_none()
                    {
                        write.outcome = Some(Err(message.into()));
                    }
                });
                return;
            }
            if let Some(result) = writes.with(|entries| {
                entries
                    .get(&host)
                    .filter(|write| write.id == id)
                    .and_then(|write| write.outcome.clone())
            }) {
                if result.is_ok() {
                    draft.set(BTreeMap::new());
                }
                write_id.set(None);
                status.set(Some(result));
            }
        }
    });
    let save = move |_| {
        if !connected.get_untracked() || busy.get_untracked() {
            return;
        }
        let ops = draft.with_untracked(|edits| {
            edits
                .iter()
                .map(|(&path, edit)| {
                    Ok(SettingOp::Replace {
                        path: path.into(),
                        value: edit.value()?,
                        expected: SettingExpectation::Value {
                            value: edit.before.clone(),
                        },
                    })
                })
                .collect::<Result<Vec<_>, String>>()
        });
        let ops = match ops {
            Ok(ops) if !ops.is_empty() => ops,
            Ok(_) => return,
            Err(message) => {
                status.set(Some(Err(message)));
                return;
            }
        };
        match begin_write(&state, &host, ops) {
            Ok(id) => {
                status.set(None);
                write_id.set(Some(id));
            }
            Err(message) => status.set(Some(Err(message))),
        }
    };
    let fields = fields
        .into_iter()
        .map(|field| view! { <SettingField field settings draft status /> })
        .collect_view();
    view! {
        <details class="mobile-settings-category">
            <summary>{title}</summary>
            <fieldset disabled=move || !connected.get() || busy.get()>
                {fields}
                <div class="settings-row settings-edit-actions">
                    <button type="button" class="settings-editor-button" disabled=move || draft.with(BTreeMap::is_empty)
                        on:click=move |_| { draft.set(BTreeMap::new()); status.set(None); }>"Discard"</button>
                    <button type="button" class="settings-editor-button settings-editor-save" disabled=move || draft.with(BTreeMap::is_empty)
                        on:click=save>{move || if write_id.get().is_some() { "Saving…" } else { "Save" }}</button>
                </div>
            </fieldset>
            <div role="status" class="settings-save-status">{move || status.get().map(|result| match result {
                Ok(()) => "Saved".to_owned(),
                Err(message) => message,
            })}</div>
        </details>
    }
}

pub(super) fn begin_write(
    state: &AppState,
    host: &LocalHostId,
    ops: Vec<SettingOp>,
) -> Result<SettingsWriteId, String> {
    begin_mutation(state, host, FrameKind::SettingsWrite, |write_id| {
        SettingsWritePayload { write_id, ops }
    })
}

pub(super) fn begin_mutation<T: serde::Serialize + 'static>(
    state: &AppState,
    host: &LocalHostId,
    kind: FrameKind,
    payload: impl FnOnce(SettingsWriteId) -> T,
) -> Result<SettingsWriteId, String> {
    if state.settings_writes.with_untracked(|writes| {
        writes
            .get(host)
            .is_some_and(|write| write.outcome.is_none())
    }) {
        return Err("Another settings change is still saving.".into());
    }
    let id = SettingsWriteId(uuid::Uuid::new_v4().to_string());
    state.settings_writes.update(|writes| {
        writes.insert(
            host.clone(),
            SettingsWrite {
                id: id.clone(),
                request_kind: kind,
                outcome: None,
            },
        );
    });
    let host = host.clone();
    let state = state.clone();
    let write_id = id.clone();
    let payload = payload(write_id.clone());
    spawn_local(async move {
        if let Err(message) = crate::actions::send_host_action(&state, &host, kind, &payload).await
        {
            state.settings_writes.update(|writes| {
                if let Some(write) = writes.get_mut(&host)
                    && write.id == write_id
                    && write.outcome.is_none()
                {
                    write.outcome = Some(Err(message));
                }
            });
        }
    });
    Ok(id)
}

#[component]
fn SettingField(
    field: Field,
    settings: Memo<Option<Value>>,
    draft: RwSignal<BTreeMap<&'static str, Edit>>,
    status: RwSignal<Option<Result<(), String>>>,
) -> impl IntoView {
    let Field {
        label,
        path,
        control,
    } = field;
    let current = move || read_setting(settings, path);
    let value = move || {
        draft
            .with(|edits| edits.get(path).map(|edit| edit.after.clone()))
            .unwrap_or_else(current)
    };
    let number_label = matches!(control, Control::Number).then_some(label);
    let change = move |after: Value| {
        let before = current();
        draft.update(|edits| {
            let before = edits.get(path).map_or(before, |edit| edit.before.clone());
            let edit = Edit {
                before,
                after,
                number_label,
            };
            if edit.value().is_ok_and(|value| value == edit.before) {
                edits.remove(path);
            } else {
                edits.insert(path, edit);
            }
        });
        status.set(None);
    };
    match control {
        Control::Toggle => view! {
            <label class="settings-row settings-row-toggle" data-mobile-test="settings-row">
                <span class="settings-label">{label}</span>
                <input type="checkbox" class="settings-toggle" prop:checked=move || value() == json!(true)
                    on:change=move |event| change(json!(event_target_checked(&event))) />
            </label>
        }.into_any(),
        Control::Number => view! {
            <label class="settings-row" data-mobile-test="settings-row">
                <span class="settings-label">{label}</span>
                <input type="number" min="0" class="settings-select" prop:value=move || { let value = value(); value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string()) }
                    on:input=move |event| change(json!(event_target_value(&event))) />
            </label>
        }.into_any(),
        Control::Text | Control::OptionalText => {
            let optional = matches!(control, Control::OptionalText);
            view! {
                <label class="settings-row" data-mobile-test="settings-row">
                    <span class="settings-label">{label}</span>
                    <input type="text" class="settings-select" prop:value=move || value().as_str().unwrap_or_default().to_owned()
                        on:input=move |event| {
                            let text = event_target_value(&event);
                            change(if optional && text.is_empty() { Value::Null } else { json!(text) });
                        } />
                </label>
            }.into_any()
        }
        Control::Select(choices) => view! {
            <label class="settings-row" data-mobile-test="settings-row">
                <span class="settings-label">{label}</span>
                <select class="settings-select"
                    on:change=move |event| match serde_json::from_str(&event_target_value(&event)) {
                        Ok(value) => change(value),
                        Err(_) => status.set(Some(Err(format!("Invalid {label} option.")))),
                    }>
                    {move || {
                        let selected = value();
                        let mut options = choices.get();
                        if !options.iter().any(|(value, _)| *value == selected) {
                            options.push((selected.clone(), "Unavailable".into()));
                        }
                        options.into_iter().map(|(value, name)| {
                            view! { <option value=value.to_string() prop:selected=value == selected>{name}</option> }
                        }).collect_view()
                    }}
                </select>
            </label>
        }.into_any(),
        Control::DefaultLaunch(profiles) => view! { <DefaultLaunchField profiles settings draft status /> }.into_any(),
        Control::Ordered(choices) => view! {
            <OrderedChoices label choices values=Signal::derive(move || value().as_array().cloned().unwrap_or_default())
                on_change=Callback::new(move |values: Vec<Value>| change(json!(values))) />
        }.into_any(),
        Control::Checklist(choices) => view! {
            <div role="group" aria-label=label class="settings-editor-checklist">
                {move || choices.get().into_iter().map(|(option, name)| {
                    let checked_option = option.clone();
                    view! {
                        <label>
                            <input type="checkbox" prop:checked=move || value().as_array().is_some_and(|values| values.contains(&checked_option))
                                on:change=move |event| {
                                    let mut items = value().as_array().cloned().unwrap_or_default();
                                    if event_target_checked(&event) { items.push(option.clone()); }
                                    else { items.retain(|item| item != &option); }
                                    change(json!(items));
                                } />
                            {name}
                        </label>
                    }
                }).collect_view()}
            </div>
        }.into_any(),
    }
}

#[component]
fn OrderedChoices(
    label: &'static str,
    choices: Signal<Choices>,
    values: Signal<Vec<Value>>,
    on_change: Callback<Vec<Value>>,
) -> impl IntoView {
    view! {
        <div class="settings-ordered">
            <h3>{label}</h3>
            <ol>
                {move || {
                    let items = values.get();
                    let last = items.len().saturating_sub(1);
                    let choices = choices.get();
                    items.into_iter().enumerate().map(|(index, id)| {
                        let name = choices.iter().find(|(value, _)| value == &id).map(|(_, label)| label.clone())
                            .unwrap_or_else(|| format!("{} (unavailable)", id.as_str().unwrap_or("Profile")));
                        let up = id.clone();
                        let down = id.clone();
                        view! {
                            <li>
                                <span>{name.clone()}</span>
                                <button type="button" class="settings-editor-button" aria-label=format!("Move {name} up")
                                    disabled=index == 0 on:click=move |_| {
                                        let mut items = values.get_untracked();
                                        if let Some(index) = items.iter().position(|item| item == &up) && index > 0 {
                                            items.swap(index, index - 1);
                                            on_change.run(items);
                                        }
                                    }>"↑"</button>
                                <button type="button" class="settings-editor-button" aria-label=format!("Move {name} down")
                                    disabled=index == last on:click=move |_| {
                                        let mut items = values.get_untracked();
                                        if let Some(index) = items.iter().position(|item| item == &down) && index + 1 < items.len() {
                                            items.swap(index, index + 1);
                                            on_change.run(items);
                                        }
                                    }>"↓"</button>
                                <button type="button" class="settings-editor-button" aria-label=format!("Remove {name} from preferences")
                                    on:click=move |_| {
                                        let mut items = values.get_untracked();
                                        items.retain(|item| item != &id);
                                        on_change.run(items);
                                    }>"×"</button>
                            </li>
                        }
                    }).collect_view()
                }}
            </ol>
            <label class="settings-row">
                <span class="settings-label">"Add profile"</span>
                <select class="settings-select" on:change=move |event| {
                    let raw = event_target_value(&event);
                    if let Ok(id) = serde_json::from_str::<Value>(&raw) {
                        let mut items = values.get_untracked();
                        if !items.contains(&id) && choices.with_untracked(|choices| choices.iter().any(|(value, _)| value == &id)) {
                            items.push(id);
                            on_change.run(items);
                        }
                    }
                }>
                    <option value="" prop:selected=move || { let _ = values.get(); true }>"Choose"</option>
                    {move || {
                        let selected = values.get();
                        choices.get().into_iter().filter(|(id, _)| !selected.contains(id)).map(|(id, label)| {
                            view! { <option value=id.to_string()>{label}</option> }
                        }).collect_view()
                    }}
                </select>
            </label>
        </div>
    }
}

fn read_setting(settings: Memo<Option<Value>>, path: &str) -> Value {
    settings.with(|doc| {
        doc.as_ref()
            .and_then(|doc| doc.pointer(path))
            .cloned()
            .unwrap_or(Value::Null)
    })
}

#[component]
fn DefaultLaunchField(
    profiles: Signal<Vec<protocol::LaunchProfileEntry>>,
    settings: Memo<Option<Value>>,
    draft: RwSignal<BTreeMap<&'static str, Edit>>,
    status: RwSignal<Option<Result<(), String>>>,
) -> impl IntoView {
    const BACKEND: &str = "/default_backend";
    const PROFILE: &str = "/default_launch_profile_id";
    let read = move |path| {
        draft
            .with(|edits| edits.get(path).map(|edit| edit.after.clone()))
            .unwrap_or_else(|| read_setting(settings, path))
    };
    let options = Memo::new(move |_| {
        let enabled = read("/enabled_backends");
        let mut options = vec![(json!([null, null]), "No default".to_owned())];
        if let Some(enabled) = enabled.as_array() {
            options.extend(
                BACKENDS
                    .into_iter()
                    .filter(|kind| enabled.contains(&json!(kind)))
                    .map(|kind| (json!([kind, null]), backend_label(kind).into())),
            );
            options.extend(profiles.get().into_iter().filter_map(|entry| {
                if let protocol::LaunchProfileEntry::Ready { profile } = entry
                    && enabled.contains(&json!(profile.backend_kind))
                    && (profile.kind == protocol::LaunchProfileKind::Custom
                        || read(PROFILE) == json!(profile.id))
                {
                    return Some((json!([profile.backend_kind, profile.id]), profile.label));
                }
                None
            }));
        }
        options
    });
    view! {
        <label class="settings-row" data-mobile-test="settings-row">
            <span class="settings-label">"Default for new chats"</span>
            <select class="settings-select" on:change=move |event| {
                let raw = event_target_value(&event);
                if let Ok(pair) = serde_json::from_str::<[Value; 2]>(&raw)
                    && options.with_untracked(|options| options.iter().any(|(value, _)| *value == json!(pair)))
                {
                    let changes = [(BACKEND, pair[0].clone()), (PROFILE, pair[1].clone())];
                    let originals = [read_setting(settings, BACKEND), read_setting(settings, PROFILE)];
                    draft.update(|edits| {
                        let changes = changes.into_iter().zip(originals).map(|((path, after), original)| {
                            let before = edits.get(path).map_or(original, |edit| edit.before.clone());
                            (path, Edit { before, after, number_label: None })
                        }).collect::<Vec<_>>();
                        if changes.iter().all(|(_, edit)| edit.before == edit.after) {
                            edits.remove(BACKEND);
                            edits.remove(PROFILE);
                        } else {
                            edits.extend(changes);
                        }
                    });
                    status.set(None);
                } else {
                    status.set(Some(Err("That launch choice is no longer available.".into())));
                }
            }>
                {move || {
                    let current = json!([read(BACKEND), read(PROFILE)]);
                    let mut options = options.get();
                    if !options.iter().any(|(value, _)| *value == current) {
                        options.push((current.clone(), "Unavailable".into()));
                    }
                    options.into_iter().map(|(value, label)| {
                        let unavailable = label == "Unavailable";
                        view! { <option value=value.to_string() prop:selected=value == current disabled=unavailable>{label}</option> }
                    }).collect_view()
                }}
            </select>
        </label>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use leptos::mount::mount_to;
    use leptos::task::tick;
    use protocol::{
        Envelope, SettingsErrorCode, SettingsFieldError, SettingsWriteResultPayload, StreamPath,
    };
    use settings_model::{HostSettings, HostSettingsPayload};
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    #[wasm_bindgen_test]
    async fn host_settings_wait_for_confirmation_and_retain_a_conflicting_draft() {
        let _capture = crate::bridge::test_capture_sends();
        let state = AppState::new();
        let host = LocalHostId("settings-edit-host".into());
        let stream = StreamPath("/host/settings-edit".into());
        state.active_local_host_id.set(Some(host.clone()));
        state.host_streams.update(|streams| {
            streams.insert(host.clone(), stream.clone());
        });
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Connected);
        });
        let initial = HostSettings::default();
        let send = |kind, seq, payload: Value| {
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                Envelope {
                    stream: stream.clone(),
                    kind,
                    seq,
                    payload,
                },
            );
        };
        send(
            FrameKind::HostSettings,
            0,
            json!(HostSettingsPayload {
                settings: initial.clone(),
                etag: "initial".into(),
                configured_secrets: Vec::new(),
            }),
        );

        let document = web_sys::window().unwrap().document().unwrap();
        let container: web_sys::HtmlElement =
            document.create_element("div").unwrap().dyn_into().unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        let scope = state.clone();
        let mounted = mount_to(container.clone(), move || {
            provide_context(scope.clone());
            view! { <HostSettingsEditor /> }
        });
        tick().await;

        let details = container.query_selector_all("details").unwrap();
        let supervisor: web_sys::HtmlDetailsElement = (0..details.length())
            .filter_map(|i| {
                details
                    .item(i)?
                    .dyn_into::<web_sys::HtmlDetailsElement>()
                    .ok()
            })
            .find(|details| {
                details
                    .first_element_child()
                    .unwrap()
                    .text_content()
                    .as_deref()
                    == Some("Supervisor")
            })
            .expect("Supervisor editor");
        supervisor.set_open(true);
        let input: web_sys::HtmlInputElement = supervisor
            .query_selector("input[type='number']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let edit = |value: &str| {
            input.set_value(value);
            input
                .dispatch_event(&web_sys::Event::new("input").unwrap())
                .unwrap();
        };
        let save: web_sys::HtmlElement = supervisor
            .query_selector("button.settings-editor-save")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let status = supervisor
            .query_selector("[role='status']")
            .unwrap()
            .unwrap();
        let sent_write = || {
            let envelope: Envelope = crate::bridge::test_sent_lines()
                .iter()
                .filter_map(|line| serde_json::from_str::<Envelope>(line).ok())
                .filter(|envelope| envelope.kind == FrameKind::SettingsWrite)
                .last()
                .expect("mobile settings command");
            assert_eq!(envelope.stream, stream);
            envelope.parse_payload::<SettingsWritePayload>().unwrap()
        };

        assert_eq!(input.value(), "3");
        edit("4");
        tick().await;
        save.click();
        tick().await;
        let attempted = sent_write();
        assert_eq!(
            attempted.ops,
            [SettingOp::Replace {
                path: "/supervisor/max_kicks_per_task".into(),
                value: json!(4),
                expected: SettingExpectation::Value { value: json!(3) },
            }]
        );
        assert!(input.matches(":disabled").unwrap());
        assert_eq!(save.text_content().as_deref(), Some("Saving…"));
        let mut concurrent = initial;
        concurrent.supervisor.max_kicks_per_task = 2;
        send(
            FrameKind::HostSettings,
            1,
            json!(HostSettingsPayload {
                settings: concurrent.clone(),
                etag: "concurrent".into(),
                configured_secrets: Vec::new(),
            }),
        );

        send(
            FrameKind::SettingsWriteResult,
            2,
            json!(SettingsWriteResultPayload {
                write_id: attempted.write_id.clone(),
                applied: false,
                current_etag: "concurrent".into(),
                field_errors: vec![SettingsFieldError {
                    pointer: "/supervisor/max_kicks_per_task".into(),
                    code: SettingsErrorCode::Conflict,
                    message: "The setting changed on the host.".into(),
                }],
            }),
        );
        tick().await;
        assert_eq!(
            status.text_content().as_deref(),
            Some("The setting changed on the host.")
        );
        assert_eq!(
            input.value(),
            "4",
            "a rejection must preserve the unsaved edit"
        );
        let discard = supervisor
            .query_selector_all("button")
            .unwrap()
            .item(0)
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        assert_eq!(discard.text_content().as_deref(), Some("Discard"));
        discard.click();
        tick().await;
        assert_eq!(input.value(), "2");
        edit("4");
        tick().await;
        save.click();
        tick().await;
        let retry = sent_write();
        assert!(retry.write_id != attempted.write_id);
        assert_eq!(
            retry.ops[0].expected(),
            &SettingExpectation::Value { value: json!(2) }
        );
        let mut committed = concurrent;
        committed.supervisor.max_kicks_per_task = 4;
        send(
            FrameKind::HostSettings,
            3,
            json!(HostSettingsPayload {
                settings: committed,
                etag: "committed".into(),
                configured_secrets: Vec::new(),
            }),
        );
        send(
            FrameKind::SettingsWriteResult,
            4,
            json!(SettingsWriteResultPayload {
                write_id: retry.write_id,
                applied: true,
                current_etag: "committed".into(),
                field_errors: Vec::new(),
            }),
        );
        tick().await;
        assert_eq!(status.text_content().as_deref(), Some("Saved"));
        assert_eq!(input.value(), "4");
        assert!(
            save.matches(":disabled").unwrap(),
            "the confirmed edit is no longer dirty"
        );

        drop(mounted);
        container.remove();
    }
}
