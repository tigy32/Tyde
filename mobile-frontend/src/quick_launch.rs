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
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use wasm_bindgen::{JsValue, closure::Closure};

use crate::bridge::web::idb;
use crate::state::{
    AppState, ConnectionStatus, LocalHostId, PendingSubmission, PendingSubmissionState,
    SubmissionTarget,
};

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
    let outbox = Outbox(RwSignal::new(HashMap::new()));
    install_entry_point(state.clone(), outbox);
    deliver_saved_requests(state.clone(), outbox);
    // The shell drops the saved projects of any host missing from a catalog,
    // so nothing is published before the paired hosts are known.
    let catalog = Memo::new(move |_| state.hosts_attached.get().then(|| catalog(&state)));
    Effect::new(move |_| {
        let Some(catalog) = catalog.get() else {
            return;
        };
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

fn install_entry_point(state: AppState, outbox: Outbox) {
    let entry = Closure::<dyn Fn(String) -> js_sys::Promise>::new(move |request: String| {
        let state = state.clone();
        wasm_bindgen_futures::future_to_promise(async move {
            let request: NativeQuickLaunchRequest = serde_json::from_str(&request)
                .map_err(|error| js_sys::Error::new(&format!("Invalid request: {error}")))?;
            let result = launch(&state, outbox, request)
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

/// Requests a Shortcut handed over that no host has been sent yet. Each is
/// stored before anything else happens, so a failed connection, a reload or a
/// closed app never costs the user a dictated request and its screenshot.
#[derive(Clone, Copy)]
struct Outbox(RwSignal<HashMap<String, SavedRequest>>);

#[derive(Clone, Serialize, Deserialize)]
struct StoredRequest {
    request: NativeQuickLaunchRequest,
    /// Set before the request goes on the wire. A sent request found by a
    /// later run may have started an agent, so only the user may resend it.
    sent: bool,
}

#[derive(Clone)]
struct SavedRequest {
    stored: StoredRequest,
    /// A delivery attempt owns this request.
    claimed: bool,
    /// The host stream that already failed to take it; only a newer one is
    /// worth another automatic attempt.
    tried: Option<protocol::StreamPath>,
}

impl Outbox {
    fn key(id: &str) -> String {
        format!("{}{id}", idb::SHORTCUT_KEY_PREFIX)
    }

    async fn store(id: &str, stored: &StoredRequest) -> Result<(), String> {
        let json = serde_json::to_string(stored).map_err(|error| error.to_string())?;
        idb::put(idb::STORE_RECOVERY, &Self::key(id), &json)
            .await
            .map_err(|error| format!("Could not save the request: {error}"))
    }

    /// Stores a request, claimed by the caller.
    async fn save(self, request: NativeQuickLaunchRequest) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().to_string();
        let stored = StoredRequest {
            request,
            sent: false,
        };
        Self::store(&id, &stored).await?;
        self.0.update(|requests| {
            requests.insert(
                id.clone(),
                SavedRequest {
                    stored,
                    claimed: true,
                    tried: None,
                },
            );
        });
        Ok(id)
    }

    /// Adds the requests an earlier run of the app left behind.
    async fn restore(self, state: &AppState) -> Result<(), String> {
        for key in idb::keys(idb::STORE_RECOVERY).await? {
            let Some(id) = key.strip_prefix(idb::SHORTCUT_KEY_PREFIX) else {
                continue;
            };
            if self.0.with_untracked(|requests| requests.contains_key(id)) {
                continue;
            }
            let Some(json) = idb::get(idb::STORE_RECOVERY, &key).await? else {
                continue;
            };
            let stored: StoredRequest = serde_json::from_str(&json)
                .map_err(|_| "A saved Shortcut request could not be read".to_owned())?;
            let host = LocalHostId(stored.request.host_id.clone());
            let journaled = state.pending_submissions.with_untracked(|records| {
                records.values().any(|record| record.human_input_id.0 == id)
            });
            if journaled || host_label(state, &host).is_none() {
                idb::delete(idb::STORE_RECOVERY, &key).await?;
                continue;
            }
            self.0.update(|requests| {
                requests.insert(
                    id.to_owned(),
                    SavedRequest {
                        stored,
                        claimed: false,
                        tried: None,
                    },
                );
            });
        }
        Ok(())
    }

    fn release(self, id: &str, tried: Option<protocol::StreamPath>) {
        self.0.update(|requests| {
            if let Some(saved) = requests.get_mut(id) {
                saved.claimed = false;
                saved.tried = tried;
            }
        });
    }

    /// Drops a request that has another owner now.
    async fn remove(self, id: &str) -> Result<(), String> {
        idb::delete(idb::STORE_RECOVERY, &Self::key(id))
            .await
            .map_err(|error| format!("A saved Shortcut request could not be cleared: {error}"))?;
        self.0.update(|requests| {
            requests.remove(id);
        });
        Ok(())
    }
}

fn host_label(state: &AppState, host: &LocalHostId) -> Option<String> {
    state.paired_hosts.with_untracked(|hosts| {
        hosts
            .iter()
            .find(|paired| paired.local_host_id == *host)
            .map(|paired| paired.host_label.clone())
    })
}

fn report(state: &AppState, message: String) {
    state
        .mobile_shell_error
        .set(Some(crate::state::MobileShellError {
            code: protocol::MobileAccessErrorCode::TransportFailed,
            message,
        }));
}

/// Starts saved requests once their host is selected and bootstrapped.
fn deliver_saved_requests(state: AppState, outbox: Outbox) {
    let restoring = state.clone();
    leptos::task::spawn_local(async move {
        let attached = restoring.hosts_attached;
        until(move || attached.get().then_some(())).await;
        if let Err(error) = outbox.restore(&restoring).await {
            report(&restoring, error);
        }
    });
    Effect::new(move |_| {
        let Some(host) = state.active_local_host_id.get() else {
            return;
        };
        let connected = state
            .connection_statuses
            .with(|statuses| statuses.get(&host) == Some(&ConnectionStatus::Connected));
        if !state.hosts_attached.get()
            || !connected
            || !state.host_bootstrap_applied_for_current_stream(&host)
        {
            return;
        }
        let Some(stream) = state.host_stream_untracked(&host) else {
            return;
        };
        state.host_settings_by_host.track();
        state.launch_profile_catalog_by_host.track();
        if crate::actions::default_spawn_backend(&state, &host, None).is_none() {
            return;
        }
        let ready = outbox.0.with(|requests| {
            requests
                .iter()
                .filter(|(_, saved)| {
                    !saved.claimed
                        && saved.stored.request.host_id == host.0
                        && saved.tried.as_ref() != Some(&stream)
                })
                .map(|(id, saved)| (id.clone(), saved.stored.clone()))
                .collect::<Vec<_>>()
        });
        for (id, stored) in ready {
            outbox.0.update(|requests| {
                if let Some(saved) = requests.get_mut(&id) {
                    saved.claimed = true;
                }
            });
            let (state, stream) = (state.clone(), stream.clone());
            leptos::task::spawn_local(async move {
                if let Err(error) = start(&state, outbox, &id, stored, stream).await {
                    report(&state, error);
                }
            });
        }
    });
}

async fn launch(
    state: &AppState,
    outbox: Outbox,
    request: NativeQuickLaunchRequest,
) -> Result<NativeQuickLaunchResult, String> {
    if request.prompt.trim().is_empty() {
        return Err("Say what the agent should do".into());
    }
    let host = LocalHostId(request.host_id.clone());
    let id = outbox.save(request.clone()).await?;
    let attached = state.hosts_attached;
    tokio::select! {
        () = until(move || attached.get().then_some(())) => {}
        () = crate::app::sleep(CONNECT_WINDOW) => {
            outbox.release(&id, None);
            return Err("Tyde is still loading. Your request is saved and will start once it connects.".into());
        }
    }
    let Some(label) = host_label(state, &host) else {
        outbox.remove(&id).await?;
        return Err("This host is no longer paired with Tyde".into());
    };
    if state.active_local_host_id.get_untracked().as_ref() != Some(&host) {
        outbox.release(&id, None);
        return Err(format!(
            "Your request is saved. Switch to {label} in Tyde to start it."
        ));
    }
    let stream = match bootstrapped_stream(state, &host, &label).await {
        Ok(stream) => stream,
        Err(error) => {
            outbox.release(&id, None);
            return Err(format!(
                "{}. Your request is saved and will start once {label} connects.",
                error.trim_end_matches('.')
            ));
        }
    };
    let stored = StoredRequest {
        request,
        sent: false,
    };
    let agent_id = start(state, outbox, &id, stored, stream).await?;
    Ok(NativeQuickLaunchResult {
        agent_id: agent_id.0,
    })
}

/// Starts a claimed request on a bootstrapped host. On failure the request is
/// back in the outbox if it was never sent, or in the host's recovery cards if
/// it needs the user.
async fn start(
    state: &AppState,
    outbox: Outbox,
    id: &str,
    mut stored: StoredRequest,
    host_stream: protocol::StreamPath,
) -> Result<protocol::AgentId, String> {
    let request = stored.request.clone();
    let host = LocalHostId(request.host_id);
    let label = host_label(state, &host).ok_or("This host is no longer paired with Tyde")?;
    let project = state.projects.with_untracked(|projects| {
        projects
            .iter()
            .find(|info| info.local_host_id == host && info.project.id.0 == request.project_id)
            .map(|info| info.project.clone())
    });
    let Some((backend_kind, launch_profile_id)) =
        crate::actions::default_spawn_backend(state, &host, None)
    else {
        outbox.release(id, None);
        return Err(format!(
            "{label} has no agent backend enabled. Your request is saved and will start once it does."
        ));
    };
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
        project_id: Some(protocol::ProjectId(request.project_id)),
        params: protocol::SpawnAgentParams::New {
            workspace_roots: project
                .iter()
                .flat_map(|project| project.root_paths())
                .map(|root| root.0)
                .collect(),
            prompt: format!("{}\n\n({note})", request.prompt.trim()),
            images,
            backend_kind,
            launch_profile_id,
            cost_hint: None,
            access_mode: Default::default(),
            session_settings: None,
        },
    };
    let input_id = protocol::HumanInputId(id.to_owned());
    let unsendable = if stored.sent {
        Some((
            PendingSubmissionState::DeliveryUnknown,
            None,
            format!("A Shortcut request may not have reached {label}"),
        ))
    } else if project.is_none() {
        let reason = format!("That project no longer exists on {label}");
        Some((
            PendingSubmissionState::NotSent,
            Some(reason.clone()),
            reason,
        ))
    } else {
        None
    };
    if let Some((submission_state, detail, reason)) = unsendable {
        if let Err(error) = hold_for_user(
            state,
            &host,
            input_id.clone(),
            payload,
            submission_state,
            detail,
        )
        .await
        {
            // The outbox still holds the only durable copy.
            forget_submission(state, &input_id);
            outbox.release(id, Some(host_stream));
            return Err(format!("{reason}. {error}"));
        }
        outbox.remove(id).await?;
        return Err(format!("{reason}. Your request is saved in Tyde."));
    }
    stored.sent = true;
    if let Err(error) = Outbox::store(id, &stored).await {
        outbox.release(id, Some(host_stream));
        return Err(error);
    }
    let stream = match host_stream.spawn_child(uuid::Uuid::new_v4()) {
        Ok(stream) => stream,
        Err(error) => {
            outbox.release(id, Some(host_stream));
            return Err(error.to_string());
        }
    };
    let (sender, receiver) = oneshot::channel();
    let key = (host.clone(), stream.clone());
    PENDING_SPAWNS.with(|pending| pending.borrow_mut().insert(key.clone(), sender));
    let sent = crate::send::send_frame_with_custody(
        &host,
        stream,
        protocol::FrameKind::SpawnAgent,
        &payload,
        Some(crate::recovery::InputCustody {
            id: input_id.clone(),
            origin: None,
            draft: None,
        }),
    )
    .await;
    if let Err(error) = sent {
        PENDING_SPAWNS.with(|pending| pending.borrow_mut().remove(&key));
        // A rejected frame never reached the transport, so the outbox keeps
        // the request and the journal's copy of it would be a second owner.
        forget_submission(state, &input_id);
        stored.sent = false;
        let restored = Outbox::store(id, &stored).await;
        outbox.release(id, Some(host_stream));
        restored?;
        return Err(format!(
            "Could not send to {label}: {error}. Your request is saved and will start once {label} reconnects."
        ));
    }
    if let Err(error) = outbox.remove(id).await {
        report(state, error);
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
    match outcome {
        Ok(Ok(agent_id)) => Ok(agent_id),
        Ok(Err(reason)) => {
            let held = hold_for_user(
                state,
                &host,
                input_id,
                payload,
                PendingSubmissionState::NotSent,
                Some(reason.clone()),
            )
            .await;
            let outcome = match held {
                Ok(()) => "Your request is saved in Tyde.".to_owned(),
                Err(error) => error,
            };
            Err(format!("{}. {outcome}", reason.trim_end_matches('.')))
        }
        Err(()) => Err(format!(
            "{label} disconnected before confirming the agent. Check Tyde before sending it again."
        )),
    }
}

fn forget_submission(state: &AppState, id: &protocol::HumanInputId) {
    state.pending_submissions.update(|records| {
        records.retain(|_, record| record.human_input_id != *id);
    });
}

/// Hands a request the host cannot run as asked to the recovery cards, where
/// the user can edit, resend or discard it. Succeeds once that is durable.
async fn hold_for_user(
    state: &AppState,
    host: &LocalHostId,
    human_input_id: protocol::HumanInputId,
    payload: protocol::SpawnAgentPayload,
    submission_state: PendingSubmissionState,
    failure_reason: Option<String>,
) -> Result<(), String> {
    let protocol::SpawnAgentParams::New { prompt, images, .. } = &payload.params else {
        return Err("Only a new chat can be held".into());
    };
    let (text, images) = (prompt.clone(), images.clone().unwrap_or_default());
    let next = state
        .pending_submissions
        .with_untracked(|records| records.keys().map(|id| id.0 + 1).max().unwrap_or(0));
    let local_submission_id = crate::bridge::web::reserve_unsent_submission_id(next);
    let origin = state.mint_submission_origin();
    state.pending_submissions.update(|records| {
        records.retain(|_, record| record.human_input_id != human_input_id);
        records.insert(
            local_submission_id,
            PendingSubmission {
                human_input_id,
                failure_reason,
                action: protocol::HumanInputAction::Send,
                local_submission_id,
                origin,
                local_host_id: host.clone(),
                connection_instance_id: None,
                spawn_payload: Some(payload),
                target: SubmissionTarget::NewChat,
                text,
                images,
                tool_response: None,
                state: submission_state,
            },
        );
    });
    crate::recovery::commit_current().await
}

/// Waits for a usable host stream, reconnecting through failures until
/// [`CONNECT_WINDOW`] closes.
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

    async fn saved_requests() -> Vec<String> {
        idb::keys(idb::STORE_RECOVERY)
            .await
            .unwrap()
            .into_iter()
            .filter(|key| key.starts_with(idb::SHORTCUT_KEY_PREFIX))
            .collect()
    }

    async fn failure(launch: wasm_bindgen_futures::JsFuture) -> Result<String, String> {
        launch
            .await
            .err()
            .ok_or("The Shortcut must report this failure")?
            .dyn_into::<js_sys::Error>()
            .map(|error| String::from(error.message()))
            .map_err(|_| "The failure is not an Error".into())
    }

    /// The Siri shortcut publishes this host's top-level projects to the
    /// native shell, then starts a background agent in the chosen project
    /// once the host has bootstrapped, reporting the server's outcome. It may
    /// run before the client knows its hosts, and a request it cannot deliver
    /// outlives the failure and the app.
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
        let paired = vec![PairedHostSummary {
            local_host_id: host.clone(),
            host_label: "Studio".into(),
            direct_origin: None,
            credential_fingerprint: "fp".into(),
            auto_connect: false,
            last_connected_at_ms: None,
        }];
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
            crate::recovery::begin(&mounted);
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
            let started = launch(serde_json::json!({"host_id": "quick-launch-host",
                "project_id": "aerospace", "prompt": " the ship clips through the wall ",
                "image_jpeg_base64": "c2NyZWVu"}));
            while saved_requests().await.is_empty() {
                next_tick().await;
            }
            check(
                catalogs.length() == 0,
                "A cold start must not publish an empty catalog over the saved projects",
            )?;
            crate::app::apply_paired_hosts_list(&state, paired.clone());
            state.hosts_attached.set(true);
            next_tick().await;
            check(
                published()?.hosts.len() == 1 && published()?.hosts[0].projects.is_none(),
                "Projects are unknown until the host bootstraps",
            )?;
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
            while spawn_frames().is_empty() {
                next_tick().await;
            }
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
            while sent_frames(protocol::FrameKind::Heartbeat).is_empty() {
                next_tick().await;
            }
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
            check(
                failure(rejected).await?
                    == "backend claude is not enabled. Your request is saved in Tyde.",
                "Siri reports the server's reason and that nothing was lost",
            )?;
            let held = state.surfaced_new_chat_submissions(&host);
            check(
                held.len() == 1
                    && held[0].text.starts_with("fix the score")
                    && held[0].state_detail() == "backend claude is not enabled",
                "A refused request waits in the host's recovery cards",
            )?;
            check(
                saved_requests().await.is_empty(),
                "A request the host answered is never sent again",
            )?;

            // A deleted project keeps its identity, so a resend fails openly
            // instead of starting the agent somewhere else.
            let deleted = launch(serde_json::json!({"host_id": "quick-launch-host",
                "project_id": "deleted", "prompt": "add a boss", "image_jpeg_base64": null}));
            while sent_frames(protocol::FrameKind::Heartbeat).len() == 1 {
                next_tick().await;
            }
            let probe: protocol::HeartbeatPayload = sent_frames(protocol::FrameKind::Heartbeat)[1]
                .parse_payload()
                .unwrap();
            crate::dispatch::dispatch_envelope(
                &state,
                &host,
                protocol::Envelope::from_payload(
                    host_stream.clone(),
                    protocol::FrameKind::HeartbeatAck,
                    1,
                    &probe,
                )
                .unwrap(),
            );
            check(
                failure(deleted).await?
                    == "That project no longer exists on Studio. Your request is saved in Tyde.",
                "The Shortcut names the missing project",
            )?;
            let held = state.surfaced_new_chat_submissions(&host);
            check(
                held.len() == 2
                    && held.iter().any(|record| {
                        record.text.starts_with("add a boss")
                            && record.spawn_payload.as_ref().is_some_and(|payload| {
                                payload.project_id == Some(protocol::ProjectId("deleted".into()))
                            })
                    })
                    && spawn_frames().len() == 2,
                "A request for a deleted project is held for the user, not started elsewhere",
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

            // An unreachable host keeps the request, screenshot included.
            state.connection_statuses.update(|statuses| {
                statuses.insert(
                    host.clone(),
                    ConnectionStatus::NeedsAction {
                        code: protocol::MobileAccessErrorCode::UnknownDevice,
                        message: "repair".into(),
                    },
                );
            });
            let unreachable = launch(serde_json::json!({"host_id": "quick-launch-host",
                "project_id": "aerospace", "prompt": "the menu overlaps",
                "image_jpeg_base64": "bWVudQ=="}));
            check(
                failure(unreachable).await?
                    == "Studio needs attention. Open Tyde to reconnect it. Your request is saved \
                        and will start once Studio connects.",
                "The Shortcut says the request was kept",
            )?;
            check(
                spawn_frames().len() == 2 && saved_requests().await.len() == 1,
                "The undelivered request is stored, not sent",
            )?;
            Ok(())
        }
        .await;

        drop(handle);
        let result = match result {
            Ok(()) => {
                // The app is closed and reopened: a new client over the same
                // storage sends the request once its host has bootstrapped.
                // One it was cut off while sending may have started an agent.
                let interrupted = StoredRequest {
                    request: NativeQuickLaunchRequest {
                        host_id: host.0.clone(),
                        project_id: "aerospace".into(),
                        prompt: "the score resets".into(),
                        image_jpeg_base64: None,
                    },
                    sent: true,
                };
                Outbox::store("interrupted", &interrupted).await.unwrap();
                let reopened = AppState::new();
                reopened.projects.set(state.projects.get_untracked());
                crate::app::apply_paired_hosts_list(&reopened, paired);
                let mounted = reopened.clone();
                let container = web_sys::window()
                    .unwrap()
                    .document()
                    .unwrap()
                    .create_element("div")
                    .unwrap()
                    .dyn_into::<web_sys::HtmlElement>()
                    .unwrap();
                let handle = mount_to(container, move || {
                    crate::recovery::begin(&mounted);
                    install(mounted);
                });
                reopened.hosts_attached.set(true);
                let stream = protocol::StreamPath("/host/quick-launch-reopened".into());
                reopened.host_streams.update(|streams| {
                    streams.insert(host.clone(), stream.clone());
                });
                reopened.bootstrapped_host_streams.update(|streams| {
                    streams.insert(host.clone(), stream.clone());
                });
                reopened.connection_statuses.update(|statuses| {
                    statuses.insert(host.clone(), ConnectionStatus::Connected);
                });
                // Enabling a backend on the live connection releases it.
                for _ in 0..5 {
                    saved_requests().await;
                    next_tick().await;
                }
                let waited = spawn_frames().len() == 2;
                reopened
                    .host_settings_by_host
                    .set(state.host_settings_by_host.get_untracked());
                while !saved_requests().await.is_empty() || spawn_frames().len() == 2 {
                    next_tick().await;
                }
                let frames = spawn_frames();
                let payload: protocol::SpawnAgentPayload = frames[2].parse_payload().unwrap();
                let delivered = match payload.params {
                    protocol::SpawnAgentParams::New { prompt, images, .. } => {
                        prompt.starts_with("the menu overlaps\n\n(")
                            && images.is_some_and(|images| images[0].data == "bWVudQ==")
                    }
                    _ => false,
                };
                let held = reopened.surfaced_new_chat_submissions(&host);
                let interrupted_held = held.len() == 1
                    && held[0].text.starts_with("the score resets")
                    && held[0].state == PendingSubmissionState::DeliveryUnknown;
                drop(handle);
                if waited
                    && interrupted_held
                    && frames.len() == 3
                    && frames[2].stream.spawn_parent().as_ref() == Some(&stream)
                    && delivered
                {
                    Ok(())
                } else {
                    Err(
                        "Reopening must start the unsent request once and hold the interrupted one"
                            .to_owned(),
                    )
                }
            }
            failed => failed,
        };
        for key in idb::keys(idb::STORE_RECOVERY).await.unwrap() {
            if key.starts_with(idb::SHORTCUT_KEY_PREFIX)
                || (key.starts_with(idb::RECOVERY_KEY_PREFIX) && key.contains("quick-launch-host"))
            {
                idb::delete(idb::STORE_RECOVERY, &key).await.unwrap();
            }
        }
        js_sys::Reflect::delete_property(&window, &"__tydeQuickLaunch".into()).unwrap();
        js_sys::Reflect::delete_property(&window, &"__tydeNativeHost".into()).unwrap();
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }
}
