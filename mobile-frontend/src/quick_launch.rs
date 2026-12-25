//! Siri / Shortcuts "Start Tyde agent": the native App Intent hands a project,
//! prompt and screenshot to `window.__tydeQuickLaunch`, which starts a new
//! agent directly in that project without navigating the visible client.

use std::cell::RefCell;
use std::collections::HashMap;

use leptos::prelude::*;
use mobile_shell_types::native::{
    NativeEndpoint, NativeQuickLaunchCatalog, NativeQuickLaunchHost, NativeQuickLaunchProject,
    NativeQuickLaunchRequest, NativeQuickLaunchResult,
};
use tokio::sync::oneshot;
use wasm_bindgen::{JsValue, closure::Closure};

use crate::state::{AppState, ConnectionStatus, LocalHostId};

type SpawnOutcome = Result<protocol::AgentId, String>;

thread_local! {
    static PENDING_SPAWNS: RefCell<HashMap<(LocalHostId, protocol::StreamPath), oneshot::Sender<SpawnOutcome>>> =
        RefCell::new(HashMap::new());
}

/// How long a Shortcut keeps trying to reach its host.
const CONNECT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

const SHORTCUT_NOTE: &str = "Sent from an iOS Shortcut; the request may have been dictated.";
const SCREENSHOT_NOTE: &str = "The attached screenshot shows what was on the phone screen when \
the shortcut ran.";

pub fn install(state: AppState) {
    if !crate::native::is_native() {
        return;
    }
    match crate::native::supports_quick_launch() {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            log::error!("quick launch unavailable: {error}");
            return;
        }
    }
    install_entry_point(state.clone());
    let catalog = Memo::new(move |_| catalog(&state));
    Effect::new(move |_| {
        let catalog = catalog.get();
        leptos::task::spawn_local(async move {
            if let Err(error) =
                crate::native::call::<_, ()>(NativeEndpoint::QuickLaunchCatalog, &catalog).await
            {
                log::error!("quick launch catalog publish failed: {error}");
            }
        });
    });
}

fn catalog(state: &AppState) -> NativeQuickLaunchCatalog {
    let bootstrapped = state.bootstrapped_host_streams.get();
    let projects = state.projects.get();
    let hosts = state.paired_hosts.get();
    NativeQuickLaunchCatalog {
        hosts: hosts
            .into_iter()
            .map(|host| NativeQuickLaunchHost {
                projects: bootstrapped.contains_key(&host.local_host_id).then(|| {
                    projects
                        .iter()
                        .filter(|info| {
                            info.local_host_id == host.local_host_id
                                && info.project.parent_project_id().is_none()
                        })
                        .map(|info| NativeQuickLaunchProject {
                            id: info.project.id.0.clone(),
                            name: info.project.name.clone(),
                        })
                        .collect()
                }),
                host_id: host.local_host_id.0,
                label: host.host_label,
            })
            .collect(),
    }
}

fn install_entry_point(state: AppState) {
    let entry = Closure::<dyn Fn(String) -> js_sys::Promise>::new(move |request: String| {
        let state = state.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let request: NativeQuickLaunchRequest = serde_json::from_str(&request)
                .map_err(|error| js_sys::Error::new(&format!("Invalid request: {error}")))?;
            let result = launch(&state, request)
                .await
                .map_err(|error| JsValue::from(js_sys::Error::new(&error)))?;
            serde_json::to_string(&result)
                .map(JsValue::from)
                .map_err(|error| js_sys::Error::new(&error.to_string()).into())
        })
    });
    let Some(window) = web_sys::window() else {
        return;
    };
    if let Err(error) = js_sys::Reflect::set(&window, &"__tydeQuickLaunch".into(), entry.as_ref()) {
        log::error!("quick launch entry point install failed: {error:?}");
    }
    entry.forget();
}

async fn launch(
    state: &AppState,
    request: NativeQuickLaunchRequest,
) -> Result<NativeQuickLaunchResult, String> {
    let host = LocalHostId(request.host_id);
    let label = state
        .paired_hosts
        .with_untracked(|hosts| {
            hosts
                .iter()
                .find(|paired| paired.local_host_id == host)
                .map(|paired| paired.host_label.clone())
        })
        .ok_or("This host is no longer paired with Tyde")?;
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return Err("Say what the agent should do".into());
    }
    let host_stream = bootstrapped_stream(state, &host, &label).await?;
    let project = state
        .projects
        .with_untracked(|projects| {
            projects
                .iter()
                .find(|info| info.local_host_id == host && info.project.id.0 == request.project_id)
                .map(|info| info.project.clone())
        })
        .ok_or_else(|| format!("That project no longer exists on {label}"))?;
    let (backend_kind, launch_profile_id) =
        crate::actions::default_spawn_backend(state, &host, None)
            .ok_or_else(|| format!("{label} has no agent backend enabled"))?;
    let images = request.image_jpeg_base64.map(|data| {
        vec![protocol::ImageData {
            media_type: "image/jpeg".into(),
            data,
        }]
    });
    let note = if images.is_some() {
        format!("{SHORTCUT_NOTE} {SCREENSHOT_NOTE}")
    } else {
        SHORTCUT_NOTE.to_owned()
    };
    let payload = protocol::SpawnAgentPayload {
        launch_context: protocol::AgentLaunchContext::HumanChat,
        name: None,
        custom_agent_id: None,
        parent_agent_id: None,
        project_id: Some(project.id.clone()),
        params: protocol::SpawnAgentParams::New {
            workspace_roots: project
                .root_paths()
                .into_iter()
                .map(|root| root.0)
                .collect(),
            prompt: format!("{prompt}\n\n({note})"),
            images,
            backend_kind,
            launch_profile_id,
            cost_hint: None,
            access_mode: Default::default(),
            session_settings: None,
        },
    };
    let stream = host_stream
        .spawn_child(uuid::Uuid::new_v4())
        .map_err(|error| error.to_string())?;
    let (sender, receiver) = oneshot::channel();
    let key = (host.clone(), stream.clone());
    PENDING_SPAWNS.with(|pending| pending.borrow_mut().insert(key.clone(), sender));
    let sent =
        crate::send::send_frame(&host, stream, protocol::FrameKind::SpawnAgent, &payload).await;
    if let Err(error) = sent {
        PENDING_SPAWNS.with(|pending| pending.borrow_mut().remove(&key));
        return Err(format!("Could not send to {label}: {error}"));
    }
    let watched = (state.clone(), host.clone(), host_stream);
    let disconnected = until(move || {
        let (state, host, host_stream) = &watched;
        let current = state
            .host_streams
            .with(|streams| streams.get(host).cloned());
        (current.as_ref() != Some(host_stream)
            || state.host_connection_status(host) != ConnectionStatus::Connected)
            .then_some(())
    });
    let outcome = tokio::select! {
        outcome = receiver => outcome.map_err(|_| ()),
        () = disconnected => Err(()),
    };
    PENDING_SPAWNS.with(|pending| pending.borrow_mut().remove(&key));
    let agent_id =
        outcome.map_err(|()| format!("{label} disconnected before the agent started"))??;
    Ok(NativeQuickLaunchResult {
        agent_id: agent_id.0,
    })
}

/// Waits for a usable host stream, reconnecting through failures until
/// [`CONNECT_WINDOW`] closes: the dictated request is lost if this gives up.
pub(crate) async fn bootstrapped_stream(
    state: &AppState,
    host: &LocalHostId,
    label: &str,
) -> Result<protocol::StreamPath, String> {
    let last_failure = RefCell::new(None);
    tokio::select! {
        result = connect_until_bootstrapped(state, host, label, &last_failure) => result,
        () = crate::app::sleep(CONNECT_WINDOW) => Err(match last_failure.take() {
            Some(message) => format!("Could not connect to {label}: {message}"),
            None => format!("Could not connect to {label}: it did not answer within a minute"),
        }),
    }
}

async fn connect_until_bootstrapped(
    state: &AppState,
    host: &LocalHostId,
    label: &str,
    last_failure: &RefCell<Option<String>>,
) -> Result<protocol::StreamPath, String> {
    // The transport may have died while the page was suspended, so a
    // connected host proves itself live first. A replacement is applied by
    // the connection actor, so wait until the host leaves the replaced
    // Connected state before judging what to reuse.
    if crate::app::revalidate_shortcut_host(state, host).await {
        let watched = (state.clone(), host.clone());
        until(move || {
            let (state, host) = &watched;
            (state
                .connection_statuses
                .with(|statuses| statuses.get(host).cloned())
                != Some(ConnectionStatus::Connected))
            .then_some(())
        })
        .await;
    }
    loop {
        // A retrying actor keeps its last failure visible during backoff. That
        // is not this request's outcome, so only a live or in-flight attempt
        // is reused; anything else starts a fresh attempt.
        let reuse = matches!(
            state
                .connection_statuses
                .with_untracked(|statuses| statuses.get(host).cloned()),
            Some(
                ConnectionStatus::Connected
                    | ConnectionStatus::Connecting
                    | ConnectionStatus::Bootstrapping
            )
        );
        if !reuse && let Err(error) = crate::bridge::reconnect_paired_host(host).await {
            log::warn!("quick launch could not start connecting to {host}: {error}");
        }
        let watched = (state.clone(), host.clone(), label.to_owned());
        let settled = until(move || {
            let (state, host, label) = &watched;
            match state
                .connection_statuses
                .with(|statuses| statuses.get(host).cloned())
            {
                Some(ConnectionStatus::Connected)
                    if state.host_bootstrap_applied_for_current_stream(host) =>
                {
                    state
                        .host_stream_untracked(host)
                        .map(|stream| Attempt::Settled(Ok(stream)))
                }
                Some(ConnectionStatus::Error(message) | ConnectionStatus::Retrying(message)) => {
                    Some(Attempt::Failed(message))
                }
                Some(ConnectionStatus::NeedsAction { .. }) => Some(Attempt::Settled(Err(format!(
                    "{label} needs attention. Open Tyde to reconnect it."
                )))),
                Some(ConnectionStatus::UpdateRequired { .. }) => Some(Attempt::Settled(Err(
                    format!("{label} needs an update before Tyde can connect."),
                ))),
                _ => None,
            }
        })
        .await;
        match settled {
            Attempt::Settled(result) => return result,
            Attempt::Failed(message) => {
                last_failure.replace(Some(message));
            }
        }
        // The actor's backoff grows to half this window, so each failure gets
        // a fresh attempt at a steady pace instead.
        crate::app::sleep(mobile_pairing::RECONNECT_INITIAL).await;
    }
}

enum Attempt {
    Settled(Result<protocol::StreamPath, String>),
    Failed(String),
}

/// Resolves with the first `Some` the reactive `check` yields; it re-runs
/// whenever a signal it read changes, so the wait is driven by state events.
pub(crate) async fn until<T: 'static>(check: impl Fn() -> Option<T> + 'static) -> T {
    let (sender, receiver) = oneshot::channel();
    let sender = RefCell::new(Some(sender));
    let owner = OwnedEffect(Owner::new());
    owner.0.with(|| {
        Effect::new(move |_| {
            if let Some(value) = check()
                && let Some(sender) = sender.borrow_mut().take()
            {
                let _ = sender.send(value);
            }
        });
    });
    let value = receiver
        .await
        .expect("the waiting effect owns its sender until it resolves");
    drop(owner);
    value
}

struct OwnedEffect(Owner);

impl Drop for OwnedEffect {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

pub fn spawn_published(
    host: &LocalHostId,
    stream: &protocol::StreamPath,
    agent_id: &protocol::AgentId,
) {
    finish(host, stream, Ok(agent_id.clone()));
}

pub fn spawn_failed(host: &LocalHostId, stream: &protocol::StreamPath, message: &str) {
    finish(host, stream, Err(message.to_owned()));
}

fn finish(host: &LocalHostId, stream: &protocol::StreamPath, outcome: SpawnOutcome) {
    let sender =
        PENDING_SPAWNS.with(|pending| pending.borrow_mut().remove(&(host.clone(), stream.clone())));
    if let Some(sender) = sender {
        let _ = sender.send(outcome);
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{PairedHostSummary, ProjectInfo};
    use leptos::mount::mount_to;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    fn project(id: &str, source: serde_json::Value) -> protocol::Project {
        serde_json::from_value(serde_json::json!({"id": id, "name": id, "source": source})).unwrap()
    }

    fn sent_frames(kind: protocol::FrameKind) -> Vec<protocol::Envelope> {
        crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str::<protocol::Envelope>(line).unwrap())
            .filter(|envelope| envelope.kind == kind)
            .collect()
    }

    fn spawn_frames() -> Vec<protocol::Envelope> {
        sent_frames(protocol::FrameKind::SpawnAgent)
    }

    fn launch(request: serde_json::Value) -> wasm_bindgen_futures::JsFuture {
        let window = web_sys::window().unwrap();
        let entry = js_sys::Reflect::get(&window, &"__tydeQuickLaunch".into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .expect("the native client exposes the quick launch entry point");
        let promise = entry
            .call1(&JsValue::NULL, &request.to_string().into())
            .unwrap()
            .dyn_into::<js_sys::Promise>()
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(promise)
    }

    /// The Siri shortcut publishes this host's top-level projects to the
    /// native shell, then starts a background agent in the chosen project
    /// once the host has bootstrapped, reporting the server's outcome.
    #[wasm_bindgen_test]
    async fn shortcut_starts_agent_in_chosen_project_after_bootstrap() {
        let _sends = crate::bridge::test_capture_sends();
        let window = web_sys::window().unwrap();
        let catalogs = js_sys::Array::new();
        let native = js_sys::Object::new();
        js_sys::Reflect::set(
            &native,
            &"version".into(),
            &mobile_shell_types::native::NATIVE_BRIDGE_VERSION.into(),
        )
        .unwrap();
        let post = js_sys::Function::new_with_args(
            "endpoint,payload",
            "if (endpoint === 'quick_launch_catalog') this.catalogs.push(JSON.parse(payload)); return Promise.resolve(null)",
        );
        js_sys::Reflect::set(&native, &"quickLaunch".into(), &true.into()).unwrap();
        js_sys::Reflect::set(&native, &"post".into(), &post).unwrap();
        js_sys::Reflect::set(&native, &"catalogs".into(), &catalogs).unwrap();
        js_sys::Reflect::set(&window, &"__tydeNativeHost".into(), &native).unwrap();

        let state = AppState::new();
        let host = LocalHostId("quick-launch-host".into());
        let host_stream = protocol::StreamPath("/host/quick-launch".into());
        state.paired_hosts.set(vec![PairedHostSummary {
            local_host_id: host.clone(),
            host_label: "Studio".into(),
            direct_origin: None,
            credential_fingerprint: "fp".into(),
            auto_connect: false,
            last_connected_at_ms: None,
        }]);
        state.host_streams.update(|streams| {
            streams.insert(host.clone(), host_stream.clone());
        });
        state.connection_statuses.update(|statuses| {
            statuses.insert(host.clone(), ConnectionStatus::Bootstrapping);
        });
        state.host_settings_by_host.update(|settings| {
            settings.insert(
                host.clone(),
                settings_model::HostSettings {
                    enabled_backends: vec![protocol::BackendKind::Claude],
                    default_backend: Some(protocol::BackendKind::Claude),
                    ..Default::default()
                },
            );
        });
        state.projects.set(vec![
            ProjectInfo {
                local_host_id: host.clone(),
                project: project(
                    "aerospace",
                    serde_json::json!({"kind": "standalone", "roots": ["/games/aerospace"]}),
                ),
            },
            ProjectInfo {
                local_host_id: host.clone(),
                project: project(
                    "aerospace-fix",
                    serde_json::json!({"kind": "git_workbench", "parent_project_id": "aerospace",
                        "branch": "fix", "roots": []}),
                ),
            },
        ]);
        let mounted = state.clone();
        let container = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("div")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        let handle = mount_to(container, move || {
            install(mounted);
        });

        let result: Result<(), String> = async {
            let check = |condition: bool, message: &str| {
                if condition {
                    Ok(())
                } else {
                    Err(message.to_owned())
                }
            };
            let published = || -> Result<NativeQuickLaunchCatalog, String> {
                serde_wasm_bindgen::from_value(catalogs.get(catalogs.length().saturating_sub(1)))
                    .map_err(|_| "No quick launch catalog was published".to_owned())
            };
            next_tick().await;
            check(
                published()?.hosts.len() == 1 && published()?.hosts[0].projects.is_none(),
                "Projects are unknown until the host bootstraps",
            )?;

            let started = launch(serde_json::json!({"host_id": "quick-launch-host",
                "project_id": "aerospace", "prompt": " the ship clips through the wall ",
                "image_jpeg_base64": "c2NyZWVu"}));
            next_tick().await;
            check(
                spawn_frames().is_empty(),
                "Nothing is spawned before the host bootstraps",
            )?;
            state.bootstrapped_host_streams.update(|streams| {
                streams.insert(host.clone(), host_stream.clone());
            });
            state.connection_statuses.update(|statuses| {
                statuses.insert(host.clone(), ConnectionStatus::Connected);
            });
            next_tick().await;
            let catalog = published()?;
            let projects = catalog.hosts[0]
                .projects
                .as_ref()
                .ok_or("Bootstrapped projects missing")?;
            check(
                catalog.hosts[0].label == "Studio"
                    && projects.len() == 1
                    && projects[0].id == "aerospace"
                    && projects[0].name == "aerospace",
                "The catalog lists only top-level projects, not workbenches",
            )?;
            let frames = spawn_frames();
            check(frames.len() == 1, "Bootstrap releases exactly one spawn")?;
            check(
                frames[0].stream.spawn_parent().as_ref() == Some(&host_stream),
                "The agent is spawned on its own child stream",
            )?;
            let payload: protocol::SpawnAgentPayload = frames[0].parse_payload().unwrap();
            check(
                payload.project_id == Some(protocol::ProjectId("aerospace".into())),
                "The agent starts directly in the chosen project",
            )?;
            let protocol::SpawnAgentParams::New {
                workspace_roots,
                prompt,
                images,
                backend_kind,
                ..
            } = payload.params
            else {
                return Err("Quick launch must start a new agent".into());
            };
            check(
                workspace_roots == vec!["/games/aerospace".to_owned()]
                    && backend_kind == protocol::BackendKind::Claude,
                "The agent runs in the project's roots on the host's default backend",
            )?;
            check(
                prompt.starts_with("the ship clips through the wall\n\n(")
                    && prompt.contains("screenshot"),
                "The spoken request leads the prompt, followed by its origin",
            )?;
            check(
                images
                    == Some(vec![protocol::ImageData {
                        media_type: "image/jpeg".into(),
                        data: "c2NyZWVu".into(),
                    }]),
                "The screenshot is attached",
            )?;
            check(
                !state.viewing_chat.get_untracked() && state.active_agent.get_untracked().is_none(),
                "Quick launch leaves the visible client where it was",
            )?;
            let agent: protocol::AgentStartPayload = serde_json::from_value(serde_json::json!({
                "agent_id": "shortcut-agent", "name": "shortcut-agent", "origin": "user",
                "backend_kind": "claude", "workspace_roots": ["/games/aerospace"],
                "project_id": "aerospace", "parent_agent_id": null, "created_at_ms": 0}))
            .unwrap();
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    frames[0].stream.clone(),
                    protocol::FrameKind::AgentStart,
                    0,
                    &agent,
                )
                .unwrap(),
            );
            let result = started.await.map_err(|_| "Successful launch rejected")?;
            let result: NativeQuickLaunchResult =
                serde_json::from_str(&result.as_string().unwrap()).unwrap();
            check(
                result.agent_id == "shortcut-agent",
                "The started agent is reported to Siri",
            )?;

            // A connected host may hold a transport that died while Tyde was
            // suspended: nothing is sent until it answers a liveness probe.
            let rejected = launch(serde_json::json!({"host_id": "quick-launch-host",
                "project_id": "aerospace", "prompt": "fix the score", "image_jpeg_base64": null}));
            next_tick().await;
            check(
                spawn_frames().len() == 1,
                "Nothing is spawned before the host answers the probe",
            )?;
            let probes = sent_frames(protocol::FrameKind::Heartbeat);
            check(
                probes.len() == 1 && probes[0].stream == host_stream,
                "The Shortcut probes its own host",
            )?;
            let joined = std::rc::Rc::new(std::cell::Cell::new(None));
            let joined_result = joined.clone();
            let (joining_state, joining_host) = (state.clone(), host.clone());
            leptos::task::spawn_local(async move {
                joined_result.set(Some(
                    crate::app::revalidate_shortcut_host(&joining_state, &joining_host).await,
                ));
            });
            next_tick().await;
            check(
                sent_frames(protocol::FrameKind::Heartbeat).len() == 1 && spawn_frames().len() == 1,
                "A concurrent probe joins the pending one instead of settling it",
            )?;
            let probe: protocol::HeartbeatPayload = probes[0].parse_payload().unwrap();
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    host_stream.clone(),
                    protocol::FrameKind::HeartbeatAck,
                    0,
                    &probe,
                )
                .unwrap(),
            );
            while spawn_frames().len() == 1 {
                next_tick().await;
            }
            while joined.get().is_none() {
                next_tick().await;
            }
            check(
                joined.get() == Some(false),
                "The joined probe accepts the shared acknowledgement",
            )?;
            let frames = spawn_frames();
            check(frames.len() == 2, "A second request spawns again")?;
            let error = protocol::CommandErrorPayload {
                workbench_reason: None,
                context: None,
                request_id: None,
                stream: frames[1].stream.clone(),
                request_kind: protocol::FrameKind::SpawnAgent,
                operation: "spawn_agent".into(),
                code: protocol::CommandErrorCode::InvalidInput,
                message: "backend claude is not enabled".into(),
                fatal: false,
            };
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    frames[1].stream.clone(),
                    protocol::FrameKind::CommandError,
                    0,
                    &error,
                )
                .unwrap(),
            );
            let failure = rejected
                .await
                .err()
                .ok_or("A server rejection must fail the shortcut")?;
            let message = failure
                .dyn_into::<js_sys::Error>()
                .map_err(|_| "Rejection is not an Error")?;
            check(
                String::from(message.message()) == "backend claude is not enabled",
                "Siri reports the server's reason",
            )?;

            // A probe whose owner requested a replacement hands the Shortcut
            // to that replacement without a second recovery of its own.
            let owner_sent_at = js_sys::Date::now() as u64;
            state.heartbeat_pending_since_by_host.update(|pending| {
                pending.insert(host.clone(), owner_sent_at);
            });
            let failed = std::rc::Rc::new(std::cell::Cell::new(None));
            let failed_result = failed.clone();
            let (failing_state, failing_host) = (state.clone(), host.clone());
            leptos::task::spawn_local(async move {
                failed_result.set(Some(
                    crate::app::revalidate_shortcut_host(&failing_state, &failing_host).await,
                ));
            });
            next_tick().await;
            check(
                failed.get().is_none(),
                "The Shortcut waits on the in-flight probe",
            )?;
            state.settle_heartbeat(
                &host,
                owner_sent_at,
                crate::state::HeartbeatOutcome::ReplacementRequested,
            );
            while failed.get().is_none() {
                next_tick().await;
            }
            check(
                failed.get() == Some(true),
                "A replaced probe sends the Shortcut to the replacement",
            )?;
            check(
                state
                    .heartbeat_round_trip_ms_by_host
                    .with_untracked(|rtts| rtts.contains_key(&host)),
                "The joined Shortcut does not start a second recovery",
            )?;
            Ok(())
        }
        .await;

        drop(handle);
        js_sys::Reflect::delete_property(&window, &"__tydeQuickLaunch".into()).unwrap();
        js_sys::Reflect::delete_property(&window, &"__tydeNativeHost".into()).unwrap();
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }
}
