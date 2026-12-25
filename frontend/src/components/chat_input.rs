use std::cell::RefCell;
use std::rc::Rc;

use js_sys::Promise;
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::actions::spawn_new_chat;
use crate::components::inflight_tray::InflightTray;
use crate::components::session_settings::session_settings_views;
use crate::send::send_frame;
use crate::state::{
    ActiveAgentRef, AppState, ComposerHandle, ConnectionStatus, DefaultSendAction, PendingImage,
    PendingTeamMember,
};

use protocol::{
    AgentOrigin, BackendKind, BackendSetupStatus, FrameKind, ImageData, InterruptPayload,
    SendMessagePayload, SlashCommand, StreamPath,
};

fn target_instance_stream(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> Option<StreamPath> {
    let active_agent = agent_ref.get_untracked()?;
    let agents = state.agents.get_untracked();
    agents
        .iter()
        .find(|a| {
            a.host_id == active_agent.host_id
                && a.agent_id == active_agent.agent_id
                && a.fatal_error.is_none()
        })
        .map(|a| a.instance_stream.clone())
}

fn resize_composer(textarea: &web_sys::HtmlTextAreaElement, measure: &web_sys::HtmlElement) {
    measure.set_text_content(Some(&format!("{}\u{200b}", textarea.value())));
    let measure_style = measure.style();
    let _ = measure_style.set_property("width", &format!("{}px", textarea.offset_width()));
    let scroll_height = measure.scroll_height();
    let border_height = textarea.offset_height() - textarea.client_height();
    let desired_height = format!("{}px", scroll_height + border_height);
    let style = web_sys::HtmlElement::from(textarea.clone()).style();
    if style.get_property_value("height").ok().as_deref() != Some(desired_height.as_str()) {
        let _ = style.set_property("height", &desired_height);
    }
    let overflow = if textarea.scroll_height() > textarea.client_height() {
        "auto"
    } else {
        "hidden"
    };
    let _ = style.set_property("overflow-y", overflow);
}

fn target_instance_stream_tracked(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> Option<StreamPath> {
    let active_agent = agent_ref.get()?;
    state.agents.with(|agents| {
        agents
            .iter()
            .find(|a| {
                a.host_id == active_agent.host_id
                    && a.agent_id == active_agent.agent_id
                    && a.fatal_error.is_none()
            })
            .map(|a| a.instance_stream.clone())
    })
}

fn chat_target_ready_tracked(state: &AppState, agent_ref: Signal<Option<ActiveAgentRef>>) -> bool {
    if agent_ref.get().is_some() {
        target_instance_stream_tracked(state, agent_ref).is_some()
    } else {
        true
    }
}

fn selected_backend_kind(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> Option<BackendKind> {
    if let Some(active_agent) = agent_ref.get_untracked() {
        let agents = state.agents.get_untracked();
        if let Some(agent) = agents
            .iter()
            .find(|a| a.host_id == active_agent.host_id && a.agent_id == active_agent.agent_id)
        {
            return Some(agent.backend_kind);
        }
    }

    let draft = composer.backend_override.get_untracked();
    draft.or_else(|| {
        state
            .chat_context_host_settings_untracked()
            .and_then(|settings| {
                settings
                    .default_backend
                    .or_else(|| settings.enabled_backends.first().copied())
            })
    })
}

fn selected_backend_kind_tracked(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> Option<BackendKind> {
    if let Some(active_agent) = agent_ref.get() {
        let backend = state.agents.with(|agents| {
            agents
                .iter()
                .find(|a| a.host_id == active_agent.host_id && a.agent_id == active_agent.agent_id)
                .map(|a| a.backend_kind)
        });
        if let Some(backend) = backend {
            return Some(backend);
        }
    }

    let draft = composer.backend_override.get();
    draft.or_else(|| {
        state.chat_context_host_settings().and_then(|settings| {
            settings
                .default_backend
                .or_else(|| settings.enabled_backends.first().copied())
        })
    })
}

fn target_agent_is_initializing_tracked(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> bool {
    let Some(active_agent) = agent_ref.get() else {
        return false;
    };
    // `with` reads through the signal without cloning the inner
    // `Vec<AgentInfo>`. The previous `state.agents.get()` cloned the
    // whole list every time this helper ran — and ui_mode Memo
    // re-runs on every chat_input keystroke, so a dozen agents +
    // a fast typer = a Vec clone per character.
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == active_agent.host_id
                && agent.agent_id == active_agent.agent_id
                && !agent.started
                && agent.fatal_error.is_none()
        })
    })
}

fn target_agent_is_terminated(state: &AppState, agent_ref: Signal<Option<ActiveAgentRef>>) -> bool {
    let Some(active_agent) = agent_ref.get_untracked() else {
        return false;
    };
    state.agents.with_untracked(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == active_agent.host_id
                && agent.agent_id == active_agent.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

fn target_agent_is_terminated_tracked(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> bool {
    let Some(active_agent) = agent_ref.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == active_agent.host_id
                && agent.agent_id == active_agent.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

fn target_agent_is_backend_native(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> bool {
    let Some(active_agent) = agent_ref.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == active_agent.host_id
                && agent.agent_id == active_agent.agent_id
                && matches!(agent.origin, AgentOrigin::BackendNative)
        })
    })
}

/// True when the composer target has reported a backend session id, which is
/// required to fork via "Fork + send". Tracked so the Fork + send menu
/// item appears the moment the `AgentStart`/bootstrap event lands.
fn target_agent_has_session_id_tracked(
    state: &AppState,
    agent_ref: Signal<Option<ActiveAgentRef>>,
) -> bool {
    let Some(active_agent) = agent_ref.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.host_id == active_agent.host_id
                && agent.agent_id == active_agent.agent_id
                && agent.session_id.is_some()
        })
    })
}

fn pending_images_to_payload(images: &[PendingImage]) -> Option<Vec<ImageData>> {
    if images.is_empty() {
        None
    } else {
        Some(
            images
                .iter()
                .map(|image| ImageData {
                    media_type: image.media_type.clone(),
                    data: image.data.clone(),
                })
                .collect(),
        )
    }
}

/// Why a fresh "New Chat" draft can't be started yet, limited to things the
/// user can fix from Settings → Backends. Drives the inline notice above the
/// composer so a misconfigured first run guides the user instead of silently
/// eating their message.
#[derive(Clone, Copy, PartialEq)]
enum DraftBackendNotice {
    NoBackend,
    NotInstalled(BackendKind),
}

fn draft_backend_label(kind: BackendKind) -> &'static str {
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

impl DraftBackendNotice {
    fn message(self) -> String {
        match self {
            DraftBackendNotice::NoBackend => {
                "No agent backend is set up yet — connect one to start chatting.".to_string()
            }
            DraftBackendNotice::NotInstalled(kind) => format!(
                "{} isn't installed on this host yet — finish setup to start chatting.",
                draft_backend_label(kind)
            ),
        }
    }

    fn cta(self) -> &'static str {
        match self {
            DraftBackendNotice::NoBackend => "Connect an agent backend →",
            DraftBackendNotice::NotInstalled(_) => "Finish setup →",
        }
    }
}

/// Readiness of the backend a fresh draft would spawn. `None` means "go ahead":
/// either a live agent is active (not a draft), we're mid team-member
/// activation, we're not connected (handled elsewhere), or the resolved backend
/// looks usable. We can detect a missing or not-installed backend up front;
/// "installed but not signed in" only surfaces as a runtime spawn error, so it
/// is intentionally not covered here.
fn draft_backend_notice(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_team_member: Signal<Option<PendingTeamMember>>,
) -> Option<DraftBackendNotice> {
    if agent_ref.get().is_some() {
        return None;
    }
    if pending_team_member.get().is_some() {
        return None;
    }
    if !matches!(
        state.chat_context_connection_status(),
        ConnectionStatus::Connected
    ) {
        return None;
    }
    let host_id = state.chat_context_host_id()?;
    let settings = state.chat_context_host_settings()?;
    let backend = composer
        .backend_override
        .get()
        .or(settings.default_backend)
        .or_else(|| settings.enabled_backends.first().copied());
    let Some(backend) = backend else {
        return Some(DraftBackendNotice::NoBackend);
    };
    let not_installed = state.backend_setup_by_host.with(|map| {
        map.get(&host_id)
            .and_then(|infos| infos.iter().find(|info| info.backend_kind == backend))
            .map(|info| info.status == BackendSetupStatus::NotInstalled)
            .unwrap_or(false)
    });
    not_installed.then_some(DraftBackendNotice::NotInstalled(backend))
}

fn restore_submitted_input(
    composer: &ComposerHandle,
    pending_images: RwSignal<Vec<PendingImage>>,
    draft: String,
    images: Vec<PendingImage>,
) {
    if composer.text.get_untracked().is_empty() && pending_images.get_untracked().is_empty() {
        composer.text.set(draft);
        pending_images.set(images);
    }
}

fn submit_chat_input(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_team_member: Signal<Option<PendingTeamMember>>,
    pending_images: RwSignal<Vec<PendingImage>>,
) {
    if agent_ref.get_untracked().is_some() {
        if !target_agent_is_terminated(state, agent_ref) {
            send_agent_chat_input(
                state,
                composer,
                agent_ref,
                pending_images,
                protocol::HumanInputAction::Send,
            );
        }
        return;
    }
    let draft = composer.text.get_untracked();
    let text = draft.trim().to_owned();
    let images = pending_images.get_untracked();
    let payload_images = pending_images_to_payload(&images);
    if text.is_empty() && payload_images.is_none() {
        return;
    }

    // A draft with no usable backend: keep the text and let the inline notice
    // above the composer guide the user to setup, instead of clearing the input
    // and silently failing to spawn.
    if draft_backend_notice(state, composer, agent_ref, pending_team_member).is_some() {
        return;
    }

    // The composer owner has no live agent. If it is a draft team-member tab,
    // route through `TeamMemberActivate` so the server spawns the agent
    // under the right `AgentOrigin::TeamMember` (see
    // `dev-docs/19-agent-teams.md` §5 and the backend
    // `activate_team_member` flow). The server's `NewAgent` echo will
    // upgrade this tab's `agent_ref` in dispatch.rs. Otherwise it's an
    // ordinary "New Chat" draft and we fall through to `spawn_new_chat`.
    if let Some(pending) = pending_team_member.get_untracked() {
        let Some(stream) = state.host_stream_untracked(&pending.host_id) else {
            log::error!(
                "submit_chat_input: host stream missing for {host}",
                host = pending.host_id
            );
            composer.error.set(Some(format!(
                "Tyde could not send the message because host “{}” is not connected.",
                pending.host_id
            )));
            return;
        };
        composer.text.set(String::new());
        pending_images.set(Vec::new());
        let restore_composer = composer.clone();
        let restore_draft = draft.clone();
        let restore_images = images.clone();
        spawn_local(async move {
            if let Err(error) = crate::send::team_member_activate(
                &pending.host_id,
                stream,
                pending.member_id,
                Some(text),
                payload_images,
            )
            .await
            {
                log::error!("team_member_activate (with prompt) failed: {error}");
                restore_submitted_input(
                    &restore_composer,
                    pending_images,
                    restore_draft,
                    restore_images,
                );
            }
        });
        return;
    }
    let restore_composer = composer.clone();
    let restore_draft = draft.clone();
    let restore_images = images.clone();
    composer.error.set(None);
    if spawn_new_chat(state, composer, text, payload_images, move |error| {
        restore_composer
            .error
            .set(Some(format!("Could not start chat: {error}")));
        restore_submitted_input(
            &restore_composer,
            pending_images,
            restore_draft,
            restore_images,
        );
    }) {
        composer.text.set(String::new());
        pending_images.set(Vec::new());
    }
}

/// Fork the session and send the draft as a new side question, then clear the
/// draft optimistically — mirroring `submit_chat_input`'s clear-on-submit.
/// The Fork + send menu item only shows when there is input and the target agent
/// has a session id, so the guard here just protects against an empty draft.
fn submit_side_question(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_images: RwSignal<Vec<PendingImage>>,
) {
    let text = composer.text.get_untracked();
    let text = text.trim().to_owned();
    let images = pending_images.get_untracked();
    let payload_images = pending_images_to_payload(&images);
    if text.is_empty() && payload_images.is_none() {
        return;
    }

    let Some(target) = agent_ref.get_untracked() else {
        return;
    };

    composer.text.set(String::new());
    pending_images.set(Vec::new());

    crate::actions::spawn_side_question(state, target, text, payload_images);
}

fn interrupt_target_turn(state: &AppState, agent_ref: Signal<Option<ActiveAgentRef>>) {
    let Some(active_agent) = agent_ref.get_untracked() else {
        return;
    };
    let host_id = active_agent.host_id.clone();

    let instance_stream = match target_instance_stream(state, agent_ref) {
        Some(stream) => stream,
        None => {
            crate::notices::report_agent_error(
                &active_agent,
                "Tyde could not cancel the turn because the agent is no longer connected.",
            );
            return;
        }
    };

    // Claim the interrupt slot before the frame goes out. The disabled markup
    // is reactive and may not have been applied when a second click arrives, so
    // single-submit has to be enforced here rather than in the view — otherwise
    // two rapid clicks send two Interrupt frames for one turn. The dispatcher
    // clears the slot on the backend's terminal answer.
    let agent_id = active_agent.agent_id;
    if !claim_interrupt_slot(state, &agent_id) {
        return;
    }
    let pending = state.interrupt_pending;

    spawn_local(async move {
        if let Err(e) = send_frame(
            &host_id,
            instance_stream,
            FrameKind::Interrupt,
            &InterruptPayload::default(),
        )
        .await
        {
            log::error!("failed to interrupt conversation: {e}");
            // Nothing is in flight after a transport failure. Leaving the slot
            // claimed would strand the card in Cancelling with both Cancel
            // controls disabled for the rest of the turn, with no interrupt
            // ever having reached the backend.
            //
            // `try_update`, not `update`: this runs after an await, so the
            // owner that created the signal may already be disposed — closing
            // the chat tab while an interrupt is in flight is enough. A plain
            // `update` panics on a disposed signal, which would turn a routine
            // teardown into a crash. There is nothing to release in that case.
            let _ = pending.try_update(|pending| {
                pending.remove(&agent_id);
            });
        }
    });
}

/// Claim the single in-flight interrupt slot for `agent_id`. Returns `false`
/// when one is already claimed, in which case the caller must not send another
/// frame. Released by [`crate::dispatch`] on the backend's terminal answer, or
/// by the sender itself when the frame could not be sent.
fn claim_interrupt_slot(state: &AppState, agent_id: &protocol::AgentId) -> bool {
    state
        .interrupt_pending
        .try_update(|pending| pending.insert(agent_id.clone()))
        .unwrap_or(false)
}

fn submit_default_chat_input(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_team_member: Signal<Option<PendingTeamMember>>,
    pending_images: RwSignal<Vec<PendingImage>>,
    running: bool,
) {
    let Some(action) = state.default_send_action.get_untracked() else {
        return;
    };
    match (running, action) {
        (true, DefaultSendAction::CancelAndSend) => send_agent_chat_input(
            state,
            composer,
            agent_ref,
            pending_images,
            protocol::HumanInputAction::InterruptAndSend,
        ),
        (true, DefaultSendAction::Steer) => send_agent_chat_input(
            state,
            composer,
            agent_ref,
            pending_images,
            protocol::HumanInputAction::Steer,
        ),
        _ => submit_chat_input(
            state,
            composer,
            agent_ref,
            pending_team_member,
            pending_images,
        ),
    }
}

fn send_agent_chat_input(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_images: RwSignal<Vec<PendingImage>>,
    action: protocol::HumanInputAction,
) {
    let draft = composer.text.get_untracked();
    let text = draft.trim().to_owned();
    let images = pending_images.get_untracked();
    let payload_images = pending_images_to_payload(&images);
    if text.is_empty() && payload_images.is_none() {
        return;
    }

    let Some(active_agent) = agent_ref.get_untracked() else {
        return;
    };
    let host_id = active_agent.host_id.clone();

    let instance_stream = match target_instance_stream(state, agent_ref) {
        Some(stream) => stream,
        None => {
            log::error!("send_agent_chat_input: active agent stream missing");
            crate::notices::report_agent_error(
                &active_agent,
                "Tyde could not send the message because it is no longer connected.",
            );
            return;
        }
    };

    let input = SendMessagePayload {
        message: text,
        images: payload_images,
        origin: None,
        tool_response: None,
    };
    let mut payload = match crate::send::new_human_input(action, input) {
        Ok(payload) => payload,
        Err(error) => {
            crate::notices::report_agent_error(&active_agent, error);
            return;
        }
    };
    payload.request_status = true;
    let id = payload.id.clone();
    composer.text.set(String::new());
    pending_images.set(Vec::new());
    state.begin_composer_submission(
        id.clone(),
        crate::state::ComposerSubmission {
            agent: active_agent,
            draft,
            images,
        },
    );
    let state = state.clone();
    spawn_local(async move {
        let result = send_frame(&host_id, instance_stream, FrameKind::HumanInput, &payload).await;
        state.finish_composer_transport(&host_id, &id, result.is_ok());
        if let Err(error) = result {
            log::error!("failed to send composer input: {error}");
        }
    });
}

pub(crate) fn data_transfer_files(data_transfer: &web_sys::DataTransfer) -> Vec<web_sys::File> {
    let Some(files) = data_transfer.files() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for idx in 0..files.length() {
        if let Some(file) = files.get(idx) {
            out.push(file);
        }
    }
    out
}

pub(crate) fn clipboard_image_files(data_transfer: &web_sys::DataTransfer) -> Vec<web_sys::File> {
    let files = data_transfer_files(data_transfer)
        .into_iter()
        .filter(|file| file.type_().starts_with("image/"))
        .collect::<Vec<_>>();
    if !files.is_empty() {
        return files;
    }

    let items = data_transfer.items();
    let mut images = Vec::new();
    for idx in 0..items.length() {
        let Some(item) = items.get(idx) else {
            continue;
        };
        if item.kind() == "file"
            && item.type_().starts_with("image/")
            && let Ok(Some(file)) = item.get_as_file()
        {
            images.push(file);
        }
    }
    images
}

fn parse_data_url(data_url: &str) -> Result<(String, String), String> {
    let rest = data_url
        .strip_prefix("data:")
        .ok_or_else(|| "Dropped file did not produce a valid data URL".to_string())?;
    let (meta, data) = rest
        .split_once(',')
        .ok_or_else(|| "Dropped file produced a malformed data URL".to_string())?;
    let media_type = meta
        .strip_suffix(";base64")
        .unwrap_or(meta)
        .trim()
        .to_string();
    Ok((media_type, data.to_string()))
}

fn js_error_to_string(err: JsValue) -> String {
    err.as_string().unwrap_or_else(|| format!("{err:?}"))
}

pub(crate) async fn read_image_file(file: web_sys::File) -> Result<PendingImage, String> {
    let name = if file.name().is_empty() {
        "Pasted image".to_string()
    } else {
        file.name()
    };
    let media_type = file.type_();
    if !media_type.starts_with("image/") {
        return Err(format!("{name} is not an image file"));
    }

    let promise = Promise::new(&mut move |resolve, reject| {
        let reader = match web_sys::FileReader::new() {
            Ok(reader) => reader,
            Err(err) => {
                let _ = reject.call1(&JsValue::UNDEFINED, &err);
                return;
            }
        };

        type FileReaderCallback = Closure<dyn FnMut(web_sys::ProgressEvent)>;

        let onload_slot: Rc<RefCell<Option<FileReaderCallback>>> = Rc::new(RefCell::new(None));
        let onerror_slot: Rc<RefCell<Option<FileReaderCallback>>> = Rc::new(RefCell::new(None));

        let reader_for_load = reader.clone();
        let resolve_fn = resolve.clone();
        let reject_for_load = reject.clone();
        let onload_slot_for_load = onload_slot.clone();
        let onerror_slot_for_load = onerror_slot.clone();
        let onload = Closure::wrap(Box::new(move |_ev: web_sys::ProgressEvent| {
            reader_for_load.set_onload(None);
            reader_for_load.set_onerror(None);
            match reader_for_load.result() {
                Ok(result) => {
                    let _ = resolve_fn.call1(&JsValue::UNDEFINED, &result);
                }
                Err(err) => {
                    let _ = reject_for_load.call1(&JsValue::UNDEFINED, &err);
                }
            }
            onload_slot_for_load.borrow_mut().take();
            onerror_slot_for_load.borrow_mut().take();
        }) as Box<dyn FnMut(_)>);

        let reader_for_error = reader.clone();
        let reject_for_error = reject.clone();
        let reject_for_start = reject.clone();
        let onload_slot_for_error = onload_slot.clone();
        let onerror_slot_for_error = onerror_slot.clone();
        let onerror = Closure::wrap(Box::new(move |_ev: web_sys::ProgressEvent| {
            reader_for_error.set_onload(None);
            reader_for_error.set_onerror(None);
            let err = JsValue::from_str("Failed to read attached image");
            let _ = reject_for_error.call1(&JsValue::UNDEFINED, &err);
            onload_slot_for_error.borrow_mut().take();
            onerror_slot_for_error.borrow_mut().take();
        }) as Box<dyn FnMut(_)>);

        reader.set_onload(Some(onload.as_ref().unchecked_ref()));
        reader.set_onerror(Some(onerror.as_ref().unchecked_ref()));
        onload_slot.borrow_mut().replace(onload);
        onerror_slot.borrow_mut().replace(onerror);

        if let Err(err) = reader.read_as_data_url(&file) {
            reader.set_onload(None);
            reader.set_onerror(None);
            onload_slot.borrow_mut().take();
            onerror_slot.borrow_mut().take();
            let _ = reject_for_start.call1(&JsValue::UNDEFINED, &err);
        }
    });

    let data_url = JsFuture::from(promise)
        .await
        .map_err(js_error_to_string)?
        .as_string()
        .ok_or_else(|| format!("Failed to decode attached image {name}"))?;
    let (parsed_media_type, data) = parse_data_url(&data_url)?;

    Ok(PendingImage {
        name,
        media_type: if parsed_media_type.is_empty() {
            media_type
        } else {
            parsed_media_type
        },
        data,
    })
}

fn validate_image_input(
    state: &AppState,
    composer: &ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    attachment_error: RwSignal<Option<String>>,
) -> bool {
    let backend = selected_backend_kind(state, composer, agent_ref);
    if !backend.is_some_and(BackendKind::supports_image_input) {
        let backend_name = backend
            .map(|backend| format!("{backend:?}"))
            .unwrap_or_else(|| "selected backend".to_owned());
        attachment_error.try_set(Some(format!("{backend_name} does not support image input")));
        return false;
    }
    attachment_error.try_set(None);
    true
}

fn attach_read_images(
    results: Vec<Result<PendingImage, String>>,
    pending_images: RwSignal<Vec<PendingImage>>,
    attachment_error: RwSignal<Option<String>>,
) {
    let mut added = Vec::new();
    let mut errors = Vec::new();
    for result in results {
        match result {
            Ok(image) => added.push(image),
            Err(error) => errors.push(error),
        }
    }
    if !added.is_empty() {
        pending_images.try_update(|images| images.extend(added));
    }
    attachment_error.try_set((!errors.is_empty()).then(|| errors.join(" ")));
}

fn attach_image_files(
    files: Vec<web_sys::File>,
    state: AppState,
    composer: ComposerHandle,
    agent_ref: Signal<Option<ActiveAgentRef>>,
    pending_images: RwSignal<Vec<PendingImage>>,
    attachment_error: RwSignal<Option<String>>,
) {
    if !validate_image_input(&state, &composer, agent_ref, attachment_error) {
        return;
    }
    spawn_local(async move {
        let mut results = Vec::new();
        for file in files {
            results.push(read_image_file(file).await);
        }
        attach_read_images(results, pending_images, attachment_error);
    });
}

#[component]
pub fn ChatInput(
    /// Exact live-agent identity of the chat that owns this composer. Draft
    /// chats supply `None`. The compatibility fallback is single-pane only;
    /// split callers must always pass their own chat's signal.
    #[prop(optional)]
    agent_ref: Option<Signal<Option<ActiveAgentRef>>>,
    /// Exact pending team-member identity for a draft composer. The fallback
    /// delegates to the canonical composer-owner state accessor rather than
    /// reconstructing a target from the focused active tab.
    #[prop(optional)]
    pending_team_member: Option<Signal<Option<PendingTeamMember>>>,
    /// The rendering chat's own composer. Every chat pane mounts a composer, so
    /// this is what keeps one pane's draft, backend choice, and session
    /// settings out of the other's. Legacy single-pane callers fall back to
    /// the visible composer.
    #[prop(optional)]
    composer: Option<ComposerHandle>,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let agent_ref = agent_ref.unwrap_or_else(|| {
        let state = state.clone();
        Signal::derive(move || state.active_agent.get())
    });
    let pending_team_member = pending_team_member.unwrap_or_else(|| {
        let state = state.clone();
        Signal::derive(move || {
            state.center_zone.with(|_| ());
            state.composer_pending_team_member_untracked()
        })
    });
    let composer = composer.unwrap_or_else(|| state.composer_untracked());
    let recovery_state = state.clone();
    let recovery_composer = composer.clone();
    Effect::new(move |_| {
        if let Some(agent) = agent_ref.get() {
            recovery_state.recover_composer_submissions(&agent, &recovery_composer);
        }
    });
    let action_error = composer.error.clone();
    let refresh_state = state.clone();
    let refresh_composer = composer.clone();
    let draft_host = Memo::new(move |_| {
        if agent_ref.get().is_some() {
            return None;
        }
        let host_id = refresh_composer
            .selection_host
            .get()
            .or_else(|| refresh_state.chat_context_host_id())?;
        if refresh_state.connection_status_for_host(&host_id) != ConnectionStatus::Connected {
            return None;
        }
        let stream = refresh_state
            .host_streams
            .with(|streams| streams.get(&host_id).cloned())?;
        Some((host_id, stream))
    });
    Effect::new(move |_| {
        if let Some((host_id, stream)) = draft_host.get() {
            spawn_local(async move {
                if let Err(error) = send_frame(
                    &host_id,
                    stream,
                    FrameKind::BackendSetupRefresh,
                    &protocol::BackendSetupRefreshPayload {},
                )
                .await
                {
                    log::warn!("failed to refresh backend installation state: {error}");
                }
            });
        }
    });
    let image_input_ref = NodeRef::<leptos::html::Input>::new();
    let input_area_ref = NodeRef::<leptos::html::Div>::new();
    let pending_images = RwSignal::from(composer.images.clone());
    let attachment_error = RwSignal::new(None::<String>);
    let drag_depth = RwSignal::new(0u32);

    let ui_state = state.clone();
    let ui_composer = composer.clone();
    let ui_images = pending_images;
    let ui_mode = Memo::new(move |_| {
        let is_connected = matches!(
            ui_state.chat_context_connection_status(),
            ConnectionStatus::Connected
        );
        // `with` reads through the signal to compute `has_text` without
        // cloning the input string per keystroke — a `get()` here would
        // clone the entire String into a temporary just to check
        // `trim().is_empty()` and drop it.
        let has_text = ui_composer.text.with(|s| !s.trim().is_empty());
        let has_images = ui_images.with(|images| !images.is_empty());
        let has_input = has_text || has_images;
        let target_ready = chat_target_ready_tracked(&ui_state, agent_ref);
        let is_thinking = target_agent_is_initializing_tracked(&ui_state, agent_ref)
            || agent_ref
                .get()
                .map(|agent_ref| {
                    ui_state
                        .agent_turn_active
                        .with(|map| map.get(&agent_ref.agent_id).copied().unwrap_or(false))
                })
                .unwrap_or(false);
        // An agent waiting on the user is not thinking, but the wait is still
        // something the user can cancel.
        let awaiting_user = agent_ref
            .get()
            .map(|agent_ref| {
                ui_state
                    .agent_awaiting_user
                    .with(|set| set.contains(&agent_ref.agent_id))
            })
            .unwrap_or(false);

        let send_enabled = is_connected && has_input && target_ready;
        let interrupt_enabled = is_connected && (is_thinking || awaiting_user) && target_ready;
        // (send_enabled, interrupt_enabled, is_steer). `is_steer` (running with
        // input) gates the secondary Cancel + send, Steer, and Cancel items in the dropdown.
        (
            send_enabled,
            interrupt_enabled,
            is_thinking && has_input && target_ready,
        )
    });

    let readonly_state = state.clone();
    let is_readonly =
        Memo::new(move |_| target_agent_is_backend_native(&readonly_state, agent_ref));
    let terminated_state = state.clone();
    let is_terminated =
        Memo::new(move |_| target_agent_is_terminated_tracked(&terminated_state, agent_ref));

    let btw_state = state.clone();
    let active_has_session =
        Memo::new(move |_| target_agent_has_session_id_tracked(&btw_state, agent_ref));
    let fork_state = state.clone();
    let fork_composer = composer.clone();
    let fork_images = pending_images;
    let can_btw = Memo::new(move |_| {
        matches!(
            fork_state.chat_context_connection_status(),
            ConnectionStatus::Connected
        ) && (fork_composer.text.with(|s| !s.trim().is_empty())
            || fork_images.with(|images| !images.is_empty()))
            && active_has_session.get()
    });

    let can_send = move || ui_mode.get().0 && !is_readonly.get();
    let can_interrupt = move || ui_mode.get().1 && !is_readonly.get();
    // True between sending an interrupt and the backend answering it. A memo so
    // the three places that gate on it (enablement, label, tooltip) share one
    // subscription and one answer.
    let interrupt_in_flight = {
        let state = state.clone();
        Memo::new(move |_| {
            agent_ref
                .get()
                .map(|agent_ref| {
                    state
                        .interrupt_pending
                        .with(|pending| pending.contains(&agent_ref.agent_id))
                })
                .unwrap_or(false)
        })
    };
    let default_send_action = state.default_send_action;
    let default_send_label = move || match default_send_action.get() {
        Some(action) => action.label(),
        None => "Choose send action",
    };
    let is_steer = Memo::new(move |_| ui_mode.get().2);

    // The dropdown holds items only in specific states (see state matrix):
    // - Fork + send: idle or thinking + input + session
    // - Cancel + send, Steer, Cancel: thinking + input (with or without session)
    let goal_text = composer.text.clone();
    let can_set_goal = Memo::new(move |_| {
        let Some(agent) = agent_ref.get() else {
            return false;
        };
        can_send()
            && !is_terminated.get()
            && !goal_text.get().trim().is_empty()
            && pending_images.get().is_empty()
            && state
                .goal_capabilities
                .with(|map| map.get(&agent.agent_id).is_some_and(|caps| caps.set))
    });
    let attachment_state = state.clone();
    let attachment_composer = composer.clone();
    let can_attach = Memo::new(move |_| {
        !is_readonly.get()
            && selected_backend_kind_tracked(&attachment_state, &attachment_composer, agent_ref)
                .is_some_and(BackendKind::supports_image_input)
    });
    let menu_has_items = Memo::new(move |_| {
        can_attach.get()
            || can_set_goal.get()
            || can_btw.get()
            || (can_interrupt() && is_steer.get())
    });
    let menu_open = RwSignal::new(false);
    // Auto-dismiss a stale-open menu when its items disappear.
    Effect::new(move |_| {
        if !menu_has_items.get() {
            menu_open.set(false);
        }
    });

    let thinking_state = state.clone();
    let is_thinking = move || {
        if is_terminated.get() {
            return false;
        }
        if target_agent_is_initializing_tracked(&thinking_state, agent_ref) {
            return true;
        }
        agent_ref
            .get()
            .map(|agent_ref| {
                // `with` reads through the HashMap signal without cloning it.
                thinking_state
                    .agent_turn_active
                    .with(|map| map.get(&agent_ref.agent_id).copied().unwrap_or(false))
            })
            .unwrap_or(false)
    };

    let awaiting_state = state.clone();
    let is_awaiting_user = Memo::new(move |_| {
        !is_terminated.get()
            && agent_ref.get().is_some_and(|agent_ref| {
                awaiting_state
                    .agent_awaiting_user
                    .with(|set| set.contains(&agent_ref.agent_id))
            })
    });
    let pending_user_questions = state.pending_user_questions;
    let needs_awaiting_notice = move || {
        is_awaiting_user.get()
            && agent_ref.get().is_some_and(|agent| {
                pending_user_questions
                    .with(|requests| requests.get(&agent.agent_id).is_none_or(Vec::is_empty))
            })
    };

    let submit_on_enter_state = state.clone();
    let submit_on_enter_composer = composer.clone();
    let submit_on_enter_images = pending_images;
    let submit_on_enter_mode = move || {
        matches!(
            submit_on_enter_state.chat_context_connection_status(),
            ConnectionStatus::Connected
        ) && chat_target_ready_tracked(&submit_on_enter_state, agent_ref)
            && (submit_on_enter_composer.text.with(|s| !s.trim().is_empty())
                || submit_on_enter_images.with(|images| !images.is_empty()))
    };

    let textarea_ref = NodeRef::<leptos::html::Textarea>::new();

    // ── Slash-command completion ─────────────────────────────────────────
    // Offered only while the draft is a bare `/prefix`, from the set the
    // target agent's backend last advertised. Arguments or prose after the
    // token close the menu: the draft is then what the user meant.
    let slash_state = state.clone();
    let slash_text = composer.text.clone();
    let slash_matches = Memo::new(move |_| -> Vec<SlashCommand> {
        let Some(agent) = agent_ref.get() else {
            return Vec::new();
        };
        slash_text.with(|draft| {
            slash_state.slash_commands.with(|map| {
                map.get(&agent.agent_id)
                    .map(|catalog| catalog.completions(draft).into_iter().cloned().collect())
                    .unwrap_or_default()
            })
        })
    });
    let slash_dismissed = RwSignal::new(false);
    let slash_selected = RwSignal::new(0usize);
    // Typing reopens a dismissed menu and restarts the selection at the top.
    let slash_query = composer.text.clone();
    Effect::new(move |_| {
        slash_query.track();
        slash_dismissed.set(false);
        slash_selected.set(0);
    });
    let slash_open = Memo::new(move |_| !slash_dismissed.get() && !slash_matches.get().is_empty());
    let slash_accept_composer = composer.clone();
    let accept_slash_command = Callback::new(move |index: usize| {
        let Some(command) = slash_matches.get_untracked().get(index).cloned() else {
            return;
        };
        slash_accept_composer
            .text
            .set(format!("/{} ", command.name));
        if let Some(textarea) = textarea_ref.get_untracked() {
            let _ = textarea.focus();
        }
    });
    let slash_exact_text = composer.text.clone();
    // A draft that already spells a listed command in full is sent by Enter,
    // not completed again; Tab always completes.
    let slash_draft_is_exact = move || {
        let matches = slash_matches.get_untracked();
        let Some(command) = matches.get(slash_selected.get_untracked()) else {
            return false;
        };
        slash_exact_text.with_untracked(|draft| {
            protocol::slash_command_name(draft) == Some(command.name.as_str())
        })
    };

    let on_keydown_state = state.clone();
    let on_keydown_composer = composer.clone();
    let on_keydown_images = pending_images;
    let on_keydown = move |ev: leptos::ev::KeyboardEvent| {
        if ev.is_composing() || ev.key_code() == 229 {
            return;
        }
        if slash_open.get_untracked() {
            let count = slash_matches.get_untracked().len().max(1);
            let plain = !ev.shift_key() && !ev.meta_key() && !ev.ctrl_key() && !ev.alt_key();
            match ev.key().as_str() {
                "ArrowDown" => {
                    ev.prevent_default();
                    slash_selected.update(|index| *index = (*index + 1) % count);
                    return;
                }
                "ArrowUp" => {
                    ev.prevent_default();
                    slash_selected.update(|index| *index = (*index + count - 1) % count);
                    return;
                }
                "Tab" if plain => {
                    ev.prevent_default();
                    accept_slash_command.run(slash_selected.get_untracked());
                    return;
                }
                "Enter" if plain && !slash_draft_is_exact() => {
                    ev.prevent_default();
                    accept_slash_command.run(slash_selected.get_untracked());
                    return;
                }
                "Escape" => {
                    ev.prevent_default();
                    slash_dismissed.set(true);
                    return;
                }
                _ => {}
            }
        }
        if ev.key() != "Enter" {
            return;
        }
        // Cmd (macOS) or Ctrl (other platforms) is the "command" modifier.
        let command = ev.meta_key() || ev.ctrl_key();
        if command {
            // Explicit chord — always acts, overriding the submit-on-Enter
            // toggle. ui_mode.0 is `send_enabled` (connected + has input).
            ev.prevent_default();
            menu_open.set(false);
            if ev.shift_key() {
                // Cmd/Ctrl+Shift+Enter → Fork + send, when available.
                if can_btw.get_untracked() {
                    submit_side_question(
                        &on_keydown_state,
                        &on_keydown_composer,
                        agent_ref,
                        on_keydown_images,
                    );
                }
            } else if is_steer.get_untracked() {
                if ui_mode.get_untracked().1 && !is_readonly.get_untracked() {
                    let action = if ev.alt_key() {
                        protocol::HumanInputAction::Steer
                    } else {
                        protocol::HumanInputAction::InterruptAndSend
                    };
                    send_agent_chat_input(
                        &on_keydown_state,
                        &on_keydown_composer,
                        agent_ref,
                        on_keydown_images,
                        action,
                    );
                }
            } else if ui_mode.get_untracked().0 {
                // Cmd/Ctrl+Enter otherwise → normal send.
                submit_chat_input(
                    &on_keydown_state,
                    &on_keydown_composer,
                    agent_ref,
                    pending_team_member,
                    on_keydown_images,
                );
            }
            return;
        }
        // Plain Enter → existing submit-on-Enter behavior. Shift+Enter (no
        // command modifier) falls through to the browser as a newline.
        if !ev.shift_key() {
            ev.prevent_default();
            if submit_on_enter_mode() {
                menu_open.set(false);
                submit_default_chat_input(
                    &on_keydown_state,
                    &on_keydown_composer,
                    agent_ref,
                    pending_team_member,
                    on_keydown_images,
                    is_steer.get_untracked(),
                );
            }
        }
    };

    // Primary button handler: Cancel (interrupt) when thinking+empty, else submit.
    // Menu handlers park non-`Copy` AppState in a StoredValue so they're `Copy`.
    let primary_interrupt_stored = StoredValue::new_local(state.clone());
    let primary_submit_stored = StoredValue::new_local((state.clone(), composer.clone()));
    let primary_submit_images = pending_images;
    let on_click_primary = move |_| {
        let mode = ui_mode.get_untracked();
        let is_steer_now = is_steer.get_untracked();
        let readonly = is_readonly.get_untracked();
        if is_terminated.get_untracked() {
            return;
        }
        if mode.1 && !is_steer_now && !readonly {
            primary_interrupt_stored.with_value(|state| interrupt_target_turn(state, agent_ref));
        } else {
            primary_submit_stored.with_value(|(state, composer)| {
                submit_default_chat_input(
                    state,
                    composer,
                    agent_ref,
                    pending_team_member,
                    primary_submit_images,
                    is_steer_now,
                )
            });
        }
    };

    let menu_state = StoredValue::new_local((state.clone(), composer.clone()));
    let menu_images = pending_images;
    let on_menu_btw = move |_| {
        menu_open.set(false);
        menu_state.with_value(|(state, composer)| {
            submit_side_question(state, composer, agent_ref, menu_images)
        });
    };
    let goal_action_state = state.clone();
    let goal_composer = composer.clone();
    let on_menu_goal = Callback::new(move |(): ()| {
        let composer = goal_composer.clone();
        menu_open.set(false);
        let Some(agent) = agent_ref.get_untracked() else {
            return;
        };
        let objective = composer.text.get_untracked();
        let goal_state = goal_action_state.clone();
        spawn_local(async move {
            match crate::actions::control_native_goal(
                &goal_state,
                agent.clone(),
                protocol::GoalControl::Set {
                    objective: objective.clone(),
                },
            )
            .await
            {
                Ok(()) => {
                    if composer.text.get_untracked() == objective {
                        composer.text.set(String::new());
                    }
                }
                Err(error) => crate::notices::report_agent_error(&agent, &error),
            }
        });
    });
    let on_menu_queue = move |_| {
        menu_open.set(false);
        menu_state.with_value(|(state, composer)| {
            submit_chat_input(state, composer, agent_ref, pending_team_member, menu_images)
        });
    };
    let on_menu_cancel_send = move |_| {
        menu_open.set(false);
        menu_state.with_value(|(state, composer)| {
            send_agent_chat_input(
                state,
                composer,
                agent_ref,
                menu_images,
                protocol::HumanInputAction::InterruptAndSend,
            )
        });
    };
    let on_menu_steer = move |_| {
        menu_open.set(false);
        menu_state.with_value(|(state, composer)| {
            send_agent_chat_input(
                state,
                composer,
                agent_ref,
                menu_images,
                protocol::HumanInputAction::Steer,
            )
        });
    };
    let on_menu_cancel = move |_| {
        menu_open.set(false);
        menu_state.with_value(|(state, _)| interrupt_target_turn(state, agent_ref));
    };

    let on_split_keydown = move |ev: leptos::ev::KeyboardEvent| {
        if ev.key() == "Escape" && menu_open.get() {
            ev.prevent_default();
            menu_open.set(false);
        }
    };

    let textarea_measure_ref = NodeRef::<leptos::html::Div>::new();
    let on_input_composer = composer.clone();
    // Throttle textarea autosize to one update per animation frame.
    // The previous code ran height="auto" → read scrollHeight →
    // write height inline on every keypress, which forces a synchronous
    // layout each character. Coalescing into rAF caps this to 60Hz
    // and aligns the layout pass with the browser's paint cycle.
    let autosize_pending = std::rc::Rc::new(std::cell::Cell::new(false));
    let on_input = move |ev: leptos::ev::Event| {
        let _diagnostic = crate::perf::UiSpan::new(crate::perf::UiOperation::ComposerInput, 0, 1);
        let target = event_target_value(&ev);
        on_input_composer.text.set(target);
        if autosize_pending.get() {
            return;
        }
        let Some(node) = ev.target() else {
            return;
        };
        let Ok(textarea) = node.dyn_into::<web_sys::HtmlTextAreaElement>() else {
            return;
        };
        autosize_pending.set(true);
        let pending = autosize_pending.clone();
        let measure_ref = textarea_measure_ref;
        leptos::prelude::request_animation_frame(move || {
            pending.set(false);
            // Switching projects can dispose the composer before this frame runs.
            let Some(measure) = measure_ref.try_get_untracked().flatten() else {
                return;
            };
            let measure: web_sys::HtmlElement = (*measure).clone().unchecked_into();
            let _diagnostic =
                crate::perf::UiSpan::new(crate::perf::UiOperation::ComposerResize, 0, 1);
            resize_composer(&textarea, &measure);
        });
    };

    let picker_state = state.clone();
    let picker_composer = composer.clone();
    let on_images_chosen = move |event: web_sys::Event| {
        let input = event_target::<web_sys::HtmlInputElement>(&event);
        let files = input.files().map(|files| {
            (0..files.length())
                .filter_map(|index| files.get(index))
                .collect::<Vec<_>>()
        });
        input.set_value("");
        if let Some(files) = files.filter(|files| !files.is_empty())
            && !is_readonly.get_untracked()
        {
            attach_image_files(
                files,
                picker_state.clone(),
                picker_composer.clone(),
                agent_ref,
                pending_images,
                attachment_error,
            );
        }
    };
    let on_attach_image = move |_| {
        menu_open.set(false);
        if can_attach.get_untracked()
            && let Some(input) = image_input_ref.get_untracked()
        {
            input.click();
        }
    };

    let native_listener = StoredValue::new_local(None::<crate::bridge::UnlistenHandle>);
    let native_active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cleanup_active = native_active.clone();
    on_cleanup(move || {
        cleanup_active.store(false, std::sync::atomic::Ordering::Relaxed);
        native_listener.update_value(|listener| {
            if let Some(listener) = listener.take() {
                listener.remove();
            }
        });
    });
    let native_state = state.clone();
    let native_composer = composer.clone();
    spawn_local(async move {
        let callback_active = native_active.clone();
        let listener = crate::bridge::listen_desktop_file_drag(move |event| {
            use host_config::DesktopFileDragEvent;

            if !callback_active.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    attachment_error.set(Some(error));
                    return;
                }
            };
            let contains = |point: host_config::DesktopClientPoint| {
                input_area_ref
                    .try_get_untracked()
                    .flatten()
                    .is_some_and(|area| {
                        let rect = area.get_bounding_client_rect();
                        point.x >= rect.left()
                            && point.x < rect.right()
                            && point.y >= rect.top()
                            && point.y < rect.bottom()
                    })
                    && !is_readonly.get_untracked()
            };
            match event {
                DesktopFileDragEvent::Enter { position }
                | DesktopFileDragEvent::Over { position } => {
                    drag_depth.set(u32::from(contains(position)));
                }
                DesktopFileDragEvent::Leave => drag_depth.set(0),
                DesktopFileDragEvent::Drop { position, paths } => {
                    drag_depth.set(0);
                    if !contains(position) {
                        return;
                    }
                    if !validate_image_input(
                        &native_state,
                        &native_composer,
                        agent_ref,
                        attachment_error,
                    ) {
                        return;
                    }
                    spawn_local(async move {
                        match crate::bridge::read_input_image_paths(paths).await {
                            Ok(images) => attach_read_images(
                                images
                                    .into_iter()
                                    .map(|result| {
                                        result.map(|image| PendingImage {
                                            name: image.name,
                                            media_type: image.image.media_type,
                                            data: image.image.data,
                                        })
                                    })
                                    .collect(),
                                pending_images,
                                attachment_error,
                            ),
                            Err(error) => {
                                attachment_error.try_set(Some(error));
                            }
                        }
                    });
                }
            }
        })
        .await;
        match listener {
            Ok(listener) if native_active.load(std::sync::atomic::Ordering::Relaxed) => {
                native_listener.set_value(Some(listener))
            }
            Ok(listener) => listener.remove(),
            Err(error) if native_active.load(std::sync::atomic::Ordering::Relaxed) => {
                attachment_error.set(Some(error))
            }
            Err(_) => {}
        }
    });

    let on_dragenter_error = attachment_error;
    let on_dragenter_depth = drag_depth;
    let on_dragenter = move |ev: web_sys::DragEvent| {
        if !crate::app::drag_event_offers_external_files(&ev) {
            return;
        }
        ev.prevent_default();
        on_dragenter_error.set(None);
        on_dragenter_depth.update(|depth| *depth += 1);
    };

    let on_dragover_depth = drag_depth;
    let on_dragover = move |ev: web_sys::DragEvent| {
        if !crate::app::drag_event_offers_external_files(&ev) {
            return;
        }
        ev.prevent_default();
        if let Some(data_transfer) = ev.data_transfer() {
            data_transfer.set_drop_effect("copy");
        }
        on_dragover_depth.set(1);
    };

    let on_dragleave_depth = drag_depth;
    let on_dragleave = move |ev: web_sys::DragEvent| {
        ev.prevent_default();
        on_dragleave_depth.update(|depth| *depth = depth.saturating_sub(1));
    };

    let on_drop_state = state.clone();
    let on_drop_composer = composer.clone();
    let on_drop_images = pending_images;
    let on_drop_error = attachment_error;
    let on_drop_depth = drag_depth;
    let on_drop = move |ev: web_sys::DragEvent| {
        ev.prevent_default();
        on_drop_depth.set(0);

        let Some(data_transfer) = ev.data_transfer() else {
            return;
        };
        let files = data_transfer_files(&data_transfer);
        if files.is_empty() {
            return;
        }
        attach_image_files(
            files,
            on_drop_state.clone(),
            on_drop_composer.clone(),
            agent_ref,
            on_drop_images,
            on_drop_error,
        );
    };

    let on_paste_state = state.clone();
    let on_paste_composer = composer.clone();
    let on_paste_images = pending_images;
    let on_paste_error = attachment_error;
    let on_paste = move |ev: web_sys::ClipboardEvent| {
        let Some(data_transfer) = ev.clipboard_data() else {
            return;
        };
        let files = clipboard_image_files(&data_transfer);
        if files.is_empty() {
            // WebKitGTK's trusted paste event omits all clipboard image data.
            // The native clipboard owns opaque offers; text stays browser-owned.
            if data_transfer.types().length() != 0 || is_readonly.get_untracked() {
                return;
            }
            ev.prevent_default();
            let state = on_paste_state.clone();
            let composer = on_paste_composer.clone();
            spawn_local(async move {
                let result = crate::bridge::read_clipboard_image().await;
                if on_paste_images.try_with_untracked(|_| ()).is_none() {
                    return;
                }
                match result {
                    Ok(Some(image)) => {
                        if !validate_image_input(&state, &composer, agent_ref, on_paste_error) {
                            return;
                        }
                        attach_read_images(
                            vec![Ok(PendingImage {
                                name: "Pasted image".to_owned(),
                                media_type: image.media_type,
                                data: image.data,
                            })],
                            on_paste_images,
                            on_paste_error,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        on_paste_error.try_set(Some(error));
                    }
                }
            });
            return;
        }

        ev.prevent_default();
        attach_image_files(
            files,
            on_paste_state.clone(),
            on_paste_composer.clone(),
            agent_ref,
            on_paste_images,
            on_paste_error,
        );
    };

    // Synchronise the textarea's `value` property *only* when the
    // signal diverges from what the DOM already has — the common case
    // is the user typing, where `on_input` already mutated the
    // textarea before the signal updated, so we'd otherwise re-set
    // the property to the same string per keystroke. The comparison
    // turns those into no-ops while still letting external resets
    // (send, attach, prefill) push their value into the DOM.
    //
    // This replaces the previous `prop:value=move || …` reactive
    // binding on the textarea, which subscribed unconditionally and
    // ran a property write per keystroke.
    let reset_composer = composer.clone();
    Effect::new(move |_| {
        let Some(el) = textarea_ref.get() else {
            return;
        };
        let textarea: web_sys::HtmlTextAreaElement = (*el).clone().unchecked_into();
        // `with` reads the signal in place to skip cloning the input
        // string per keystroke; a `get()` here would allocate a fresh
        // `String` just to compare against the DOM value and (in the
        // no-op case) drop it.
        let needs_set = reset_composer.text.with(|val| textarea.value() != *val);
        if needs_set {
            let val = reset_composer.text.get_untracked();
            textarea.set_value(&val);
        }
        if needs_set || reset_composer.text.with(|val| val.is_empty()) {
            let Some(measure) = textarea_measure_ref.get() else {
                return;
            };
            let measure: web_sys::HtmlElement = (*measure).clone().unchecked_into();
            resize_composer(&textarea, &measure);
        }
    });

    // Ink can rewrap an unchanged draft. Restore Current geometry once when
    // leaving Ink, without changing Current's existing input-driven sizing.
    type ComposerSizeObserver = Option<(
        web_sys::ResizeObserver,
        Closure<dyn FnMut(JsValue, JsValue)>,
    )>;
    let size_observer: StoredValue<ComposerSizeObserver, LocalStorage> =
        StoredValue::new_local(None);
    let sizing_error = composer.error.clone();
    let sizing_appearance = state.chat_appearance;
    Effect::new(move |_| {
        let appearance = sizing_appearance.get();
        let (Some(textarea), Some(measure)) = (textarea_ref.get(), textarea_measure_ref.get())
        else {
            return;
        };
        let textarea: web_sys::HtmlTextAreaElement = (*textarea).clone().unchecked_into();
        let measure: web_sys::HtmlElement = (*measure).clone().unchecked_into();
        if appearance == crate::appearance::ChatAppearance::Current {
            size_observer.update_value(|slot| {
                if let Some((observer, _callback)) = slot.take() {
                    observer.disconnect();
                    resize_composer(&textarea, &measure);
                }
            });
            return;
        }
        if size_observer.with_value(|observer| observer.is_some()) {
            return;
        }
        let observed_textarea = textarea.clone();
        let observed_measure = measure.clone();
        let callback = Closure::<dyn FnMut(JsValue, JsValue)>::new(move |_, _| {
            if sizing_appearance.get_untracked().uses_ink_chrome() {
                resize_composer(&textarea, &measure);
            }
        });
        match web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(observed_textarea.unchecked_ref());
                observer.observe(observed_measure.unchecked_ref());
                size_observer.set_value(Some((observer, callback)));
            }
            Err(error) => {
                log::error!("Cannot observe composer sizing: {error:?}");
                sizing_error.set(Some(
                    "Composer sizing is unavailable. Reopen this chat.".to_owned(),
                ));
            }
        }
    });
    on_cleanup(move || {
        size_observer.update_value(|slot| {
            if let Some((observer, _callback)) = slot.take() {
                observer.disconnect();
            }
        });
    });

    let overlay_support_state = state.clone();
    let overlay_support_composer = composer.clone();
    let overlay_is_unsupported = Memo::new(move |_| {
        !selected_backend_kind_tracked(&overlay_support_state, &overlay_support_composer, agent_ref)
            .map(BackendKind::supports_image_input)
            .unwrap_or(false)
    });
    let overlay_support_copy_state = state.clone();
    let overlay_support_copy_composer = composer.clone();
    let overlay_drop_copy = Memo::new(move |_| {
        if selected_backend_kind_tracked(
            &overlay_support_copy_state,
            &overlay_support_copy_composer,
            agent_ref,
        )
        .map(BackendKind::supports_image_input)
        .unwrap_or(false)
        {
            "Drop images to attach".to_string()
        } else {
            "This backend does not support image input".to_string()
        }
    });

    // Draft "New Chat" with no usable backend → inline guidance toward setup.
    let notice_compute_state = state.clone();
    let notice_compute_composer = composer.clone();
    let backend_notice = Memo::new(move |_| {
        draft_backend_notice(
            &notice_compute_state,
            &notice_compute_composer,
            agent_ref,
            pending_team_member,
        )
    });
    let usage_state = state.clone();
    let usage_pause = Memo::new(move |_| {
        agent_ref.get().and_then(|agent| {
            usage_state.agent_activity_stats.with(|stats| {
                stats
                    .get(&agent)
                    .and_then(|stats| stats.usage_limit_pause.clone())
            })
        })
    });
    let cancel_usage_state = state.clone();
    let cancel_usage =
        Callback::new(move |()| interrupt_target_turn(&cancel_usage_state, agent_ref));
    let notice_state = state.clone();
    let chat_appearance = state.chat_appearance;
    let (inline_session_settings, session_settings_footer) =
        session_settings_views(agent_ref, composer.clone(), is_readonly.into());

    view! {
        <div class="chat-composer">
        <div
            class="chat-input-area"
            on:dragenter=on_dragenter
            on:dragover=on_dragover
            on:dragleave=on_dragleave
            node_ref=input_area_ref
            on:drop=on_drop
        >
            <Show when=is_thinking>
                <div
                    class="chat-thinking-ring"
                    data-testid="chat-thinking-ring"
                    aria-hidden="true"
                ></div>
            </Show>
            <InflightTray agent_ref=agent_ref />
            <div class="chat-input-content">
            <crate::notices::ActionError error=action_error />
            <Show when=needs_awaiting_notice>
                <div class="chat-backend-notice" role="status" data-testid="chat-awaiting-user">
                    <span>"Needs your answer \u{2014} respond above, or Cancel to withdraw the request."</span>
                </div>
            </Show>
            <Show when=move || usage_pause.get().is_some() && !is_terminated.get()>
                <div class="chat-backend-notice" role="status">
                    <span>{move || usage_pause.get().map(|pause| pause.status_message())}</span>
                    <Show when=move || usage_pause.get().is_some_and(|pause| pause.resume_interrupted_turn)>
                        <button type="button" class="chat-backend-notice-cta" on:click={move |_| cancel_usage.run(())}>
                            "Cancel continuation"
                        </button>
                    </Show>
                </div>
            </Show>
            <Show when=move || { drag_depth.get() > 0 }>
                <div
                    class="chat-input-drop-overlay"
                    class:unsupported=move || overlay_is_unsupported.get()
                >
                    <div class="chat-input-drop-copy">
                        {move || overlay_drop_copy.get()}
                    </div>
                </div>
            </Show>

            <input
                type="file"
                accept="image/*"
                multiple=true
                style="display:none"
                node_ref=image_input_ref
                on:change=on_images_chosen
            />
            <Show when=move || !pending_images.get().is_empty()>
                <div class="chat-attachment-bar">
                    {move || {
                        pending_images
                            .get()
                            .into_iter()
                            .enumerate()
                            .map(|(index, image)| {
                                let thumbnail = match crate::image_source::image_source(&image.data, &image.media_type) {
                                    Ok(src) => view! {
                                        <img class="chat-attachment-thumb" src=src alt=image.name.clone() />
                                    }.into_any(),
                                    Err(error) => view! { <span role="alert">{error}</span> }.into_any(),
                                };
                                let remove_images = pending_images;
                                let remove_error = attachment_error;
                                view! {
                                    <div class="chat-attachment-card">
                                        <button
                                            class="chat-attachment-remove"
                                            title="Remove image"
                                            on:click=move |_| {
                                                remove_images.update(|images| {
                                                    if index < images.len() {
                                                        images.remove(index);
                                                    }
                                                });
                                                remove_error.set(None);
                                            }
                                        >
                                            "×"
                                        </button>
                                        {thumbnail}
                                        <div class="chat-attachment-name">{image.name}</div>
                                    </div>
                                }
                            })
                            .collect::<Vec<_>>()
                    }}
                </div>
            </Show>

            <Show when=move || attachment_error.get().is_some()>
                <div class="chat-input-error">
                    {move || attachment_error.get().unwrap_or_default()}
                </div>
            </Show>

            <Show when=move || default_send_action.get().is_none()>
                <p class="chat-input-error" role="alert">"Could not load default send action. Enable local storage and choose Default send action in Settings → Appearance. Explicit send actions remain available."</p>
            </Show>

            // Queued messages render in the In-flight tray (above this
            // composer, alongside the running background work they are
            // queued behind) — not here. The composer owns only draft
            // state: attachments, drop overlay, input errors.
            <Show when=move || is_readonly.get()>
                <div class="chat-readonly-notice">"Read-only: native sub-agent"</div>
            </Show>

            <Show when=move || backend_notice.get().is_some()>
                <div class="chat-backend-notice">
                    <span class="chat-backend-notice-text">
                        {move || backend_notice.get().map(|n| n.message()).unwrap_or_default()}
                    </span>
                    <button
                        class="chat-backend-notice-cta"
                        on:click={
                            let notice_state = notice_state.clone();
                            move |_| {
                                notice_state.settings_tab_request.set(Some("Backends"));
                                notice_state.settings_open.set(true);
                            }
                        }
                    >
                        {move || backend_notice.get().map(|n| n.cta()).unwrap_or_default()}
                    </button>
                </div>
            </Show>

            <crate::voice::VoiceComposerBar agent_ref=agent_ref composer=composer.clone() />

            <div class="chat-input-row">
                <Show when=move || slash_open.get()>
                    <div
                        class="chat-slash-menu"
                        role="listbox"
                        aria-label="Slash commands"
                        data-test="chat-slash-menu"
                    >
                        {move || {
                            let selected = slash_selected.get();
                            slash_matches
                                .get()
                                .into_iter()
                                .enumerate()
                                .map(|(index, command)| {
                                    let is_selected = index == selected;
                                    let SlashCommand { name, description, input_hint } = command;
                                    view! {
                                        <button
                                            type="button"
                                            class=if is_selected { "chat-slash-option selected" } else { "chat-slash-option" }
                                            role="option"
                                            aria-selected=is_selected.to_string()
                                            data-test="chat-slash-option"
                                            tabindex="-1"
                                            on:mousedown=move |ev: web_sys::MouseEvent| {
                                                // Keep the textarea focused so the
                                                // completed draft stays editable.
                                                ev.prevent_default();
                                                accept_slash_command.run(index);
                                            }
                                            on:mouseenter=move |_| slash_selected.set(index)
                                        >
                                            <span class="chat-slash-name">{format!("/{name}")}</span>
                                            {input_hint.map(|hint| view! { <span class="chat-slash-hint">{hint}</span> })}
                                            {description.map(|text| view! { <span class="chat-slash-desc">{text}</span> })}
                                        </button>
                                    }
                                })
                                .collect::<Vec<_>>()
                        }}
                    </div>
                </Show>
                <Show when=move || can_attach.get() && chat_appearance.get().uses_ink_chrome()>
                    <button
                        class="ink-composer-attach"
                        type="button"
                        aria-label="Attach image"
                        title="Attach image"
                        on:click=on_attach_image
                    >
                        <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true">
                            <path d="M8 12.5 14.5 6a3 3 0 0 1 4.25 4.25l-8.5 8.5a5 5 0 0 1-7.07-7.07l9.2-9.2M6 14.5l8.5-8.5" stroke-linecap="round" stroke-linejoin="round" />
                        </svg>
                    </button>
                </Show>
                <textarea
                    class="chat-textarea"
                    placeholder=move || {
                        if is_terminated.get() {
                            "Agent stopped — use Fork + send, Resume in Sessions, or New Chat"
                        } else {
                            "Type a message or drop images..."
                        }
                    }
                    prop:disabled=move || is_readonly.get()
                    on:input=on_input
                    on:keydown=on_keydown
                    on:paste=on_paste
                    rows="1"
                    node_ref=textarea_ref
                    spellcheck="false"
                    {..leptos::attr::custom::custom_attribute("autocorrect", "off")}
                    autocapitalize="none"
                    autocomplete="off"
                />
                <div
                    class="chat-textarea-measure"
                    aria-hidden="true"
                    node_ref=textarea_measure_ref
                ></div>
                <crate::voice::VoiceComposerButton agent_ref=agent_ref composer=composer.clone() />
                {inline_session_settings}
                <div
                    class="chat-send-split"
                    role="group"
                    aria-label="Send actions"
                    on:keydown=on_split_keydown
                >
                    <button
                        class="chat-send-btn chat-send-btn-text chat-send-split-primary"
                        data-test="chat-send-primary"
                        disabled=move || {
                            if is_terminated.get() {
                                return true;
                            }
                            let mode = ui_mode.get();
                            let is_steer_now = is_steer.get();
                            let readonly = is_readonly.get();
                            // thinking+empty → Cancel, enabled until the
                            // interrupt is sent; disabled while it is unanswered
                            // so the turn cannot be cancelled twice.
                            if mode.1 && !is_steer_now && !readonly {
                                interrupt_in_flight.get()
                            } else {
                                !can_send() || default_send_action.get().is_none()
                            }
                        }
                        on:click=on_click_primary
                        aria-label=move || {
                            if is_terminated.get() {
                                "Agent stopped. Use Fork + send, Resume in Sessions, or New Chat."
                            } else {
                                let mode = ui_mode.get();
                                let is_steer_now = is_steer.get();
                                let readonly = is_readonly.get();
                                if mode.1 && !is_steer_now && !readonly {
                                    "Cancel current turn"
                                } else if is_steer_now && !readonly {
                                    default_send_label()
                                } else if default_send_action.get().is_none() {
                                    "Choose send action"
                                } else {
                                    "Send message"
                                }
                            }
                        }
                        title=move || {
                            if is_terminated.get() {
                                return "Agent stopped — use Fork + send, Resume in Sessions, or New Chat";
                            }
                            let mode = ui_mode.get();
                            let is_steer_now = is_steer.get();
                            let readonly = is_readonly.get();
                            if mode.1 && !is_steer_now && !readonly {
                                if interrupt_in_flight.get() {
                                    "Cancelling — waiting for the backend to stop this turn"
                                } else {
                                    "Cancel current turn"
                                }
                            }
                            else if is_steer_now && !readonly {
                                match default_send_action.get() {
                                    Some(DefaultSendAction::CancelAndSend) => "Cancel + send (Enter)",
                                    Some(DefaultSendAction::Queue) => "Queue message (Enter)",
                                    Some(DefaultSendAction::Steer) => "Steer (Enter)",
                                    None => "Choose Default send action in Settings → Appearance",
                                }
                            }
                            else if default_send_action.get().is_none() { "Choose Default send action in Settings → Appearance" }
                            else { "Send message (Enter)" }
                        }
                    >
                        <span class="chat-send-label">{move || {
                            if is_terminated.get() {
                                return "Terminated";
                            }
                            let mode = ui_mode.get();
                            let is_steer_now = is_steer.get();
                            let readonly = is_readonly.get();
                            if mode.1 && !is_steer_now && !readonly {
                                if interrupt_in_flight.get() { "Cancelling\u{2026}" } else { "Cancel" }
                            }
                            else if is_steer_now && !readonly { default_send_label() }
                            else if default_send_action.get().is_none() { "Choose send action" }
                            else { "Send" }
                        }}</span>

                    </button>
                    <button
                        type="button"
                        class="chat-send-btn chat-send-split-toggle"
                        data-test="chat-send-menu-toggle"
                        aria-haspopup="menu"
                        aria-expanded=move || {
                            if menu_open.get() { "true" } else { "false" }
                        }
                        aria-label="More send actions"
                        title="More send actions"
                        disabled=move || !menu_has_items.get()
                        on:click=move |_| menu_open.update(|open| *open = !*open)
                    >
                        <span aria-hidden="true">"⌄"</span>
                    </button>
                    <Show when=move || menu_open.get() && menu_has_items.get()>
                        <div
                            class="chat-send-menu-backdrop"
                            on:click=move |_| menu_open.set(false)
                        ></div>
                        <div
                            class="chat-send-menu"
                            role="menu"
                            aria-label="Send actions"
                            data-test="chat-send-menu"
                        >
                            <Show when=move || can_attach.get()>
                                <button
                                    type="button"
                                    class="chat-send-menu-item"
                                    role="menuitem"
                                    data-test="chat-send-menu-attach"
                                    on:click=on_attach_image
                                >
                                    <span class="chat-send-menu-label">"Attach image"</span>
                                </button>
                            </Show>
                            <Show when=move || can_set_goal.get()>
                                <button type="button" class="chat-send-menu-item" role="menuitem" data-test="chat-send-menu-goal" on:click=move |_| on_menu_goal.run(())>
                                    <span class="chat-send-menu-label">"Send as goal"</span>
                                </button>
                            </Show>
                            <Show when=move || can_interrupt() && is_steer.get() && default_send_action.get() != Some(DefaultSendAction::Queue)>
                                <button type="button" class="chat-send-menu-item" role="menuitem"
                                    data-test="chat-send-menu-queue" title="Queue message" on:click=on_menu_queue>
                                    <span class="chat-send-menu-label">"Queue"</span>
                                </button>
                            </Show>
                            <Show when=move || can_interrupt() && is_steer.get() && default_send_action.get() != Some(DefaultSendAction::CancelAndSend)>
                                <button
                                    type="button"
                                    class="chat-send-menu-item"
                                    role="menuitem"
                                    data-test="chat-send-menu-cancel-send"
                                    title="Cancel the current turn and send your message (Cmd/Ctrl+Enter)"
                                    on:click=on_menu_cancel_send
                                >
                                    <span class="chat-send-menu-label">"Cancel + send"</span>
                                    <span class="chat-send-menu-shortcut" aria-hidden="true">
                                        "⌘↵"
                                    </span>
                                </button>
                            </Show>
                            <Show when=move || can_interrupt() && is_steer.get() && default_send_action.get() != Some(DefaultSendAction::Steer)>
                                <button
                                    type="button"
                                    class="chat-send-menu-item"
                                    role="menuitem"
                                    data-test="chat-send-menu-steer"
                                    title="Steer between model requests when supported (Cmd/Ctrl+Alt+Enter)"
                                    on:click=on_menu_steer
                                >
                                    <span class="chat-send-menu-label">"Steer"</span>
                                    <span class="chat-send-menu-shortcut" aria-hidden="true">
                                        "⌘⌥↵"
                                    </span>
                                </button>
                            </Show>
                            <Show when=move || can_btw.get()>
                                <button
                                    type="button"
                                    class="chat-send-menu-item"
                                    role="menuitem"
                                    data-test="chat-send-menu-ask-aside"
                                    title="Fork + send — forks this session and sends the draft to the fork"
                                    on:click=on_menu_btw
                                >
                                    <span class="chat-send-menu-label">"Fork + send"</span>
                                    <span class="chat-send-menu-shortcut" aria-hidden="true">
                                        "⌘⇧↵"
                                    </span>
                                </button>
                            </Show>
                            <Show when=move || can_interrupt() && is_steer.get()>
                                <button
                                    type="button"
                                    class="chat-send-menu-item"
                                    role="menuitem"
                                    data-test="chat-send-menu-cancel"
                                    // Same single-submit rule as the primary
                                    // button: one interrupt per turn.
                                    disabled=move || interrupt_in_flight.get()
                                    title=move || if interrupt_in_flight.get() {
                                        "Cancelling \u{2014} waiting for the backend to stop this turn"
                                    } else {
                                        "Cancel the current turn"
                                    }
                                    on:click=on_menu_cancel
                                >
                                    <span class="chat-send-menu-label">{move || {
                                        if interrupt_in_flight.get() { "Cancelling\u{2026}" }
                                        else { "Cancel" }
                                    }}</span>
                                </button>
                            </Show>
                        </div>
                    </Show>
                </div>
            </div>
            </div>
        </div>
            {session_settings_footer}
        </div>
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{ActiveAgentRef, AgentInfo, AppState, ConnectionStatus, TabContent};
    use crate::wasm_test_support::mount_to;
    use protocol::{AgentId, AgentOrigin, BackendKind, SessionId, StreamPath};
    use serde_json::Value as JsonValue;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    const HOST: &str = "host-1";
    const AGENT: &str = "agent-1";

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

    /// Install a minimal `window.__TAURI__.core.invoke` stub so the bridge's
    /// `send_host_line` resolves in the headless test environment, which has no
    /// Tauri host. Without it, `submit_chat_input` performs its synchronous
    /// optimistic clear and then asynchronously *reverts* it via
    /// `restore_submitted_input` when the real send fails — and whether that
    /// async revert lands before or after a test's `next_tick().await` depends
    /// on total event-loop load, so the "draft cleared" assertion passes in
    /// isolation but races under the full suite. A succeeding send keeps the
    /// draft cleared, matching production. Only `send_host_line` is resolved;
    /// every other command keeps the default "no host" rejection so unrelated
    /// behaviour is unchanged.
    fn stub_send_host_line() {
        use wasm_bindgen::closure::Closure;
        let window = web_sys::window().unwrap();
        let invoke = Closure::<dyn Fn(JsValue, JsValue) -> js_sys::Promise>::new(
            |cmd: JsValue, _args: JsValue| {
                if cmd.as_string().as_deref() == Some("send_host_line") {
                    js_sys::Promise::resolve(&JsValue::NULL)
                } else {
                    js_sys::Promise::reject(&JsValue::from_str("no tauri host in test"))
                }
            },
        );
        let core = js_sys::Object::new();
        js_sys::Reflect::set(&core, &"invoke".into(), invoke.as_ref()).unwrap();
        let tauri = js_sys::Object::new();
        js_sys::Reflect::set(&tauri, &"core".into(), &core).unwrap();
        js_sys::Reflect::set(&window, &"__TAURI__".into(), &tauri).unwrap();
        invoke.forget();
        js_sys::eval(
            r#"
            window.__desktop_drag_listeners = [];
            window.__TAURI__.event = {
                listen: (name, callback) => {
                    const entries = window.__desktop_drag_listeners;
                    const entry = {name, callback};
                    entries.push(entry);
                    return Promise.resolve(() => entries.splice(entries.indexOf(entry), 1));
                }
            };
        "#,
        )
        .unwrap();
    }

    /// Connect the active chat tab to a single live agent and optionally seed a
    /// draft / running turn / forkable session, mirroring how the dispatcher
    /// populates state when a chat is open.
    fn configure(state: &AppState, session: bool, running: bool, input: &str) {
        stub_send_host_line();
        let agent_id = AgentId(AGENT.to_owned());
        state.agents.set(vec![AgentInfo {
            owner: None,
            tyde_permissions: Default::default(),
            host_id: HOST.to_owned(),
            agent_id: agent_id.clone(),
            name: "Agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            team_member_id: None,
            session_id: session.then(|| SessionId("sess-1".to_owned())),
            custom_agent_id: None,
            workflow: None,
            created_at_ms: 0,
            instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
            started: true,
            fatal_error: None,
            activity_summary: Default::default(),
            review_recipient: false,
        }]);
        state.connection_statuses.update(|m| {
            m.insert(HOST.to_owned(), ConnectionStatus::Connected);
        });
        state.host_streams.update(|streams| {
            streams.insert(HOST.to_owned(), StreamPath("/host/host-1".to_owned()));
        });
        if running {
            state.agent_turn_active.update(|m| {
                m.insert(agent_id.clone(), true);
            });
        }
        state.open_tab(
            TabContent::chat_with_agent(ActiveAgentRef {
                host_id: HOST.to_owned(),
                agent_id,
            }),
            "Chat".to_owned(),
            true,
        );
        // Seeded after the tab exists: a draft belongs to a chat, so there has
        // to be a chat for it to belong to. Writing first would land the text
        // on the detached composer the workspace uses when no chat is open,
        // and the mounted composer would come up empty.
        if !input.is_empty() {
            state.composer_untracked().text.set(input.to_owned());
        }
    }

    /// Like [`stub_send_host_line`] but records every `send_host_line` call into
    /// `window.__test_interrupt_calls`, so a test can count the frames actually
    /// sent rather than infer them from UI state.
    fn stub_send_recording() -> js_sys::Array {
        let calls = js_sys::eval(
            r#"
            (function() {
                window.__test_interrupt_calls = [];
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    if (cmd === 'send_host_line') {
                        window.__test_interrupt_calls.push(JSON.stringify(args || {}));
                        return Promise.resolve(null);
                    }
                    return Promise.reject('no tauri host in test');
                };
                return window.__test_interrupt_calls;
            })();
            "#,
        )
        .expect("install recording stub");
        calls.dyn_into::<js_sys::Array>().expect("array")
    }

    /// A stub whose `send_host_line` always rejects, for the transport-failure
    /// path.
    ///
    /// `window.__TAURI__` is a genuine global shared by every test on the wasm
    /// test thread, so a rejecting stub left installed would leak into whatever
    /// runs next — and a send that fails where the test expected it to succeed
    /// produces exactly the async error paths `stub_send_host_line` documents
    /// as racy. Callers must restore a resolving stub with
    /// [`stub_send_host_line`] before returning.
    fn stub_send_failing() {
        js_sys::eval(
            r#"
            (function() {
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function() {
                    return Promise.reject('send failed');
                };
            })();
            "#,
        )
        .expect("install failing stub");
    }

    /// Count recorded `send_host_line` calls carrying an Interrupt frame.
    ///
    /// The envelope is nested as a JSON *string* inside the invoke args, so a
    /// substring search over the stringified args never matches: the inner
    /// quotes are escaped (`\\"interrupt\\"`), and looking for `"interrupt"`
    /// silently finds nothing and reports zero frames for a frame that was in
    /// fact sent. Parse both layers, exactly as the agents_panel harness does.
    fn interrupt_frames(calls: &js_sys::Array) -> usize {
        calls
            .iter()
            .filter_map(|entry| entry.as_string())
            .filter_map(|args| serde_json::from_str::<JsonValue>(&args).ok())
            .filter_map(|args| {
                args.get("line")
                    .and_then(|line| line.as_str())
                    .and_then(|line| serde_json::from_str::<JsonValue>(line).ok())
            })
            .filter(|envelope| {
                envelope.get("kind").and_then(|kind| kind.as_str()) == Some("interrupt")
            })
            .count()
    }

    fn drag_event(event: &str, offered_type: &str, with_image: bool) -> web_sys::DragEvent {
        js_sys::eval(&format!(
            r#"
            (function() {{
                const transfer = new DataTransfer();
                transfer.setData({offered_type}, "file:///tmp/ubuntu-drop.png");
                if ({with_image}) {{
                    transfer.items.add(new File(
                        [new Uint8Array([137, 80, 78, 71])],
                        "ubuntu-drop.png",
                        {{ type: "image/png" }}
                    ));
                }}
                return new DragEvent({event}, {{
                    bubbles: true,
                    cancelable: true,
                    dataTransfer: transfer
                }});
            }})()
            "#,
            event = serde_json::to_string(event).expect("encode event type"),
            offered_type = serde_json::to_string(offered_type).expect("encode offered type"),
        ))
        .expect("construct drag event")
        .dyn_into::<web_sys::DragEvent>()
        .expect("drag event")
    }

    #[wasm_bindgen_test]
    async fn typing_capture_exports_bounded_private_context_without_blocking_on_host() {
        let capture = crate::perf::diagnostic_tests::Capture::with_observer(true);
        let container = make_container();
        let state = AppState::new();
        configure(&state, true, false, "");
        let state_for_mount = state.clone();
        let _handle = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;
        let textarea = container
            .query_selector("textarea")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        // Disabled recording must not retain even a real input event.
        textarea.set_value("private draft");
        textarea
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        capture.start();
        assert_eq!(capture.export()["records"].as_array().unwrap().len(), 0);
        js_sys::eval(
            r#"
            window.__diagnosticHostRelease = null;
            window.__diagnosticHostEntered = new Promise(entered => {
                window.__TAURI__.core.invoke = () => new Promise(resolve => {
                    window.__diagnosticHostRelease = resolve;
                    entered();
                });
            });
        "#,
        )
        .unwrap();
        let sent = crate::bridge::send_host_line(crate::bridge::SendHostLineRequest {
            host_id: "private-native-host".to_owned(),
            line: "private source credential argv bearer".to_owned(),
        });
        // Poll the real frontend bridge future to its explicit host barrier.
        let sent = wasm_bindgen_futures::future_to_promise(async move {
            sent.await.map(|()| JsValue::NULL).map_err(JsValue::from)
        });
        wasm_bindgen_futures::JsFuture::from(
            js_sys::eval("window.__diagnosticHostEntered")
                .unwrap()
                .dyn_into::<js_sys::Promise>()
                .unwrap(),
        )
        .await
        .unwrap();
        assert!(
            js_sys::eval("typeof window.__diagnosticHostRelease === 'function'")
                .unwrap()
                .as_bool()
                .unwrap()
        );
        textarea.set_value("private chat text");
        textarea
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert!(
            textarea.value() == "private chat text",
            "typing remains responsive while the host is pending"
        );
        capture.step("timer", 1200.0);
        capture.step("frame", 0.0);
        let incident = capture.export();
        assert!(
            incident["records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["operation"] == "composer_input")
        );
        assert_eq!(incident["active"][0]["kind"], "async_wait");
        assert_eq!(
            incident["gaps"][0]["pendingAsync"][0]["detail"],
            "send_host_line"
        );
        assert_eq!(incident["gaps"][0]["intervalMs"], 1200.0);
        assert_eq!(incident["capabilities"]["longtask"], "observing");
        assert_eq!(
            incident["capabilities"]["longAnimationFrame"],
            "unsupported"
        );
        assert!(
            incident["gaps"][0]["browserWork"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        wasm_bindgen_futures::JsFuture::from(capture.browser_work(1100.0, 1300.0))
            .await
            .unwrap();
        let attributed = capture.export();
        let browser = &attributed["gaps"][0]["browserWork"][0];
        assert_eq!(browser["operation"], "longtask");
        assert_eq!(browser["startMs"], 1100.0);
        assert_eq!(browser["endMs"], 1300.0);
        assert_eq!(browser["durationMs"], 200.0);
        js_sys::eval("window.__diagnosticHostRelease(null); delete window.__diagnosticHostRelease; delete window.__diagnosticHostEntered;").unwrap();
        wasm_bindgen_futures::JsFuture::from(sent).await.unwrap();
        // Exercise typed host dispatch and synchronous rendering with private payloads.
        crate::dispatch::clear_host_seqs("private-native-host");
        crate::dispatch::dispatch_envelope(
            &state,
            "private-native-host",
            protocol::Envelope::from_payload(
                StreamPath("/host/private-native-host".to_owned()),
                protocol::FrameKind::Welcome,
                0,
                &protocol::WelcomePayload {
                    mobile_client_bootstrap: None,
                    protocol_version: protocol::PROTOCOL_VERSION,
                    tyde_version: protocol::TYDE_VERSION,
                    release_version: None,
                },
            )
            .unwrap(),
        );
        let output = crate::markdown::render_markdown("**private source**");
        let rendered = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("div")
            .unwrap();
        rendered.set_inner_html(&output);
        container.append_child(&rendered).unwrap();
        assert!(
            rendered.text_content().unwrap() == "private source\n",
            "markdown preserves the supplied text"
        );
        // Explicit clock advancement proves measured overlap/union, not CPU speed.
        {
            let _outer = crate::perf::UiSpan::new(crate::perf::UiOperation::Markdown, 0, 0);
            capture.step("clock", 300.0);
            {
                let _inner =
                    crate::perf::UiSpan::new(crate::perf::UiOperation::SyntaxHighlight, 0, 0);
                textarea
                    .dispatch_event(&web_sys::Event::new("input").unwrap())
                    .unwrap();
                capture.step("clock", 400.0);
            }
            capture.step("clock", 300.0);
        }
        capture.step("timer", 0.0);
        let measured = capture.export();
        assert_eq!(measured["gaps"][2]["instrumentedClientUnionMs"], 1000.0);
        assert_eq!(measured["gaps"][2]["unattributedIntervalMs"], 0.0);
        capture.visible(false);
        capture.step("timer", 2000.0);
        capture.step("frame", 0.0);
        assert_eq!(
            capture.export()["gaps"].as_array().unwrap().len(),
            3,
            "hidden time is not a foreground stall"
        );
        capture.visible(true);
        capture.step("frame", 80.0);
        assert_eq!(
            capture.export()["gaps"].as_array().unwrap().len(),
            3,
            "returning to the foreground resets both baselines"
        );
        for _ in 0..1100 {
            textarea
                .dispatch_event(&web_sys::Event::new("input").unwrap())
                .unwrap();
        }
        assert_eq!(capture.export()["gaps"][0]["browserWork"][0], *browser);
        // Stop in the same task as enqueueing: delivery has not run, so the
        // recorder must drain the real observer queue before disconnecting it.
        for duration in 1..=14 {
            drop(capture.browser_work(1100.0, 1100.0 + f64::from(duration)));
        }
        capture.stop();
        let exported = capture.export();
        let browser_work = exported["gaps"][0]["browserWork"].as_array().unwrap();
        assert_eq!(browser_work.len(), 12, "incident attribution stays bounded");
        assert_eq!(browser_work[0]["durationMs"], 3.0);
        assert_eq!(browser_work[11]["durationMs"], 14.0);
        assert_eq!(exported["records"].as_array().unwrap().len(), 1024);
        assert!(exported["loss"]["recordsOverwritten"].as_u64().unwrap() > 0);
        assert_eq!(
            exported["gaps"][0]["pendingAsync"][0]["detail"],
            "send_host_line"
        );
        let safe = exported.to_string();
        for secret in ["private", "credential", "argv", "bearer"] {
            assert!(
                !safe.contains(secret),
                "diagnostic export contains forbidden content category"
            );
        }
        capture.step("timer", 2000.0);
        textarea
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        assert_eq!(capture.export(), exported, "stopped capture is immutable");
        capture.start();
        assert!(capture.export()["records"].as_array().unwrap().is_empty());
        stub_send_host_line();
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn native_goal_menu_requires_capability_and_keeps_normal_send() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, true, false, "Finish the output");
        let state_for_mount = state.clone();
        let _handle = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;
        query(&container, "[data-test='chat-send-menu-toggle']")
            .expect("send menu")
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(query(&container, "[data-test='chat-send-menu-goal']").is_none());
        let agent_id = AgentId(AGENT.to_owned());
        state.goal_capabilities.update(|caps| {
            caps.insert(
                agent_id.clone(),
                protocol::GoalCapabilities {
                    set: true,
                    pause: true,
                    resume: true,
                    clear: true,
                },
            );
        });
        next_tick().await;
        let calls = stub_send_recording();
        query(&container, "[data-test='chat-send-menu-goal']")
            .expect("native goal menu item")
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        next_tick().await;
        assert_eq!(calls.length(), 1);
        let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
        let envelope: JsonValue =
            serde_json::from_str(args["line"].as_str().expect("outgoing frame")).unwrap();
        assert_eq!(envelope["kind"], "goal_control");
        assert_eq!(envelope["payload"]["objective"], "Finish the output");
        state.native_goals.update(|goals| {
            goals.insert(
                agent_id,
                protocol::NativeGoal {
                    objective: "Finish the output".to_owned(),
                    status: protocol::GoalStatus::Active,
                    token_budget: None,
                    tokens_used: None,
                    time_used_seconds: None,
                },
            );
        });
        state
            .composer_untracked()
            .text
            .set("Apply this correction".to_owned());
        next_tick().await;
        let send = primary(&container);
        assert!(!send.has_attribute("disabled"));
        assert_eq!(send.text_content().unwrap().trim(), "Send");
        send.dyn_into::<HtmlElement>().unwrap().click();
        next_tick().await;
        next_tick().await;
        assert_eq!(calls.length(), 2);
        let args: JsonValue = serde_json::from_str(&calls.get(1).as_string().unwrap()).unwrap();
        let envelope: JsonValue =
            serde_json::from_str(args["line"].as_str().expect("normal frame")).unwrap();
        assert_eq!(
            assert_human_payload(&envelope, protocol::HumanInputAction::Send)["message"],
            "Apply this correction"
        );
        stub_send_host_line();
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn repeated_cancel_clicks_send_one_interrupt() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, false, true, "");
        let calls = stub_send_recording();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let primary_btn: HtmlElement = primary(&container).dyn_into().unwrap();
        assert_eq!(
            primary_btn.text_content().unwrap_or_default().trim(),
            "Cancel",
            "precondition: thinking with an empty composer offers Cancel"
        );

        // Two clicks back to back, before any reactive re-render can intervene.
        primary_btn.click();
        primary_btn.click();
        next_tick().await;
        next_tick().await;

        assert_eq!(
            interrupt_frames(&calls),
            1,
            "one turn must produce exactly one Interrupt frame"
        );

        // And the control now reports the phase rather than staying armed.
        let primary_btn = primary(&container);
        assert!(
            primary_btn
                .text_content()
                .unwrap_or_default()
                .contains("Cancelling"),
            "the in-flight interrupt must be visible on the control, got: {:?}",
            primary_btn.text_content()
        );
        assert!(
            primary_btn.has_attribute("disabled"),
            "Cancel must be disabled while its interrupt is unanswered"
        );
    }

    /// An agent waiting on the user is not thinking, but the wait is the
    /// user's to cancel. Before the server published this state, Cancel was
    /// gated on the turn being active only, so a question left open after
    /// the turn ended could never be withdrawn.
    #[wasm_bindgen_test]
    async fn awaiting_user_offers_cancel_and_says_it_needs_an_answer() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, false, false, "");
        let calls = stub_send_recording();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(
            primary(&container).has_attribute("disabled"),
            "precondition: an idle agent with an empty composer offers nothing"
        );
        assert!(
            query(&container, "[data-testid='chat-awaiting-user']").is_none(),
            "precondition: an idle agent is not waiting on the user"
        );

        state.agent_awaiting_user.update(|set| {
            set.insert(AgentId(AGENT.to_owned()));
        });
        next_tick().await;

        let notice = query(&container, "[data-testid='chat-awaiting-user']")
            .expect("an agent waiting on the user must say so in the composer");
        assert!(
            notice
                .text_content()
                .unwrap_or_default()
                .contains("Needs your answer"),
            "got: {:?}",
            notice.text_content()
        );
        assert!(
            query(&container, "[data-testid='chat-thinking-ring']").is_none(),
            "waiting on the user is not thinking"
        );
        state.agent_turn_active.update(|turns| {
            turns.insert(AgentId(AGENT.to_owned()), true);
        });
        next_tick().await;
        let notice = query(&container, "[data-testid='chat-awaiting-user']")
            .expect("continuing machine work must keep the question notice mounted");
        assert!(
            notice
                .text_content()
                .unwrap_or_default()
                .contains("Needs your answer"),
            "continuing machine work must not hide the question notice"
        );
        state.agent_turn_active.update(|turns| {
            turns.remove(&AgentId(AGENT.to_owned()));
        });
        next_tick().await;
        let primary_btn: HtmlElement = primary(&container).dyn_into().unwrap();
        assert_eq!(
            primary_btn.text_content().unwrap_or_default().trim(),
            "Cancel",
            "waiting on the user must offer Cancel"
        );
        assert!(
            !primary_btn.has_attribute("disabled"),
            "Cancel must be usable while the agent waits on the user"
        );
        primary_btn.click();
        next_tick().await;
        next_tick().await;
        assert_eq!(
            interrupt_frames(&calls),
            1,
            "Cancel while awaiting the user must send one Interrupt frame"
        );
        stub_send_host_line();
    }

    /// R-03: a transport failure means nothing is in flight. Leaving the slot
    /// claimed would strand the control disabled and the card in Cancelling for
    /// the rest of the turn, with no interrupt ever having reached the backend.
    #[wasm_bindgen_test]
    async fn failed_interrupt_releases_the_cancel_control() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, false, true, "");
        stub_send_failing();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let primary_btn: HtmlElement = primary(&container).dyn_into().unwrap();
        primary_btn.click();
        // Let the rejected send settle.
        for _ in 0..4 {
            next_tick().await;
        }

        let agent_id = AgentId(AGENT.to_owned());
        assert!(
            !state.interrupt_pending.get_untracked().contains(&agent_id),
            "a failed send must release the interrupt slot"
        );
        let primary_btn = primary(&container);
        assert!(
            !primary_btn.has_attribute("disabled"),
            "Cancel must be usable again after a failed interrupt"
        );
        assert_eq!(
            primary_btn.text_content().unwrap_or_default().trim(),
            "Cancel",
            "and must stop claiming an interrupt is in flight"
        );

        // Hand the shared global back in a benign state. Leaving the rejecting
        // stub installed makes every later test's sends fail, which is how a
        // local failure fixture turns into unrelated cross-test breakage.
        stub_send_host_line();
    }

    fn query(container: &HtmlElement, sel: &str) -> Option<web_sys::Element> {
        container.query_selector(sel).unwrap()
    }

    fn primary(container: &HtmlElement) -> web_sys::Element {
        query(container, "[data-test='chat-send-primary']").expect("primary button must be present")
    }

    fn caret(container: &HtmlElement) -> web_sys::Element {
        query(container, "[data-test='chat-send-menu-toggle']")
            .expect("caret button must always be present")
    }

    async fn open_menu(container: &HtmlElement) {
        let toggle: HtmlElement = caret(container).dyn_into().unwrap();
        toggle.click();
        next_tick().await;
    }

    /// Label text of every menu item in DOM order. Reads the dedicated label
    /// span so the appended keyboard-shortcut hint (e.g. "⌘↵") does not bleed
    /// into the compared label — the assertions still verify which items render,
    /// in what order, with what label.
    fn menu_item_texts(container: &HtmlElement) -> Vec<String> {
        let nodes = container.query_selector_all("[role='menuitem']").unwrap();
        (0..nodes.length())
            .filter_map(|i| nodes.item(i))
            .map(|n| {
                let el: web_sys::Element = n.dyn_into().unwrap();
                let label = el
                    .query_selector(".chat-send-menu-label")
                    .unwrap()
                    .expect("each menu item must have a label span");
                label.text_content().unwrap_or_default().trim().to_owned()
            })
            .collect()
    }

    /// Build and dispatch a real `keydown` on `target` with the given key and
    /// modifiers, using the global `KeyboardEvent` constructor (the typed
    /// `web_sys::KeyboardEvent` binding isn't an enabled feature). Returns
    /// whether the event's default action was *not* prevented.
    fn dispatch_keydown(target: &web_sys::Element, key: &str, meta: bool, shift: bool) {
        dispatch_keydown_modifiers(target, key, meta, false, shift, false);
    }

    fn dispatch_keydown_modifiers(
        target: &web_sys::Element,
        key: &str,
        meta: bool,
        ctrl: bool,
        shift: bool,
        alt: bool,
    ) {
        let init = js_sys::Object::new();
        js_sys::Reflect::set(&init, &"key".into(), &key.into()).unwrap();
        js_sys::Reflect::set(&init, &"metaKey".into(), &JsValue::from_bool(meta)).unwrap();
        js_sys::Reflect::set(&init, &"ctrlKey".into(), &JsValue::from_bool(ctrl)).unwrap();
        js_sys::Reflect::set(&init, &"altKey".into(), &JsValue::from_bool(alt)).unwrap();
        js_sys::Reflect::set(&init, &"shiftKey".into(), &JsValue::from_bool(shift)).unwrap();
        js_sys::Reflect::set(&init, &"bubbles".into(), &JsValue::TRUE).unwrap();
        js_sys::Reflect::set(&init, &"cancelable".into(), &JsValue::TRUE).unwrap();
        let ctor = js_sys::Reflect::get(&js_sys::global(), &"KeyboardEvent".into()).unwrap();
        let ctor: js_sys::Function = ctor.unchecked_into();
        let args = js_sys::Array::of2(&"keydown".into(), &init);
        let event = js_sys::Reflect::construct(&ctor, &args).unwrap();
        let event: web_sys::Event = event.unchecked_into();
        target.dispatch_event(&event).unwrap();
    }

    fn dispatch_paste(
        target: &web_sys::Element,
        files: &[(&str, &str, &[u8])],
        text: Option<&str>,
    ) -> bool {
        let data_transfer = web_sys::DataTransfer::new().expect("construct clipboard data");
        for (name, media_type, bytes) in files {
            let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(*bytes));
            let options = js_sys::Object::new();
            js_sys::Reflect::set(&options, &"type".into(), &(*media_type).into()).unwrap();
            let file_ctor = js_sys::Reflect::get(&js_sys::global(), &"File".into()).unwrap();
            let file_ctor: js_sys::Function = file_ctor.unchecked_into();
            let args = js_sys::Array::of3(&parts, &(*name).into(), &options);
            let file = js_sys::Reflect::construct(&file_ctor, &args).unwrap();
            let file: web_sys::File = file.unchecked_into();
            data_transfer.items().add_with_file(&file).unwrap();
        }
        if let Some(text) = text {
            data_transfer.set_data("text/plain", text).unwrap();
        }

        let init = js_sys::Object::new();
        js_sys::Reflect::set(&init, &"clipboardData".into(), &data_transfer).unwrap();
        js_sys::Reflect::set(&init, &"bubbles".into(), &JsValue::TRUE).unwrap();
        js_sys::Reflect::set(&init, &"cancelable".into(), &JsValue::TRUE).unwrap();
        let ctor = js_sys::Reflect::get(&js_sys::global(), &"ClipboardEvent".into()).unwrap();
        let ctor: js_sys::Function = ctor.unchecked_into();
        let args = js_sys::Array::of2(&"paste".into(), &init);
        let event = js_sys::Reflect::construct(&ctor, &args).unwrap();
        let event: web_sys::Event = event.unchecked_into();
        target.dispatch_event(&event).unwrap()
    }

    fn stub_native_images() {
        js_sys::eval(r#"
            window.__native_image_reads = [];
            window.__native_clipboard_failure = false;
            window.__native_path_failure = false;
            const original = window.__TAURI__.core.invoke;
            window.__TAURI__.core.invoke = (command, args) => {
                if (command === 'read_clipboard_image') {
                    window.__native_image_reads.push(command);
                    if (window.__native_clipboard_failure) return Promise.reject('Clipboard image read failed');
                    return Promise.resolve({media_type:'image/png',data:'AQID'});
                }
                if (command === 'read_input_image_paths') {
                    window.__native_image_reads.push(command);
                    return Promise.resolve(window.__native_path_failure
                        ? [{Err:'Dropped file is not an image'}]
                        : [{Ok:{name:'linux-drop.png',image:{media_type:'image/png',data:'AQID'}}}]);
                }
                return original(command, args);
            };
        "#).unwrap();
    }

    fn native_drag(event: host_config::DesktopFileDragEvent) {
        let event = serde_wasm_bindgen::to_value(&event).unwrap();
        let callback = js_sys::Function::new_with_args(
            "payload",
            r#"
            for (const entry of window.__desktop_drag_listeners) {
                if (entry.name === 'tyde://desktop-file-drag') entry.callback({payload});
            }
        "#,
        );
        callback.call1(&JsValue::NULL, &event).unwrap();
    }

    fn assert_human_payload(envelope: &JsonValue, action: protocol::HumanInputAction) -> JsonValue {
        let envelope: protocol::Envelope =
            serde_json::from_value(envelope.clone()).expect("outgoing protocol envelope");
        assert_eq!(envelope.kind, FrameKind::HumanInput);
        let payload: protocol::HumanInputPayload = envelope
            .parse_payload()
            .expect("typed human input boundary");
        assert_eq!(payload.action, action);
        assert!(
            payload.request_status,
            "the composer needs the actor verdict"
        );
        assert!(
            !payload.id.0.is_empty(),
            "Human input needs a replay identity"
        );
        serde_json::to_value(payload.input).expect("human message contents")
    }

    fn send_message_payloads(calls: &js_sys::Array) -> Vec<JsonValue> {
        calls
            .iter()
            .filter_map(|entry| entry.as_string())
            .filter_map(|args| serde_json::from_str::<JsonValue>(&args).ok())
            .filter_map(|args| {
                args.get("line")
                    .and_then(|line| line.as_str())
                    .and_then(|line| serde_json::from_str::<JsonValue>(line).ok())
            })
            .filter(|envelope| {
                envelope.get("kind").and_then(|kind| kind.as_str()) == Some("human_input")
                    && envelope["payload"]["action"] == "send"
            })
            .map(|envelope| assert_human_payload(&envelope, protocol::HumanInputAction::Send))
            .collect()
    }

    // ── State matrix row 1: Idle + empty ──────────────────────────────────────
    // Primary "Send" disabled; image attachment remains available.
    #[wasm_bindgen_test]
    async fn idle_empty_send_disabled_attachment_available() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, false, false, "");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Send");
        assert!(
            p.has_attribute("disabled"),
            "Send must be disabled when empty"
        );

        let c = caret(&container);
        assert!(
            !c.has_attribute("disabled"),
            "an empty draft still offers image attachment"
        );

        assert!(
            query(&container, "[data-test='chat-send-menu']").is_none(),
            "no menu should be open"
        );
    }

    #[wasm_bindgen_test]
    async fn draft_refreshes_installation_and_clears_stale_notice() {
        let state = AppState::new();
        configure(&state, false, false, "");
        state.selected_host_id.set(Some(HOST.to_owned()));
        crate::actions::begin_new_chat(&state, Some(BackendKind::Codex));
        state.host_settings_by_host.update(|settings| {
            settings.insert(
                HOST.to_owned(),
                settings_model::HostSettings {
                    workbenches: Default::default(),
                    review: Default::default(),
                    self_improvement: Default::default(),
                    enabled_backends: vec![BackendKind::Codex],
                    default_backend: Some(BackendKind::Codex),
                    ..Default::default()
                },
            );
        });
        let mut info = protocol::BackendSetupInfo {
            backend_kind: BackendKind::Codex,
            status: BackendSetupStatus::NotInstalled,
            installed_version: None,
            docs_url: String::new(),
            install_command: None,
            diagnostic: None,
            sign_in_command: None,
        };
        state.backend_setup_by_host.update(|setup| {
            setup.insert(HOST.to_owned(), vec![info.clone()]);
        });
        let calls = stub_send_recording();
        let container = make_container();
        let mounted_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mounted_state);
            view! { <ChatInput /> }
        });
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("isn't installed")
        );
        let refresh_count = || {
            calls
                .iter()
                .filter_map(|entry| entry.as_string())
                .filter(|entry| entry.contains("backend_setup_refresh"))
                .count()
        };
        assert_eq!(
            refresh_count(),
            1,
            "opening a draft must request fresh installation state"
        );
        info.status = BackendSetupStatus::Installed;
        state.backend_setup_by_host.update(|setup| {
            setup.insert(HOST.to_owned(), vec![info]);
        });
        state.composer_untracked().text.set("hello".to_owned());
        next_tick().await;
        assert!(
            !container
                .text_content()
                .unwrap()
                .contains("isn't installed")
        );
        assert!(!primary(&container).has_attribute("disabled"));
        assert_eq!(
            refresh_count(),
            1,
            "typing and refresh replies must not trigger more probes"
        );
        drop(handle);
        let handle = mount_to(container.clone(), move || {
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;
        assert_eq!(refresh_count(), 2, "reopening a draft must recheck");
        drop(handle);
    }

    // ── State matrix row 2: Idle + input, no session ──────────────────────────
    // Primary "Send" enabled; image attachment is available without a session.
    #[wasm_bindgen_test]
    async fn idle_input_no_session_send_enabled_attachment_available() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, false, false, "hello");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Send");
        assert!(
            !p.has_attribute("disabled"),
            "Send must be enabled with draft"
        );

        let c = caret(&container);
        assert!(
            !c.has_attribute("disabled"),
            "image attachment does not require a session"
        );
    }

    #[wasm_bindgen_test]
    async fn idle_usage_pause_exposes_cancellation() {
        let state = AppState::new();
        configure(&state, false, false, "");
        let agent = ActiveAgentRef {
            host_id: HOST.to_owned(),
            agent_id: AgentId(AGENT.to_owned()),
        };
        state.agent_activity_stats.update(|stats| {
            stats.insert(
                agent.clone(),
                protocol::AgentActivityStats {
                    usage_limit_pause: Some(protocol::UsageLimitPauseState {
                        resume_interrupted_turn: true,
                        compaction_failed: false,
                        phase: protocol::UsageLimitPausePhase::WaitingForQuota,
                        resume_below_percent: 50,
                    }),
                    ..Default::default()
                },
            );
        });
        let calls = stub_send_recording();
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;
        assert!(container.text_content().unwrap().contains("Usage pause:"));
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("fresh usage below 50%")
        );
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Cancel continuation")
        );
        container
            .query_selector(".chat-backend-notice-cta")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        next_tick().await;
        assert_eq!(interrupt_frames(&calls), 1);
        state.agent_activity_stats.update(|stats| {
            stats
                .get_mut(&agent)
                .unwrap()
                .usage_limit_pause
                .as_mut()
                .unwrap()
                .resume_interrupted_turn = false;
        });
        next_tick().await;
        assert!(
            !container
                .text_content()
                .unwrap()
                .contains("Cancel continuation")
        );
        assert!(container.text_content().unwrap().contains("Usage pause:"));
        for (phase, text) in [
            (
                protocol::UsageLimitPausePhase::CompactionDeferred,
                "Compaction deferred until quota recovers",
            ),
            (
                protocol::UsageLimitPausePhase::Compacting,
                "Compacting before releasing held work",
            ),
            (
                protocol::UsageLimitPausePhase::WaitingForIdle,
                "Waiting for the interrupted turn and tools to settle",
            ),
            (
                protocol::UsageLimitPausePhase::RecoveryFailed,
                "Recovery failed",
            ),
        ] {
            state.agent_activity_stats.update(|stats| {
                stats
                    .get_mut(&agent)
                    .unwrap()
                    .usage_limit_pause
                    .as_mut()
                    .unwrap()
                    .phase = phase;
            });
            next_tick().await;
            assert!(container.text_content().unwrap().contains(text));
        }
        state.agent_activity_stats.update(|stats| {
            stats.get_mut(&agent).unwrap().usage_limit_pause = None;
        });
        next_tick().await;
        assert!(!container.text_content().unwrap().contains("Usage pause:"));
        stub_send_host_line();
    }

    #[wasm_bindgen_test]
    async fn stale_active_agent_disables_send_and_keeps_draft() {
        let state = AppState::new();
        configure(&state, false, false, "hello");
        state.agents.set(Vec::new());
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert!(
            p.has_attribute("disabled"),
            "Send must be disabled when the active chat tab has no live agent stream"
        );

        dispatch_keydown(&textarea(&container), "Enter", true, false);
        next_tick().await;

        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "hello",
            "keyboard submit must not clear a draft that has no live agent stream"
        );
    }

    #[wasm_bindgen_test]
    async fn terminated_agent_blocks_same_actor_actions_and_preserves_fork_send() {
        let state = AppState::new();
        configure(&state, true, true, "continue from a fork");
        state.agents.update(|agents| {
            agents[0].fatal_error = Some("backend crashed".to_owned());
        });
        state.interrupt_pending.update(|pending| {
            pending.insert(AgentId(AGENT.to_owned()));
        });
        let calls = stub_send_recording();
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Terminated",
            "fatal state must outrank stale turn and interrupt state"
        );
        assert!(
            p.has_attribute("disabled"),
            "dead actor cannot be submitted to"
        );
        assert!(
            textarea(&container)
                .get_attribute("placeholder")
                .unwrap_or_default()
                .contains("Fork + send"),
            "the editable draft must direct recovery toward a replacement agent"
        );
        assert!(
            !caret(&container).has_attribute("disabled"),
            "a forkable fatal session must retain Fork + send"
        );

        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec!["Attach image".to_owned(), "Fork + send".to_owned()],
            "a fatal actor retains attachments and Fork but offers no Steer or Cancel action"
        );

        dispatch_keydown(&textarea(&container), "Enter", true, false);
        next_tick().await;
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "continue from a fork",
            "same-actor keyboard send must preserve the draft"
        );
        assert_eq!(calls.length(), 0, "same-actor send emits no frame");

        dispatch_keydown(&textarea(&container), "Enter", true, true);
        next_tick().await;
        assert!(
            query(&container, "[data-test='chat-send-menu']").is_none(),
            "keyboard Fork + send must dismiss the menu even though attachment remains available"
        );
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "Fork + send owns and clears the retained draft"
        );
        assert_eq!(
            calls.length(),
            1,
            "the only emitted frame is the host-level fork"
        );

        state.composer_untracked().text.set("new draft".to_owned());
        state.agents.update(|agents| {
            agents[0].session_id = None;
        });
        next_tick().await;
        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec!["Attach image"],
            "without a session, attachments remain editable but Fork + send stays unavailable"
        );
        assert_eq!(
            primary(&container)
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Terminated"
        );
    }

    #[wasm_bindgen_test]
    async fn explicit_composer_agent_controls_ui_when_another_chat_is_active() {
        let state = AppState::new();
        configure(&state, false, false, "send to A");
        let agent_a = ActiveAgentRef {
            host_id: HOST.to_owned(),
            agent_id: AgentId(AGENT.to_owned()),
        };
        let agent_b_id = AgentId("agent-2".to_owned());
        state.agents.update(|agents| {
            agents.push(AgentInfo {
                owner: None,
                tyde_permissions: Default::default(),
                host_id: HOST.to_owned(),
                agent_id: agent_b_id.clone(),
                name: "Agent B".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                team_member_id: None,
                session_id: None,
                custom_agent_id: None,
                workflow: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-2/inst".to_owned()),
                started: true,
                fatal_error: None,
                activity_summary: Default::default(),
                review_recipient: false,
            });
        });
        state.agent_turn_active.update(|turns| {
            turns.insert(agent_b_id.clone(), true);
        });
        state.open_tab(
            TabContent::chat_with_agent(ActiveAgentRef {
                host_id: HOST.to_owned(),
                agent_id: agent_b_id,
            }),
            "Agent B".to_owned(),
            true,
        );

        let mount_state = state.clone();
        let container = make_container();
        let _handle = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            let owner = Signal::derive(move || Some(agent_a.clone()));
            view! { <ChatInput agent_ref=owner /> }
        });
        next_tick().await;

        assert_eq!(
            primary(&container)
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Send",
            "composer bound to idle agent A must not show Queue just because active agent B is running"
        );
    }

    // ── State matrix row 3: Idle + input + session ────────────────────────────
    // Primary "Send" enabled; dropdown offers attachments and Fork + send.
    #[wasm_bindgen_test]
    async fn idle_input_with_session_send_enabled_attachment_and_fork() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, true, false, "hello");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Send");
        assert!(
            !p.has_attribute("disabled"),
            "Send must be enabled with draft"
        );

        let c = caret(&container);
        assert!(
            !c.has_attribute("disabled"),
            "caret must be enabled with a menu item"
        );

        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec!["Attach image".to_owned(), "Fork + send".to_owned()],
            "idle+session menu offers attachment and Fork + send"
        );
    }

    // ── State matrix row 4: Thinking + empty ─────────────────────────────────
    // Primary "Cancel" enabled; attachments remain available while thinking.
    #[wasm_bindgen_test]
    async fn thinking_empty_primary_cancel_attachment_available() {
        let container = make_styled_container();
        let state = AppState::new();
        configure(&state, false, true, "");
        let schema = protocol::SessionSettingsSchema {
            model_resolutions: Default::default(),
            backend_kind: BackendKind::Claude,
            fields: vec![protocol::SessionSettingField {
                key: "verbose".to_owned(),
                label: "Verbose".to_owned(),
                description: None,
                field_type: protocol::SessionSettingFieldType::Toggle { default: false },
                use_slider: false,
                select_options_by_setting: None,
            }],
        };
        state.session_schemas.update(|schemas| {
            schemas.entry(HOST.to_owned()).or_default().insert(
                BackendKind::Claude,
                protocol::SessionSchemaEntry::Ready {
                    schema: schema.clone(),
                },
            );
        });
        state.agent_session_schemas.update(|schemas| {
            schemas.insert(AgentId(AGENT.to_owned()), Some(schema));
        });
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <crate::components::chat_presentation::ChatPresentation><div style="flex: 1"></div><ChatInput /></crate::components::chat_presentation::ChatPresentation><crate::components::settings_panel::SettingsPanel /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Cancel",
            "primary must be Cancel when thinking with empty composer"
        );
        assert!(
            !p.has_attribute("disabled"),
            "Cancel must be enabled while thinking"
        );

        let c = caret(&container);
        assert!(
            !c.has_attribute("disabled"),
            "image attachment stays available during a running turn"
        );

        let composer = query(&container, ".chat-input-area").expect("composer");
        let window = web_sys::window().unwrap();
        let ring = query(&container, "[data-testid='chat-thinking-ring']")
            .expect("a running turn shows the desktop status border");
        let style = window.get_computed_style(&ring).unwrap().unwrap();
        assert_eq!(style.get_property_value("pointer-events").unwrap(), "none");
        let prop = |name: &str| style.get_property_value(name).unwrap();
        // Sidequest fades through transparent edges and a bright middle;
        // the previous two constant-color SVG strokes had a visible seam.
        assert_eq!(
            prop("background-image"),
            "linear-gradient(90deg, rgba(0, 0, 0, 0) 0%, rgb(74, 158, 255) 40%, rgb(74, 158, 255) 60%, rgba(0, 0, 0, 0) 100%)",
            "the border must have Sidequest's continuous transparency gradient"
        );
        assert_eq!(prop("background-size"), "200% 100%");
        assert_eq!(
            prop("filter"),
            "none",
            "a crisp shimmer, not blurred dashes"
        );
        assert_eq!(prop("animation-duration"), "1.6s");
        assert_eq!(prop("animation-timing-function"), "ease-in-out");
        assert_eq!(prop("animation-iteration-count"), "infinite");
        let seek = js_sys::Function::new_with_args(
            "element, time",
            "const animation = element.getAnimations()[0]; animation.pause(); animation.currentTime = time;",
        );
        seek.call2(&wasm_bindgen::JsValue::NULL, &ring, &0.into())
            .unwrap();
        assert_eq!(prop("background-position"), "100% 0px");
        seek.call2(&wasm_bindgen::JsValue::NULL, &ring, &800.into())
            .unwrap();
        assert_eq!(
            prop("background-position"),
            "0% 0px",
            "the gradient sweeps across the border"
        );

        let assert_outline_bounds = || {
            let outline = composer.get_bounding_client_rect();
            let ring_box = ring.get_bounding_client_rect();
            assert!(
                (ring_box.height() - 1.0).abs() < 0.01,
                "top-only shimmer must be one pixel tall, not a box: {}px",
                ring_box.height()
            );

            for (actual, expected) in [
                (ring_box.top(), outline.top()),
                (ring_box.left(), outline.left()),
                (ring_box.right(), outline.right()),
            ] {
                assert!(
                    (actual - expected).abs() < 0.5,
                    "the shimmer spans the composer's top edge"
                );
            }

            let input = query(&container, "textarea")
                .unwrap()
                .get_bounding_client_rect();
            let settings = query(&container, ".session-settings-accordion")
                .expect("session settings footer")
                .get_bounding_client_rect();
            assert!(outline.top() <= input.top() && outline.bottom() >= input.bottom());
            assert!(
                outline.bottom() <= settings.top() + 0.5,
                "the activity outline must stop above Session Settings"
            );
            if let Some(tray) = query(&container, ".inflight-tray") {
                let tray = tray.get_bounding_client_rect();
                assert!(
                    (outline.top() - tray.top()).abs() < 0.5,
                    "the outline starts above the background-task chevron"
                );
                assert!(tray.bottom() <= input.top());
                assert!((outline.left() - tray.left()).abs() < 0.5);
                assert!((outline.right() - tray.right()).abs() < 0.5);
            }
        };
        assert_outline_bounds();
        let settings_toggle = query(&container, ".session-settings-toggle")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let input_height = composer.get_bounding_client_rect().height();
        settings_toggle.click();
        next_tick().await;
        assert!(container.text_content().unwrap().contains("Verbose"));
        assert_outline_bounds();
        assert!((composer.get_bounding_client_rect().height() - input_height).abs() < 0.5);
        settings_toggle.click();
        next_tick().await;

        let mut child = state.agents.get_untracked()[0].clone();
        child.agent_id = AgentId("outline-child".to_owned());
        child.name = "Background builder".to_owned();
        child.parent_agent_id = Some(AgentId(AGENT.to_owned()));
        child.origin = AgentOrigin::AgentControl;
        let child_id = child.agent_id.clone();
        state.agents.update(|agents| agents.push(child));
        state.agent_turn_active.update(|active| {
            active.insert(child_id.clone(), true);
        });
        next_tick().await;
        let header = query(&container, ".inflight-tray-header")
            .expect("background work stays attached to the composer")
            .dyn_into::<HtmlElement>()
            .unwrap();
        if query(&container, ".inflight-tray-body").is_none() {
            header.click();
            next_tick().await;
        }
        assert!(
            container
                .text_content()
                .unwrap()
                .contains("Background builder")
        );
        assert_outline_bounds();
        let expanded_height = composer.get_bounding_client_rect().height();
        header.click();
        next_tick().await;
        assert!(query(&container, ".inflight-tray-body").is_none());
        assert!(composer.get_bounding_client_rect().height() < expanded_height);
        assert_outline_bounds();
        header.click();
        next_tick().await;
        assert!(query(&container, ".inflight-tray-body").is_some());
        assert_outline_bounds();
        let textarea = query(&container, "textarea")
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        textarea.focus().unwrap();
        state
            .composer_untracked()
            .text
            .set("Keep this draft".to_owned());
        for width in ["800px", "390px"] {
            container.style().set_property("width", width).unwrap();
            for appearance in [
                crate::appearance::ChatAppearance::Ink,
                crate::appearance::ChatAppearance::Notebook,
            ] {
                state.chat_appearance.set(appearance);
                next_tick().await;
                // Ink attaches running work as a tab inside the input area, above
                // the composer box; the shimmer outlines the box, not the tab.
                let bounds = ring.get_bounding_client_rect();
                let area = query(&container, ".chat-input-content")
                    .expect("composer box")
                    .get_bounding_client_rect();
                for (actual, expected) in [
                    (bounds.top(), area.top()),
                    (bounds.bottom(), area.bottom()),
                    (bounds.left(), area.left()),
                    (bounds.right(), area.right()),
                ] {
                    assert!((actual - expected).abs() < 0.5, "Ink outlines the composer");
                }
                let tab = query(&container, "[data-testid='ink-activity']")
                    .expect("Ink attaches the running child to the composer")
                    .get_bounding_client_rect();
                assert!(
                    (tab.bottom() - bounds.top()).abs() < 0.5,
                    "the activity tab sits on the shimmer, never under it"
                );
                assert_eq!(prop("padding-top"), "1px");
                assert_eq!(
                    prop("mask-composite"),
                    "exclude, exclude",
                    "Ink leaves the center clear"
                );
                assert_eq!(prop("border-top-left-radius"), "9px");
                assert_eq!(prop("animation-duration"), "1.6s");
                seek.call2(&wasm_bindgen::JsValue::NULL, &ring, &800.into())
                    .unwrap();
                assert_eq!(prop("background-position"), "0% 0px");
                let content = query(&container, ".chat-input-content").unwrap();
                textarea.blur().unwrap();
                let neutral_border = window
                    .get_computed_style(&content)
                    .unwrap()
                    .unwrap()
                    .get_property_value("border-top-color")
                    .unwrap();
                textarea.focus().unwrap();
                let focused_border = window
                    .get_computed_style(&content)
                    .unwrap()
                    .unwrap()
                    .get_property_value("border-top-color")
                    .unwrap();
                assert_eq!(
                    focused_border, neutral_border,
                    "focusing a working composer must not erase the shimmer with a same-color solid border"
                );
                assert_eq!(textarea.value(), "Keep this draft");
                assert!(
                    window.document().unwrap().active_element()
                        == Some(textarea.clone().unchecked_into())
                );
            }
            state
                .chat_appearance
                .set(crate::appearance::ChatAppearance::Current);
            next_tick().await;
            assert_outline_bounds();
            assert_eq!(
                prop("mask-image"),
                "none",
                "Current keeps its original top line"
            );
        }
        state
            .chat_appearance
            .set(crate::appearance::ChatAppearance::Ink);
        next_tick().await;
        let reduced_style = js_sys::Function::new_with_args("ring", r#"
            const changed = [];
            try {
                for (const sheet of document.styleSheets) {
                    for (const rule of sheet.cssRules) {
                        if (rule.media?.mediaText === '(prefers-reduced-motion: reduce)' && rule.cssText.includes('.chat-thinking-ring')) {
                            changed.push(rule);
                            rule.media.mediaText = 'all';
                        }
                    }
                }
                const style = getComputedStyle(ring);
                return [changed.length, style.animationName, style.backgroundImage, style.opacity];
            } finally {
                for (const rule of changed) rule.media.mediaText = '(prefers-reduced-motion: reduce)';
            }
        "#).call1(&wasm_bindgen::JsValue::NULL, &ring).unwrap();
        let reduced_style = js_sys::Array::from(&reduced_style);
        assert!(reduced_style.get(0).as_f64().unwrap() >= 2.0);
        assert_eq!(reduced_style.get(1).as_string().unwrap(), "none");
        assert_eq!(reduced_style.get(2).as_string().unwrap(), "none");
        assert_eq!(reduced_style.get(3).as_string().unwrap(), "0.45");
        // Keep the absolute fixture anchored: making it relative puts this
        // probe in document flow below the containers left by earlier tests.
        let tab = query(&container, ".ink-activity-tab").unwrap();
        tab.dyn_ref::<HtmlElement>().unwrap().click();
        next_tick().await;
        let tab_bounds = tab.get_bounding_client_rect();
        let misplaced_probe = js_sys::Function::new_with_args(
            "container, target",
            "const position=container.style.position;try{container.style.position='relative';const r=target.getBoundingClientRect();return JSON.stringify({relativeTop:r.top,relativeBottom:r.bottom,viewportHeight:innerHeight});}finally{container.style.position=position;}",
        ).call2(&wasm_bindgen::JsValue::NULL, &container, &tab).unwrap();
        wasm_bindgen_test::console_log!(
            "Former relative-fixture probe: {}",
            misplaced_probe.as_string().unwrap()
        );
        wasm_bindgen_test::console_log!(
            "Settings layering probe: tab_top={} tab_bottom={} viewport_height={}",
            tab_bounds.top(),
            tab_bounds.bottom(),
            window.inner_height().unwrap().as_f64().unwrap()
        );
        let is_target_on_top = js_sys::Function::new_with_args(
            "container, target",
            "const r=target.getBoundingClientRect();const hit=document.elementsFromPoint(r.x+r.width/2,r.y+r.height/2).filter(e=>container.contains(e))[0];return target.contains(hit);",
        );
        assert!(
            is_target_on_top
                .call2(&wasm_bindgen::JsValue::NULL, &container, &tab)
                .unwrap()
                .as_bool()
                .unwrap(),
            "the active child tab really occupies the probe before Settings opens"
        );
        assert!(tab_bounds.width() > 0.0 && tab_bounds.height() > 0.0);
        state.settings_open.set(true);
        next_tick().await;
        let bounds = tab.get_bounding_client_rect();
        assert!(
            bounds.width() > 0.0 && bounds.height() > 0.0,
            "the active child tab is rendered beneath Settings"
        );
        assert!(
            bounds.left() >= 0.0
                && bounds.top() >= 0.0
                && bounds.right() <= window.inner_width().unwrap().as_f64().unwrap()
                && bounds.bottom() <= window.inner_height().unwrap().as_f64().unwrap(),
            "the probe lies inside the viewport"
        );
        let hit_test = js_sys::Function::new_with_args(
            "container, x, y",
            "return document.elementsFromPoint(x, y).filter(e => container.contains(e))[0]?.closest('.settings-overlay') != null;",
        );
        assert!(
            hit_test
                .call3(
                    &wasm_bindgen::JsValue::NULL,
                    &container,
                    &(bounds.x() + bounds.width() / 2.0).into(),
                    &(bounds.y() + bounds.height() / 2.0).into()
                )
                .unwrap()
                .as_bool()
                .unwrap(),
            "Settings owns hit testing above the active Ink drawer"
        );
        state.settings_open.set(false);
        next_tick().await;
        assert_eq!(
            primary(&container).text_content().unwrap().trim(),
            "Cancel + send"
        );

        query(&container, ".ink-session-toggle")
            .unwrap()
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let panel =
            query(&container, ".session-settings-panel").expect("Ink model popover is open");
        let panel_bounds = panel.get_bounding_client_rect();
        assert!(panel_bounds.width() > 0.0 && panel_bounds.height() > 0.0);
        assert!(
            is_target_on_top
                .call2(&wasm_bindgen::JsValue::NULL, &container, &panel)
                .unwrap()
                .as_bool()
                .unwrap(),
            "the popover is visible before Settings opens"
        );
        state.settings_open.set(true);
        next_tick().await;
        assert!(
            hit_test
                .call3(
                    &wasm_bindgen::JsValue::NULL,
                    &container,
                    &(panel_bounds.x() + panel_bounds.width() / 2.0).into(),
                    &(panel_bounds.y() + panel_bounds.height() / 2.0).into()
                )
                .unwrap()
                .as_bool()
                .unwrap(),
            "Settings also owns hit testing over the Ink model popover"
        );
        state.settings_open.set(false);
        next_tick().await;
        query(&container, "button[aria-label='Close session settings']")
            .unwrap()
            .dyn_ref::<HtmlElement>()
            .unwrap()
            .click();
        state
            .chat_appearance
            .set(crate::appearance::ChatAppearance::Current);
        next_tick().await;

        state.composer_untracked().text.set(String::new());
        state.agent_turn_active.update(|active| {
            active.remove(&child_id);
        });
        next_tick().await;
        assert!(query(&container, ".inflight-tray").is_none());
        assert_outline_bounds();

        state.agent_turn_active.update(|active| {
            active.remove(&AgentId(AGENT.to_owned()));
        });
        next_tick().await;
        assert!(
            query(&container, "[data-testid='chat-thinking-ring']").is_none(),
            "idle composers have no shimmer"
        );
        assert_eq!(primary(&container).text_content().unwrap().trim(), "Send");
        state
            .chat_appearance
            .set(crate::appearance::ChatAppearance::Ink);
        next_tick().await;
        let content = query(&container, ".chat-input-content").unwrap();
        textarea.blur().unwrap();
        let idle_neutral = window
            .get_computed_style(&content)
            .unwrap()
            .unwrap()
            .get_property_value("border-top-color")
            .unwrap();
        textarea.focus().unwrap();
        let idle_focused = window
            .get_computed_style(&content)
            .unwrap()
            .unwrap()
            .get_property_value("border-top-color")
            .unwrap();
        assert_ne!(
            idle_focused, idle_neutral,
            "idle Ink keeps its visible focus border"
        );
        state.agent_turn_active.update(|active| {
            active.insert(AgentId(AGENT.to_owned()), true);
        });
        next_tick().await;
        let working_focused = window
            .get_computed_style(&content)
            .unwrap()
            .unwrap()
            .get_property_value("border-top-color")
            .unwrap();
        assert_eq!(
            working_focused, idle_neutral,
            "a working focused composer uses the same neutral underlying border as idle unfocused, never opaque shimmer blue"
        );
        state.agent_turn_active.update(|active| {
            active.remove(&AgentId(AGENT.to_owned()));
        });
        next_tick().await;
    }

    // ── State matrix row 5: Thinking + input, no session ─────────────────────
    // Primary "Cancel + send" enabled; caret enabled; dropdown has "Cancel + send", "Steer", "Cancel".
    #[wasm_bindgen_test]
    async fn thinking_input_no_session_cancel_send_primary_queue_steer_menu() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, false, true, "redirect this");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Cancel + send",
            "primary must be Cancel + send when thinking with draft"
        );
        assert!(
            !p.has_attribute("disabled"),
            "Cancel + send must be enabled"
        );

        let c = caret(&container);
        assert!(!c.has_attribute("disabled"), "caret must be enabled");

        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec![
                "Attach image".to_owned(),
                "Queue".to_owned(),
                "Steer".to_owned(),
                "Cancel".to_owned()
            ],
            "thinking+input menu offers attachment, Queue, Steer, Cancel"
        );
    }

    // ── State matrix row 6: Thinking + input + session ───────────────────────
    // Primary "Cancel + send" enabled; caret enabled; dropdown has "Cancel + send", "Steer", "Fork + send", "Cancel".
    #[wasm_bindgen_test]
    async fn thinking_input_with_session_cancel_send_primary_full_menu() {
        let container = make_styled_container();
        let state = AppState::new();
        configure(&state, true, true, "redirect this");
        let mount_state = state.clone();
        let handle = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Cancel + send",
            "primary must be Cancel + send when thinking with draft"
        );
        assert!(
            !p.has_attribute("disabled"),
            "Cancel + send must be enabled"
        );

        container
            .set_attribute(
                "style",
                "position: fixed; bottom: 0; left: 0; width: min(800px, 100vw); height: auto;",
            )
            .unwrap();
        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec![
                "Attach image".to_owned(),
                "Queue".to_owned(),
                "Steer".to_owned(),
                "Fork + send".to_owned(),
                "Cancel".to_owned(),
            ],
            "thinking+session+input menu includes attachment and all existing send actions"
        );

        // Chrome hit a foreign 800x600 max-z fixture DIV over a correct menu.
        // Diagnose component paint separately, but retain global hit checks:
        // an action hidden by a foreign or portal overlay is not clickable.
        // Expose the decorative line's hit target without changing its paint.
        let assert_menu_unobscured = js_sys::Function::new_with_args(
            "container",
            r#"
            const menu = container.querySelector('[role="menu"]');
            for (const animation of menu.getAnimations()) animation.finish();
            const bounds = menu.getBoundingClientRect();
            if (bounds.left < 0 || bounds.top < 0 ||
                bounds.right > document.documentElement.clientWidth ||
                bounds.bottom > document.documentElement.clientHeight)
                throw new Error('Send actions must fit within the viewport');
            const ring = container.querySelector('[data-testid="chat-thinking-ring"]');
            const line = ring.getBoundingClientRect();
            if (!(bounds.top < line.top && bounds.bottom > line.bottom))
                throw new Error('The fixture must exercise the menu/activity-line overlap');
            const original = ring.style.pointerEvents;
            ring.style.pointerEvents = 'auto';
            let hit; let scopedStack;
            const point = [bounds.left + bounds.width / 2, line.top + line.height / 2];
            try {
                scopedStack = document.elementsFromPoint(...point).filter(node => container.contains(node));
                if (!scopedStack.includes(ring)) throw new Error('The activity line must paint at the overlap probe');
                hit = document.elementFromPoint(...point);
            } finally {
                ring.style.pointerEvents = original;
            }
            if (!menu.contains(scopedStack[0]))
                throw new Error('The activity line must paint behind the component menu');
            if (!menu.contains(hit)) {
                const ancestors = [];
                for (let node = hit; node; node = node.parentElement) {
                    ancestors.push({tag: node.tagName, classes: node.className,
                        bounds: node.getBoundingClientRect().toJSON(),
                        zIndex: getComputedStyle(node).zIndex,
                        fixtureOwner: node.getAttribute('data-test-fixture'),
                        withinFixture: container.contains(node)});
                }
                throw new Error('The open send menu must be globally unobscured: ' +
                    JSON.stringify({point, menu: bounds.toJSON(), line: line.toJSON(), ancestors}));
            }
            for (const item of menu.querySelectorAll('[role="menuitem"]')) {
                const box = item.getBoundingClientRect();
                if (box.width <= 0 || box.height <= 0 || !item.contains(
                    document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2)))
                    throw new Error('Every send action must remain a visible hit target');
            }
            "#,
        );
        for (width, draft) in [
            (
                "800px",
                "Review this menu layout\nKeep the existing actions\nPreserve keyboard behavior\nKeep the activity line\nOnly fix its stacking",
            ),
            (
                "420px",
                "Review this menu layout\nKeep the existing actions\nPreserve keyboard behavior\nKeep the activity line\nOnly fix its stacking",
            ),
            ("420px", "Short draft"),
        ] {
            container
                .style()
                .set_property("width", &format!("min({width}, 100vw)"))
                .unwrap();
            state.composer_untracked().text.set(draft.to_owned());
            next_tick().await;
            assert_menu_unobscured
                .call1(&JsValue::NULL, &container)
                .expect("the complete menu must paint above activity and remain clickable");
        }

        let steer = query(&container, "[data-test='chat-send-menu-steer']")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        steer.focus().unwrap();
        dispatch_keydown(&steer, "Escape", false, false);
        next_tick().await;
        assert!(query(&container, "[role='menu']").is_none());
        open_menu(&container).await;
        query(&container, ".chat-send-menu-backdrop")
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(query(&container, "[role='menu']").is_none());
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "Short draft"
        );
        drop(handle);
        container.remove();
    }

    /// Caret is always rendered in the DOM regardless of state — it just becomes
    /// disabled when the dropdown would be empty.
    #[wasm_bindgen_test]
    async fn caret_always_in_dom() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            // No agent, no connection, empty input — the most minimal state.
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let c = query(&container, "[data-test='chat-send-menu-toggle']");
        assert!(
            c.is_some(),
            "caret toggle must always be present in the DOM, even when disabled"
        );
    }

    // Linux WebKitGTK advertises a file-manager drag as `text/uri-list`
    // before exposing its FileList. Exercise the complete user-visible flow
    // from that offer through an image-only send.
    #[wasm_bindgen_test]
    async fn uri_list_image_drop_attaches_and_sends_without_text() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, false, false, "");
        let calls = stub_send_recording();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        crate::app::install_file_drop_navigation_guard();
        next_tick().await;

        let composer = query(&container, ".chat-input-area").expect("composer");
        let offer = drag_event("dragenter", "text/uri-list", false);
        composer.dispatch_event(&offer).expect("dispatch dragenter");
        assert!(
            offer.default_prevented(),
            "the composer must accept a URI-list file offer before a FileList is available"
        );
        next_tick().await;
        assert_eq!(
            query(&container, ".chat-input-drop-copy")
                .and_then(|node| node.text_content())
                .unwrap_or_default(),
            "Drop images to attach",
            "accepting the external offer must show the intended composer's overlay"
        );

        let outside = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .create_element("div")
            .unwrap();
        web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .body()
            .unwrap()
            .append_child(&outside)
            .unwrap();
        let outside_offer = drag_event("dragover", "text/uri-list", false);
        outside
            .dispatch_event(&outside_offer)
            .expect("dispatch outside dragover");
        assert!(
            outside_offer.default_prevented(),
            "an external file offer outside a composer must not navigate the webview"
        );
        let internal_drag = drag_event("dragover", "text/plain", false);
        outside
            .dispatch_event(&internal_drag)
            .expect("dispatch internal dragover");
        assert!(
            !internal_drag.default_prevented(),
            "the external-file guard must leave internal plain-text drag/drop intact"
        );

        let drop = drag_event("drop", "text/uri-list", true);
        composer.dispatch_event(&drop).expect("dispatch image drop");
        for _ in 0..8 {
            next_tick().await;
            if query(&container, ".chat-attachment-thumb").is_some() {
                break;
            }
        }
        let attachment = query(&container, ".chat-attachment-thumb")
            .expect("the dropped image must render as an attachment");
        assert_eq!(
            attachment.get_attribute("alt").as_deref(),
            Some("ubuntu-drop.png")
        );
        assert!(
            !primary(&container).has_attribute("disabled"),
            "an image-only draft must enable Send"
        );

        primary(&container)
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 1, "image-only send must emit one message");
        assert_eq!(
            payloads[0]
                .get("images")
                .and_then(JsonValue::as_array)
                .map(Vec::len),
            Some(1),
            "sending the image-only draft must emit its attachment"
        );
        assert!(
            query(&container, ".chat-attachment-bar").is_none(),
            "the sent attachment must clear from the composer"
        );

        stub_native_images();
        let bounds = composer.get_bounding_client_rect();
        let inside = host_config::DesktopClientPoint {
            x: bounds.left() + 2.0,
            y: bounds.top() + 2.0,
        };
        native_drag(host_config::DesktopFileDragEvent::Enter { position: inside });
        next_tick().await;
        assert_eq!(
            query(&container, ".chat-input-drop-copy")
                .unwrap()
                .text_content()
                .unwrap(),
            "Drop images to attach"
        );
        native_drag(host_config::DesktopFileDragEvent::Over {
            position: host_config::DesktopClientPoint {
                x: bounds.right() + 10.0,
                y: inside.y,
            },
        });
        next_tick().await;
        assert!(query(&container, ".chat-input-drop-overlay").is_none());
        native_drag(host_config::DesktopFileDragEvent::Drop {
            position: host_config::DesktopClientPoint {
                x: bounds.right() + 10.0,
                y: inside.y,
            },
            paths: vec!["/fixture/image.png".into()],
        });
        next_tick().await;
        let reads: js_sys::Array = js_sys::eval("window.__native_image_reads")
            .unwrap()
            .unchecked_into();
        assert_eq!(
            reads.length(),
            0,
            "a drop outside the owning composer must not read or attach files"
        );
        native_drag(host_config::DesktopFileDragEvent::Drop {
            position: inside,
            paths: vec!["/fixture/image.png".into()],
        });
        next_tick().await;
        let preview =
            query(&container, ".chat-attachment-thumb").expect("native Linux drop must attach");
        assert_eq!(
            preview.get_attribute("alt").as_deref(),
            Some("linux-drop.png")
        );
        primary(&container)
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1]["images"][0]["data"], "AQID");
        js_sys::eval("window.__native_path_failure = true").unwrap();
        native_drag(host_config::DesktopFileDragEvent::Drop {
            position: inside,
            paths: vec!["/fixture/document.txt".into()],
        });
        next_tick().await;
        assert!(query(&container, ".chat-attachment-bar").is_none());
        assert_eq!(
            query(&container, ".chat-input-error")
                .unwrap()
                .text_content()
                .unwrap(),
            "Dropped file is not an image"
        );
        native_drag(host_config::DesktopFileDragEvent::Leave);
        outside.remove();
    }

    #[wasm_bindgen_test]
    async fn desktop_attachment_picker_is_available_without_text() {
        let state = AppState::new();
        configure(&state, false, false, "");
        let calls = stub_send_recording();
        let mount_state = state.clone();
        let container = make_container();
        let _handle = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(primary(&container).has_attribute("disabled"));
        assert!(
            !caret(&container).has_attribute("disabled"),
            "an empty desktop draft must offer image attachment in the send chevron"
        );
        open_menu(&container).await;
        assert_eq!(menu_item_texts(&container), vec!["Attach image"]);
        let attach =
            query(&container, "[data-test='chat-send-menu-attach']").expect("attachment menu item");
        let picker = query(&container, "input[type='file']").expect("desktop image picker");
        assert_eq!(picker.get_attribute("accept").as_deref(), Some("image/*"));
        assert!(picker.has_attribute("multiple"));
        let picker_clicks = Rc::new(std::cell::Cell::new(0));
        let clicks = picker_clicks.clone();
        let on_click = Closure::<dyn Fn(web_sys::Event)>::new(move |event: web_sys::Event| {
            event.prevent_default();
            clicks.set(clicks.get() + 1);
        });
        picker
            .add_event_listener_with_callback("click", on_click.as_ref().unchecked_ref())
            .unwrap();
        attach.dyn_into::<HtmlElement>().unwrap().click();
        next_tick().await;
        assert_eq!(picker_clicks.get(), 1, "Attach image must open the picker");
        assert!(query(&container, "[data-test='chat-send-menu']").is_none());

        let parts = js_sys::Array::of1(&js_sys::Uint8Array::from(&[1u8, 2, 3][..]));
        let options = js_sys::Object::new();
        js_sys::Reflect::set(&options, &"type".into(), &"image/png".into()).unwrap();
        let ctor = js_sys::Reflect::get(&js_sys::global(), &"File".into()).unwrap();
        let ctor: js_sys::Function = ctor.unchecked_into();
        let file = js_sys::Reflect::construct(
            &ctor,
            &js_sys::Array::of3(&parts, &"picked.png".into(), &options),
        )
        .unwrap()
        .unchecked_into::<web_sys::File>();
        let transfer = web_sys::DataTransfer::new().unwrap();
        transfer.items().add_with_file(&file).unwrap();
        js_sys::Reflect::set(&picker, &"files".into(), &transfer.files().unwrap()).unwrap();
        picker
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();
        for _ in 0..4 {
            next_tick().await;
        }
        let preview = query(&container, ".chat-attachment-thumb").expect("selected image preview");
        assert_eq!(preview.get_attribute("alt").as_deref(), Some("picked.png"));
        assert!(!primary(&container).has_attribute("disabled"));
        primary(&container)
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["images"][0]["data"], "AQID");
    }

    #[wasm_bindgen_test]
    async fn pasted_images_attach_in_order_and_send_image_only() {
        let state = AppState::new();
        configure(&state, false, false, "");
        let calls = stub_send_recording();
        let container = make_container();
        let mount = || {
            let mount_state = state.clone();
            mount_to(container.clone(), move || {
                provide_context(mount_state.clone());
                view! { <ChatInput /> }
            })
        };
        let original = mount();
        next_tick().await;

        let allowed = dispatch_paste(
            &textarea(&container),
            &[
                ("first.png", "image/png", &[1, 2, 3]),
                ("", "image/jpeg", &[4, 5, 6]),
            ],
            Some("unwanted image representation"),
        );
        assert!(
            !allowed,
            "image paste must suppress its text representation"
        );
        for _ in 0..4 {
            next_tick().await;
        }

        let cards = container
            .query_selector_all(".chat-attachment-card")
            .unwrap();
        assert_eq!(cards.length(), 2, "both pasted images must be visible");
        let names = (0..cards.length())
            .map(|index| {
                let card: web_sys::Element = cards.item(index).unwrap().dyn_into().unwrap();
                card.query_selector(".chat-attachment-name")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["first.png", "Pasted image"],
            "pasted images must retain clipboard order and unnamed images need a useful label"
        );
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "the clipboard's accompanying text must not enter the composer"
        );
        assert!(
            !primary(&container).has_attribute("disabled"),
            "an image-only draft must be sendable"
        );

        let send: HtmlElement = primary(&container).dyn_into().unwrap();
        send.click();
        for _ in 0..3 {
            next_tick().await;
        }
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 1, "image-only send must emit one message");
        assert_eq!(
            payloads[0].get("message").and_then(JsonValue::as_str),
            Some("")
        );
        let images = payloads[0]
            .get("images")
            .and_then(JsonValue::as_array)
            .expect("send payload must contain images");
        assert_eq!(images.len(), 2);
        assert_eq!(
            images[0].get("media_type").and_then(JsonValue::as_str),
            Some("image/png")
        );
        assert_eq!(
            images[0].get("data").and_then(JsonValue::as_str),
            Some("AQID")
        );
        assert_eq!(
            images[1].get("media_type").and_then(JsonValue::as_str),
            Some("image/jpeg")
        );
        assert_eq!(
            images[1].get("data").and_then(JsonValue::as_str),
            Some("BAUG")
        );

        stub_native_images();
        assert!(!dispatch_paste(&textarea(&container), &[], None));
        next_tick().await;
        let preview = query(&container, ".chat-attachment-thumb")
            .expect("an opaque native clipboard image must render a preview");
        assert_eq!(
            preview.get_attribute("alt").as_deref(),
            Some("Pasted image")
        );
        assert!(
            preview
                .get_attribute("src")
                .is_some_and(|src| src.starts_with("blob:")),
            "composer thumbnails must not expose the image bytes in their URLs"
        );
        state
            .composer_untracked()
            .text
            .set("Review this image".to_owned());
        next_tick().await;
        primary(&container)
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1]["images"][0]["data"], "AQID");
        let args: JsonValue = serde_json::from_str(&calls.get(1).as_string().unwrap()).unwrap();
        let sent: protocol::Envelope =
            serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
        let rejected: protocol::HumanInputPayload = sent.parse_payload().unwrap();
        let refusal = protocol::Envelope::from_payload(
            StreamPath("/host/review-queue".to_owned()),
            FrameKind::HumanInputStatus,
            0,
            &protocol::HumanInputStatusPayload {
                agent_id: AgentId(AGENT.to_owned()),
                id: rejected.id,
                status: protocol::HumanInputStatus::Refused {
                    reason: "Message queue with review feedback is too large".to_owned(),
                },
            },
        )
        .unwrap();
        let agent = state.active_agent.get_untracked().unwrap();
        state.tabs_enabled.set(false);
        drop(original);
        state.open_tab(TabContent::empty_chat(), "New chat".to_owned(), true);
        let other = mount();
        js_sys::eval(
            r#"
            window.__old_event_api = window.__TAURI__.event;
            window.__composer_events = {};
            window.__TAURI__.event = {listen: (name, callback) => {
                window.__composer_events[name] = callback;
                return Promise.resolve(() => delete window.__composer_events[name]);
            }};
        "#,
        )
        .unwrap();
        let listeners = crate::app::install_host_listeners(state.clone())
            .await
            .unwrap();
        js_sys::eval(
            r#"window.__composer_events['tyde://host-error']({
            payload: {hostId: 'host-1', message: 'Voice authorization denied'}
        })"#,
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(&state, HOST, refusal);
        for listener in listeners {
            listener.remove();
        }
        js_sys::eval("window.__TAURI__.event = window.__old_event_api; delete window.__old_event_api; delete window.__composer_events;").unwrap();
        crate::components::header::reset_user_notice_for_tests();
        next_tick().await;
        let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
        assert!(field.value().is_empty());
        assert!(query(&container, ".chat-attachment-thumb").is_none());

        drop(other);
        state.open_tab(TabContent::chat_with_agent(agent), "Chat".to_owned(), true);
        let _reopened = mount();
        next_tick().await;
        let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
        assert_eq!(field.value(), "Review this image");
        assert!(query(&container, ".chat-attachment-thumb").is_some());
        primary(&container)
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let retried = send_message_payloads(&calls);
        assert_eq!(retried.len(), 3);
        assert!(
            retried[2] == payloads[1],
            "retry must preserve text and images"
        );
        crate::notices::clear_scope(&crate::notices::NoticeScope::Agent(
            HOST.to_owned(),
            AgentId(AGENT.to_owned()),
        ));
        js_sys::eval("window.__native_clipboard_failure = true").unwrap();
        assert!(!dispatch_paste(&textarea(&container), &[], None));
        next_tick().await;
        assert!(query(&container, ".chat-attachment-bar").is_none());
        assert_eq!(
            query(&container, ".chat-input-error")
                .unwrap()
                .text_content()
                .unwrap(),
            "Clipboard image read failed"
        );
    }

    #[wasm_bindgen_test]
    async fn text_paste_is_not_intercepted() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, false, false, "");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(
            dispatch_paste(&textarea(&container), &[], Some("ordinary text")),
            "plain-text paste must retain the browser's native default action"
        );
        assert!(query(&container, ".chat-attachment-bar").is_none());
    }

    #[wasm_bindgen_test]
    async fn unsupported_backend_rejects_pasted_image_explicitly() {
        let state = AppState::new();
        configure(&state, false, false, "");
        state
            .agents
            .update(|agents| agents[0].backend_kind = BackendKind::Tycode);
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(
            !dispatch_paste(
                &textarea(&container),
                &[("screen.png", "image/png", &[1])],
                None,
            ),
            "recognized image content must be consumed even when the backend rejects it"
        );
        next_tick().await;
        assert!(query(&container, ".chat-attachment-bar").is_none());
        assert_eq!(
            query(&container, ".chat-input-error")
                .and_then(|error| error.text_content())
                .unwrap_or_default()
                .trim(),
            "Tycode does not support image input"
        );
    }

    /// Attachment error banner is absent in the baseline state so it does not
    /// pollute the split-button matrix rows above.
    #[wasm_bindgen_test]
    async fn no_attachment_error_in_baseline() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            configure(&state, false, false, "");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(
            query(&container, ".chat-input-error").is_none(),
            "attachment error banner must not appear in the baseline state"
        );
        assert!(
            query(&container, ".chat-attachment-bar").is_none(),
            "attachment thumbnail bar must not appear when no images are pending"
        );
    }

    /// Primary button never appears as a duplicate item inside the dropdown.
    #[wasm_bindgen_test]
    async fn primary_label_not_duplicated_in_dropdown() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            // thinking+input+session → primary=Cancel + send, menu=Queue/Steer/Fork + send/Cancel
            configure(&state, true, true, "redirect");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        open_menu(&container).await;
        let items = menu_item_texts(&container);
        assert!(
            !items.iter().any(|t| t == "Cancel + send"),
            "Cancel + send (primary label) must not appear as a menu item: {items:?}"
        );
        assert!(
            !items.iter().any(|t| t == "Send"),
            "Send must not appear as a menu item: {items:?}"
        );
    }

    fn textarea(container: &HtmlElement) -> web_sys::Element {
        query(container, "textarea").expect("textarea must be present")
    }

    fn seed_slash_commands(state: &AppState) {
        let command = |name: &str, description: Option<&str>, hint: Option<&str>| SlashCommand {
            name: name.to_owned(),
            description: description.map(str::to_owned),
            input_hint: hint.map(str::to_owned),
        };
        state.slash_commands.update(|map| {
            map.insert(
                AgentId(AGENT.to_owned()),
                protocol::SlashCommandCatalog {
                    commands: vec![
                        command("compact", Some("Summarize the conversation"), Some("focus")),
                        command("context", None, None),
                        command("review", Some("Review the branch"), None),
                    ],
                },
            );
        });
    }

    /// The `/name` labels of the offered completions, in menu order.
    fn slash_option_names(container: &HtmlElement) -> Vec<String> {
        let nodes = container
            .query_selector_all("[data-test='chat-slash-option'] .chat-slash-name")
            .unwrap();
        (0..nodes.length())
            .filter_map(|i| nodes.item(i))
            .map(|node| node.text_content().unwrap_or_default().trim().to_owned())
            .collect()
    }

    fn slash_menu_open(container: &HtmlElement) -> bool {
        query(container, "[data-test='chat-slash-menu']").is_some()
    }

    #[wasm_bindgen_test]
    async fn slash_menu_offers_only_commands_matching_a_bare_prefix() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, true, false, "");
        seed_slash_commands(&state);
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;
        assert!(
            !slash_menu_open(&container),
            "an empty draft offers nothing"
        );

        state.composer_untracked().text.set("/co".to_owned());
        next_tick().await;
        assert_eq!(slash_option_names(&container), ["/compact", "/context"]);
        let first = query(&container, "[data-test='chat-slash-option']").unwrap();
        let first_text = first.text_content().unwrap_or_default();
        assert!(
            first_text.contains("focus") && first_text.contains("Summarize the conversation"),
            "the hint and description must be visible on the offered command, got {first_text:?}"
        );

        state.composer_untracked().text.set("/x".to_owned());
        next_tick().await;
        assert!(!slash_menu_open(&container), "no command starts with x");

        state
            .composer_untracked()
            .text
            .set("/compact focus".to_owned());
        next_tick().await;
        assert!(
            !slash_menu_open(&container),
            "arguments after the command close the menu"
        );

        state
            .composer_untracked()
            .text
            .set("see /compact".to_owned());
        next_tick().await;
        assert!(
            !slash_menu_open(&container),
            "a slash inside prose is not a command"
        );
    }

    #[wasm_bindgen_test]
    async fn slash_menu_keyboard_completes_the_draft_without_sending() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, true, false, "");
        seed_slash_commands(&state);
        let calls = stub_send_recording();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        state.composer_untracked().text.set("/c".to_owned());
        next_tick().await;
        assert_eq!(slash_option_names(&container), ["/compact", "/context"]);
        dispatch_keydown(&textarea(&container), "ArrowDown", false, false);
        next_tick().await;
        dispatch_keydown(&textarea(&container), "Enter", false, false);
        next_tick().await;
        next_tick().await;
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "/context ",
            "Enter on a partial draft completes the selected command"
        );
        let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
        assert_eq!(field.value(), "/context ");
        assert!(
            !slash_menu_open(&container),
            "the completed draft has a trailing space, so nothing is offered"
        );
        assert!(
            send_message_payloads(&calls).is_empty(),
            "completing a command must not send a message"
        );

        state.composer_untracked().text.set("/r".to_owned());
        next_tick().await;
        assert!(slash_menu_open(&container));
        dispatch_keydown(&textarea(&container), "Escape", false, false);
        next_tick().await;
        assert!(!slash_menu_open(&container), "Escape dismisses the menu");
        state.composer_untracked().text.set("/re".to_owned());
        next_tick().await;
        assert!(slash_menu_open(&container), "typing again reopens it");
        dispatch_keydown(&textarea(&container), "Tab", false, false);
        next_tick().await;
        assert_eq!(state.composer_untracked().text.get_untracked(), "/review ");
        stub_send_host_line();
    }

    #[wasm_bindgen_test]
    async fn enter_sends_a_fully_typed_slash_command() {
        let container = make_container();
        let state = AppState::new();
        configure(&state, true, false, "");
        seed_slash_commands(&state);
        let calls = stub_send_recording();
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        state.composer_untracked().text.set("/compact".to_owned());
        next_tick().await;
        assert_eq!(
            slash_option_names(&container),
            ["/compact"],
            "the menu still shows the command the draft spells"
        );
        dispatch_keydown(&textarea(&container), "Enter", false, false);
        next_tick().await;
        next_tick().await;
        let payloads = send_message_payloads(&calls);
        assert_eq!(payloads.len(), 1, "a fully typed command is sent by Enter");
        assert_eq!(payloads[0]["message"], "/compact");
        assert_eq!(state.composer_untracked().text.get_untracked(), "");
        stub_send_host_line();
    }

    /// Cmd+Enter while idle with a draft submits the message: the observable
    /// effect is the draft being cleared, exactly as plain-Enter send does.
    #[wasm_bindgen_test]
    async fn cmd_enter_idle_submits_and_clears_draft() {
        let state = AppState::new();
        configure(&state, false, false, "hello");
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert_eq!(state.composer_untracked().text.get_untracked(), "hello");
        dispatch_keydown(&textarea(&container), "Enter", true, false);
        next_tick().await;

        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "Cmd+Enter must submit and clear the draft"
        );
    }

    /// Cmd+Shift+Enter when Fork + send is available triggers the fork path,
    /// whose observable effect (like clicking "Fork + send") is the draft being
    /// cleared. We can't observe the dispatched protocol frame from this
    /// harness, so the cleared draft is the proxy for the fork being initiated.
    #[wasm_bindgen_test]
    async fn cmd_shift_enter_forks_and_clears_draft() {
        let state = AppState::new();
        // idle + session + input → Fork + send available (can_btw).
        configure(&state, true, false, "fork this");
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert_eq!(state.composer_untracked().text.get_untracked(), "fork this");
        dispatch_keydown(&textarea(&container), "Enter", true, true);
        next_tick().await;

        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "Cmd+Shift+Enter must initiate Fork + send and clear the draft"
        );
    }

    /// Cmd+Shift+Enter when Fork + send is NOT available is a no-op: it must not
    /// submit (clear) the draft, and must not insert a newline.
    #[wasm_bindgen_test]
    async fn cmd_shift_enter_no_fork_is_noop() {
        let state = AppState::new();
        // idle + NO session + input → no fork available.
        configure(&state, false, false, "keep this");
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        dispatch_keydown(&textarea(&container), "Enter", true, true);
        next_tick().await;

        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "keep this",
            "Cmd+Shift+Enter with no fork available must not submit or alter the draft"
        );
    }

    /// Neither running-turn send action may submit to a read-only agent.
    #[wasm_bindgen_test]
    async fn running_send_shortcuts_do_not_submit_to_readonly_agents() {
        let state = AppState::new();
        // thinking + session + input, then mark the agent backend-native so the
        // composer is read-only (matches `active_agent_is_backend_native`).
        configure(&state, true, true, "redirect this");
        state.agents.update(|agents| {
            agents[0].origin = AgentOrigin::BackendNative;
            agents[0].backend_kind = BackendKind::Codex;
        });
        state.agent_session_schemas.update(|schemas| {
            schemas.insert(AgentId(AGENT.to_owned()), None);
        });
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Read-only: native sub-agent"));
        assert!(!text.contains("settings unavailable"));

        let calls = stub_send_recording();
        for (meta, ctrl) in [(true, false), (false, true)] {
            for alt in [false, true] {
                dispatch_keydown_modifiers(&textarea(&container), "Enter", meta, ctrl, false, alt);
                next_tick().await;
            }
        }
        assert_eq!(
            calls.length(),
            0,
            "Read-only shortcuts must not send frames"
        );
        stub_send_host_line();

        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "redirect this",
            "Neither shortcut may submit to a read-only backend-native agent"
        );
    }

    /// Cancel + send restores Interrupt then SendMessage; Steer retains the
    /// server-owned steering contract on its own menu item and Alt chord.
    #[wasm_bindgen_test]
    async fn cancel_send_and_steer_have_distinct_delivery_paths() {
        let storage = web_sys::window().unwrap().local_storage().unwrap().unwrap();
        let saved = storage.get_item("tyde-default-send-action").unwrap();
        storage.remove_item("tyde-default-send-action").unwrap();
        for failure in ["invalid", "read"] {
            storage
                .set_item("tyde-default-send-action", "invalid")
                .unwrap();
            if failure == "read" {
                js_sys::eval(r#"window.__composer_get_item = Storage.prototype.getItem;
                    Storage.prototype.getItem = function(key) {
                        if (key === "tyde-default-send-action") throw new Error("injected storage read failure");
                        return window.__composer_get_item.call(this, key);
                    };"#).unwrap();
            }
            let unresolved = AppState::new();
            crate::components::settings_panel::restore_appearance(&unresolved);
            if failure == "read" {
                js_sys::eval("Storage.prototype.getItem = window.__composer_get_item; delete window.__composer_get_item;").unwrap();
            }
            configure(&unresolved, false, true, "unresolved preference");
            let mount_unresolved = unresolved.clone();
            let error_container = make_container();
            let error_handle = mount_to(error_container.clone(), move || {
                provide_context(mount_unresolved.clone());
                view! {
                    <crate::components::settings_panel::ComposerSettings />
                    <ChatInput />
                }
            });
            next_tick().await;
            assert!(
                error_container
                    .text_content()
                    .unwrap()
                    .contains("could not be loaded")
            );
            assert!(primary(&error_container).has_attribute("disabled"));
            assert_eq!(
                primary(&error_container).text_content().unwrap().trim(),
                "Choose send action"
            );
            let calls = stub_send_recording();
            dispatch_keydown(&textarea(&error_container), "Enter", false, false);
            primary(&error_container)
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
            assert_eq!(
                calls.length(),
                0,
                "unresolved preferences must not cancel or send"
            );
            open_menu(&error_container).await;
            query(&error_container, "[data-test='chat-send-menu-queue']")
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
            next_tick().await;
            assert_eq!(calls.length(), 1, "explicit Queue remains available");
            let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_human_payload(&envelope, protocol::HumanInputAction::Send);
            let select: web_sys::HtmlSelectElement =
                query(&error_container, "#default-send-action")
                    .unwrap()
                    .dyn_into()
                    .unwrap();
            js_sys::eval(r#"window.__composer_set_item = Storage.prototype.setItem;
                Storage.prototype.setItem = function(key, value) {
                    if (key === "tyde-default-send-action") throw new Error("injected storage write failure");
                    return window.__composer_set_item.call(this, key, value);
                };"#).unwrap();
            select.set_value("queue");
            select
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            js_sys::eval("Storage.prototype.setItem = window.__composer_set_item; delete window.__composer_set_item;").unwrap();
            unresolved
                .composer_untracked()
                .text
                .set("failed save draft".into());
            next_tick().await;
            assert_eq!(
                select.value(),
                "",
                "failed save must retain the unresolved selection"
            );
            assert!(primary(&error_container).has_attribute("disabled"));
            dispatch_keydown(&textarea(&error_container), "Enter", false, false);
            next_tick().await;
            assert_eq!(
                calls.length(),
                1,
                "failed preference save must not enable default sending"
            );
            select.set_value("cancel_and_send");
            select
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            unresolved
                .composer_untracked()
                .text
                .set("corrected preference".into());
            next_tick().await;
            assert!(
                query(&error_container, "[role='alert']").is_none(),
                "choosing an action clears the restoration error"
            );
            assert!(!primary(&error_container).has_attribute("disabled"));
            primary(&error_container)
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
            next_tick().await;
            assert_eq!(
                calls.length(),
                2,
                "explicit correction re-enables default Cancel + send"
            );
            drop(error_handle);
            error_container.remove();
            storage.remove_item("tyde-default-send-action").unwrap();
        }

        let defaults = AppState::new();
        crate::components::settings_panel::restore_appearance(&defaults);
        configure(&defaults, false, true, "default redirect");
        let mount_defaults = defaults.clone();
        let defaults_container = make_container();
        let defaults_handle = mount_to(defaults_container.clone(), move || {
            provide_context(mount_defaults.clone());
            view! {
                <crate::components::settings_panel::ComposerSettings />
                <ChatInput />
            }
        });
        next_tick().await;
        assert_eq!(
            primary(&defaults_container).text_content().unwrap().trim(),
            "Cancel + send"
        );
        let default_select: web_sys::HtmlSelectElement =
            query(&defaults_container, "#default-send-action")
                .unwrap()
                .dyn_into()
                .unwrap();
        js_sys::eval(r#"window.__composer_set_item = Storage.prototype.setItem;
            Storage.prototype.setItem = function(key, value) {
                if (key === "tyde-default-send-action") throw new Error("injected storage write failure");
                return window.__composer_set_item.call(this, key, value);
            };"#).unwrap();
        default_select.set_value("queue");
        default_select
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();
        js_sys::eval("Storage.prototype.setItem = window.__composer_set_item; delete window.__composer_set_item;").unwrap();
        next_tick().await;
        assert_eq!(
            default_select.value(),
            "cancel_and_send",
            "failed save must display the action Enter will use"
        );
        assert!(
            storage
                .get_item("tyde-default-send-action")
                .unwrap()
                .is_none(),
            "failed save must not persist the attempted choice"
        );
        let calls = stub_send_recording();
        let field = textarea(&defaults_container);
        let shift = web_sys::KeyboardEventInit::new();
        shift.set_key("Enter");
        shift.set_shift_key(true);
        shift.set_bubbles(true);
        shift.set_cancelable(true);
        let shift =
            web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &shift).unwrap();
        field.dispatch_event(&shift).unwrap();
        assert!(
            !shift.default_prevented(),
            "Shift+Enter must retain the newline default"
        );
        let composing = web_sys::KeyboardEventInit::new();
        composing.set_key("Enter");
        composing.set_is_composing(true);
        composing.set_bubbles(true);
        composing.set_cancelable(true);
        let event =
            web_sys::KeyboardEvent::new_with_keyboard_event_init_dict("keydown", &composing)
                .unwrap();
        field.dispatch_event(&event).unwrap();
        assert!(
            !event.default_prevented(),
            "IME Enter must remain with the editor"
        );
        next_tick().await;
        assert_eq!(calls.length(), 0, "Shift+Enter and IME do not send");
        dispatch_keydown(&field, "Enter", false, false);
        next_tick().await;
        next_tick().await;
        assert_eq!(
            calls.length(),
            1,
            "default Enter interrupts and sends in one frame"
        );
        let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
        let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
        assert_eq!(
            assert_human_payload(&envelope, protocol::HumanInputAction::InterruptAndSend)["message"],
            "default redirect"
        );

        let select: web_sys::HtmlSelectElement = query(&defaults_container, "#default-send-action")
            .unwrap()
            .dyn_into()
            .unwrap();
        for value in ["cancel_and_send", "steer", "queue"] {
            select.set_value(value);
            select
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            next_tick().await;
            // A fresh client state follows the same startup restore path.
            let restored = AppState::new();
            crate::components::settings_panel::restore_appearance(&restored);
            configure(&restored, false, true, "saved choice");
            let restored_mount = restored.clone();
            let restored_container = make_container();
            let restored_handle = mount_to(restored_container.clone(), move || {
                provide_context(restored_mount.clone());
                view! { <ChatInput /> }
            });
            next_tick().await;
            assert_eq!(
                primary(&restored_container).text_content().unwrap().trim(),
                match value {
                    "cancel_and_send" => "Cancel + send",
                    "steer" => "Steer",
                    _ => "Queue",
                }
            );
            let calls = stub_send_recording();
            if value == "cancel_and_send" {
                primary(&restored_container)
                    .dyn_into::<HtmlElement>()
                    .unwrap()
                    .click();
            } else {
                dispatch_keydown(&textarea(&restored_container), "Enter", false, false);
            }
            next_tick().await;
            next_tick().await;
            let default_frames = 1;
            assert_eq!(calls.length(), default_frames);
            let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_human_payload(
                &envelope,
                match value {
                    "cancel_and_send" => protocol::HumanInputAction::InterruptAndSend,
                    "steer" => protocol::HumanInputAction::Steer,
                    _ => protocol::HumanInputAction::Send,
                },
            );
            restored
                .composer_untracked()
                .text
                .set("one message override".into());
            next_tick().await;
            open_menu(&restored_container).await;
            query(
                &restored_container,
                if value == "cancel_and_send" {
                    "[data-test='chat-send-menu-queue']"
                } else {
                    "[data-test='chat-send-menu-cancel-send']"
                },
            )
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
            next_tick().await;
            next_tick().await;
            let override_frames = 1;
            assert_eq!(calls.length(), default_frames + override_frames);
            let args: JsonValue =
                serde_json::from_str(&calls.get(default_frames).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_human_payload(
                &envelope,
                if value == "cancel_and_send" {
                    protocol::HumanInputAction::Send
                } else {
                    protocol::HumanInputAction::InterruptAndSend
                },
            );
            assert_eq!(
                storage
                    .get_item("tyde-default-send-action")
                    .unwrap()
                    .as_deref(),
                Some(value),
                "override must not change the preference"
            );
            restored
                .agent_turn_active
                .set(std::collections::HashMap::new());
            restored.composer_untracked().text.set("idle send".into());
            next_tick().await;
            assert_eq!(
                primary(&restored_container).text_content().unwrap().trim(),
                "Send"
            );
            dispatch_keydown(&textarea(&restored_container), "Enter", false, false);
            next_tick().await;
            next_tick().await;
            assert_eq!(
                calls.length(),
                default_frames + override_frames + 1,
                "idle Enter is ordinary send"
            );
            let args: JsonValue =
                serde_json::from_str(&calls.get(calls.length() - 1).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_human_payload(&envelope, protocol::HumanInputAction::Send);
            drop(restored_handle);
            restored_container.remove();
        }
        drop(defaults_handle);
        defaults_container.remove();
        match saved {
            Some(value) => storage
                .set_item("tyde-default-send-action", &value)
                .unwrap(),
            None => storage.remove_item("tyde-default-send-action").unwrap(),
        }

        let state = AppState::new();
        state
            .default_send_action
            .set(Some(DefaultSendAction::Queue));
        configure(&state, false, true, "use the other parser");
        let mount_state = state.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;
        let calls = stub_send_recording();

        open_menu(&container).await;
        query(&container, "[data-test='chat-send-menu-steer']")
            .expect("steer item must be present while thinking with a draft")
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        next_tick().await;

        assert_eq!(
            calls.length(),
            1,
            "Steer from the menu must send exactly one frame"
        );
        let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
        let envelope: JsonValue =
            serde_json::from_str(args["line"].as_str().expect("outgoing frame")).unwrap();
        assert_eq!(
            assert_human_payload(&envelope, protocol::HumanInputAction::Steer)["message"],
            "use the other parser"
        );
        assert_eq!(
            interrupt_frames(&calls),
            0,
            "Steer must not send a client-side Interrupt"
        );
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "Steer must clear the draft"
        );
        let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
        assert_eq!(
            field.value(),
            "",
            "the visible composer must be empty after Steer"
        );

        state
            .composer_untracked()
            .text
            .set("and keep the old tests".to_owned());
        next_tick().await;
        dispatch_keydown_modifiers(&textarea(&container), "Enter", true, false, false, true);
        next_tick().await;
        next_tick().await;

        assert_eq!(
            calls.length(),
            2,
            "Cmd+Alt+Enter while thinking must send exactly one more frame"
        );
        let args: JsonValue = serde_json::from_str(&calls.get(1).as_string().unwrap()).unwrap();
        let envelope: JsonValue =
            serde_json::from_str(args["line"].as_str().expect("outgoing frame")).unwrap();
        assert_eq!(
            assert_human_payload(&envelope, protocol::HumanInputAction::Steer)["message"],
            "and keep the old tests"
        );
        assert_eq!(
            interrupt_frames(&calls),
            0,
            "Cmd+Alt+Enter steer must not send a client-side Interrupt"
        );
        assert_eq!(
            state.composer_untracked().text.get_untracked(),
            "",
            "Cmd+Alt+Enter steer must clear the draft"
        );

        for (menu, ctrl) in [(true, false), (false, false), (false, true)] {
            let calls = stub_send_recording();
            state
                .composer_untracked()
                .text
                .set("stop and redirect".to_owned());
            next_tick().await;
            if menu {
                open_menu(&container).await;
                query(&container, "[data-test='chat-send-menu-cancel-send']")
                    .expect("Cancel + send must be offered")
                    .dyn_into::<HtmlElement>()
                    .unwrap()
                    .click();
            } else {
                dispatch_keydown_modifiers(
                    &textarea(&container),
                    "Enter",
                    !ctrl,
                    ctrl,
                    false,
                    false,
                );
            }
            next_tick().await;
            next_tick().await;
            assert_eq!(calls.length(), 1, "Cancel + send must be one atomic frame");
            let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_eq!(
                assert_human_payload(&envelope, protocol::HumanInputAction::InterruptAndSend)["message"],
                "stop and redirect"
            );
            let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
            assert_eq!(
                field.value(),
                "",
                "Cancel + send must clear the visible draft"
            );
            // A pending Stop must not swallow or block the next redirect.
            state.interrupt_pending.update(|pending| {
                pending.insert(AgentId(AGENT.to_owned()));
            });
            state
                .composer_untracked()
                .text
                .set("redirect during stop".to_owned());
            next_tick().await;
            open_menu(&container).await;
            assert!(
                !query(&container, "[data-test='chat-send-menu-cancel-send']")
                    .unwrap()
                    .has_attribute("disabled")
            );
            caret(&container).dyn_into::<HtmlElement>().unwrap().click();
            dispatch_keydown(&textarea(&container), "Enter", true, false);
            next_tick().await;
            next_tick().await;
            assert_eq!(calls.length(), 2, "Redirect during Stop must be delivered");
            let args: JsonValue = serde_json::from_str(&calls.get(1).as_string().unwrap()).unwrap();
            let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
            assert_eq!(
                assert_human_payload(&envelope, protocol::HumanInputAction::InterruptAndSend)["message"],
                "redirect during stop"
            );
            assert_eq!(interrupt_frames(&calls), 0);
            assert_eq!(field.value(), "");
            state.interrupt_pending.update(|pending| {
                pending.remove(&AgentId(AGENT.to_owned()));
            });
            if menu {
                // The server's verdict is the only report of a refused redirect:
                // acceptance is silent, refusal puts the draft back.
                let sent_id = |index: u32| {
                    let args: JsonValue =
                        serde_json::from_str(&calls.get(index).as_string().unwrap()).unwrap();
                    let envelope: JsonValue =
                        serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
                    serde_json::from_value::<protocol::HumanInputPayload>(
                        envelope["payload"].clone(),
                    )
                    .unwrap()
                    .id
                };
                let scope =
                    crate::notices::NoticeScope::Agent(HOST.to_owned(), AgentId(AGENT.to_owned()));
                crate::notices::clear_scope(&scope);
                let stream = StreamPath("/agent/agent-1/inst".to_owned());
                crate::dispatch::clear_stream_seq_for_tests(HOST, &stream);
                for (seq, index, status) in [
                    (0, 0, protocol::HumanInputStatus::Accepted { warning: None }),
                    (
                        1,
                        1,
                        protocol::HumanInputStatus::Refused {
                            reason: "redirect refused".to_owned(),
                        },
                    ),
                ] {
                    crate::dispatch::dispatch_envelope(
                        &state,
                        HOST,
                        protocol::Envelope::from_payload(
                            stream.clone(),
                            FrameKind::HumanInputStatus,
                            seq,
                            &protocol::HumanInputStatusPayload {
                                agent_id: AgentId(AGENT.to_owned()),
                                id: sent_id(index),
                                status,
                            },
                        )
                        .unwrap(),
                    );
                    next_tick().await;
                    let refused = seq == 1;
                    assert_eq!(crate::notices::has_notice(&scope), refused);
                    assert_eq!(
                        field.value(),
                        if refused { "redirect during stop" } else { "" },
                        "a refused redirect returns its draft to the composer"
                    );
                }
                crate::notices::clear_scope(&scope);
                state.composer_untracked().text.set(String::new());
                next_tick().await;
            }
        }

        let calls = stub_send_recording();
        state
            .composer_untracked()
            .text
            .set("steer with control".to_owned());
        next_tick().await;
        dispatch_keydown_modifiers(&textarea(&container), "Enter", false, true, false, true);
        next_tick().await;
        next_tick().await;
        assert_eq!(calls.length(), 1);
        let args: JsonValue = serde_json::from_str(&calls.get(0).as_string().unwrap()).unwrap();
        let envelope: JsonValue = serde_json::from_str(args["line"].as_str().unwrap()).unwrap();
        assert_eq!(
            assert_human_payload(&envelope, protocol::HumanInputAction::Steer)["message"],
            "steer with control"
        );

        for (failure_kind, alt, expected_calls) in
            [("interrupt_and_send", false, 1), ("steer", true, 1)]
        {
            let calls = stub_send_recording();
            js_sys::eval(&format!(r#"
                (function() {{
                const recordingInvoke = window.__TAURI__.core.invoke;
                window.__TAURI__.core.invoke = function(cmd, args) {{
                    const result = recordingInvoke(cmd, args);
                    if (cmd === 'send_host_line') {{
                        const frame = JSON.parse(args.line);
                        if (frame.kind === '{failure_kind}' ||
                            (frame.kind === 'human_input' && frame.payload.action === '{failure_kind}')) {{
                            return new Promise((_, reject) => {{
                                window.__reject_composer_send = () => reject('test transport failure');
                            }});
                        }}
                    }}
                    return result;
                }};
                }})();
            "#)).unwrap();
            state
                .composer_untracked()
                .text
                .set("preserve failed draft".to_owned());
            next_tick().await;
            dispatch_keydown_modifiers(&textarea(&container), "Enter", true, false, false, alt);
            next_tick().await;
            state.unconfirm_composer_submissions(HOST);
            js_sys::eval("window.__reject_composer_send(); delete window.__reject_composer_send;")
                .unwrap();
            next_tick().await;
            assert_eq!(
                calls.length(),
                expected_calls,
                "Stop sending after a transport failure"
            );
            let field: web_sys::HtmlTextAreaElement = textarea(&container).dyn_into().unwrap();
            assert_eq!(field.value(), "preserve failed draft");
            if failure_kind == "interrupt_and_send" {
                open_menu(&container).await;
                assert!(
                    !query(&container, "[data-test='chat-send-menu-cancel-send']")
                        .unwrap()
                        .has_attribute("disabled"),
                    "Failed interrupt must permit retry"
                );
                caret(&container).dyn_into::<HtmlElement>().unwrap().click();
            }
            state.interrupt_pending.update(|pending| {
                pending.remove(&AgentId(AGENT.to_owned()));
            });
        }

        // A disconnect before the verdict leaves delivery unknown: say so, and
        // keep the draft cleared rather than inviting a duplicate.
        let calls = stub_send_recording();
        let scope = crate::notices::NoticeScope::Agent(HOST.to_owned(), AgentId(AGENT.to_owned()));
        crate::notices::clear_scope(&scope);
        state
            .composer_untracked()
            .text
            .set("redirect before disconnect".to_owned());
        next_tick().await;
        dispatch_keydown(&textarea(&container), "Enter", true, false);
        next_tick().await;
        next_tick().await;
        assert_eq!(calls.length(), 1);
        assert!(!crate::notices::has_notice(&scope));
        state.clear_host_runtime(HOST);
        next_tick().await;
        assert!(
            crate::notices::has_notice(&scope),
            "an unconfirmed redirect must be reported"
        );
        assert_eq!(state.composer_untracked().text.get_untracked(), "");
        crate::notices::clear_scope(&scope);

        stub_send_host_line();
        container.remove();
    }

    /// The three send actions render distinct keyboard-shortcut hints,
    /// while Cancel renders none.
    #[wasm_bindgen_test]
    async fn menu_items_render_shortcut_hints() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state
                .default_send_action
                .set(Some(DefaultSendAction::Queue));
            // thinking + session + input → Cancel + send, Steer, Fork + send, Cancel.
            configure(&state, true, true, "redirect");
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        open_menu(&container).await;

        let cancel_send = query(&container, "[data-test='chat-send-menu-cancel-send']")
            .expect("Cancel + send item must be present");
        assert!(
            cancel_send
                .text_content()
                .unwrap_or_default()
                .contains("⌘↵")
        );

        let steer = query(&container, "[data-test='chat-send-menu-steer']")
            .expect("steer item must be present");
        assert!(
            steer.text_content().unwrap_or_default().contains("⌘⌥↵"),
            "Steer item must show the ⌘⌥↵ shortcut hint"
        );

        let fork = query(&container, "[data-test='chat-send-menu-ask-aside']")
            .expect("fork item must be present");
        assert!(
            fork.text_content().unwrap_or_default().contains("⌘⇧↵"),
            "Fork + send item must show the ⌘⇧↵ shortcut hint"
        );

        let cancel = query(&container, "[data-test='chat-send-menu-cancel']")
            .expect("cancel item must be present");
        assert!(
            !cancel.text_content().unwrap_or_default().contains('⌘'),
            "Cancel item must not show a shortcut hint"
        );
    }

    const PROD_STYLES: &str = include_str!("../../styles.css");

    /// Production stylesheet plus a fixed-size container, so the geometry the
    /// voice-placement test reads is the geometry the user sees.
    fn make_styled_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        if document
            .get_element_by_id("test-prod-styles-chat-input")
            .is_none()
        {
            let style = document.create_element("style").unwrap();
            style.set_id("test-prod-styles-chat-input");
            style.set_text_content(Some(PROD_STYLES));
            document.head().unwrap().append_child(&style).unwrap();
        }
        let container = document.create_element("div").unwrap();
        container
            .set_attribute(
                "style",
                "position: absolute; top: 0; left: 0; width: 800px; height: 400px;",
            )
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    fn open_voice_gate(state: &AppState) {
        state.host_settings_by_host.update(|settings| {
            let mut host = settings_model::HostSettings::default();
            host.voice.enabled = true;
            settings.insert(HOST.to_owned(), host);
        });
        state.voice_capabilities_by_host.update(|capabilities| {
            capabilities.insert(
                HOST.to_owned(),
                protocol::VoiceCapabilitiesPayload::for_connection(true, false, true),
            );
        });
    }

    /// The voice control is a composer button, not something painted over the
    /// text field.
    ///
    /// It used to be a viewport-fixed pill (`position: fixed; left: 50%;
    /// bottom: 24px`) mounted at the app root, which is exactly where the
    /// composer sits — so it rendered on top of the textarea and read as a
    /// button floating in the middle of the text input. This pins the fix in
    /// the terms the bug appeared in: the button occupies its own horizontal
    /// space in the button row, between the text field and Send, and no part of
    /// it overlaps the text field.
    #[wasm_bindgen_test]
    async fn voice_button_sits_between_the_text_field_and_send() {
        let container = make_styled_container();
        let state = AppState::new();
        configure(&state, false, false, "");
        open_voice_gate(&state);
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount.clone());
            view! { <ChatInput /> }
        });
        next_tick().await;

        let voice: HtmlElement = query(&container, "[data-test='chat-voice-start']")
            .expect("voice-capable chat must offer the voice button in its composer")
            .dyn_into()
            .unwrap();
        let textarea: HtmlElement = query(&container, ".chat-textarea")
            .expect("composer textarea")
            .dyn_into()
            .unwrap();
        let send: HtmlElement = primary(&container).dyn_into().unwrap();

        let voice_rect = voice.get_bounding_client_rect();
        let text_rect = textarea.get_bounding_client_rect();
        let send_rect = send.get_bounding_client_rect();

        assert!(
            voice_rect.width() > 0.0 && voice_rect.height() > 0.0,
            "voice button must be laid out, got {:?}x{:?}",
            voice_rect.width(),
            voice_rect.height()
        );
        assert!(
            voice_rect.left() >= text_rect.right(),
            "voice button must begin after the text field ends — it must never \
             overlap the input: voice.left={} textarea.right={}",
            voice_rect.left(),
            text_rect.right()
        );
        assert!(
            voice_rect.right() <= send_rect.left(),
            "voice button must sit before Send: voice.right={} send.left={}",
            voice_rect.right(),
            send_rect.left()
        );
        assert!(
            voice_rect.bottom() <= text_rect.bottom() + 1.0
                && voice_rect.top() >= text_rect.top() - 1.0,
            "voice button must share the composer row's baseline band: voice \
             {}..{} textarea {}..{}",
            voice_rect.top(),
            voice_rect.bottom(),
            text_rect.top(),
            text_rect.bottom()
        );

        container.remove();
    }
}
