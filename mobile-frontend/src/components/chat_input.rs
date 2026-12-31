use base64::Engine;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::bridge::Accepted;
use crate::send::SendFrameError;
use crate::state::{
    AgentRef, AppState, ImageCompressionState, LocalHostId, PendingImage, PendingSubmission,
    PendingSubmissionState, SubmissionTarget,
};

const QUEUED_EDIT_MIN_HEIGHT_PX: i32 = 39;
const QUEUED_EDIT_MAX_HEIGHT_PX: i32 = 240;

/// Visible recovery copy shown once the composer target has died. Kept
/// character-identical to the desktop composer
/// (`frontend/src/components/chat_input.rs`) so the two clients name the same
/// three routes in the same words — a user who learns the phrasing on one
/// should recognise it on the other.
const TERMINATED_COMPOSER_HINT: &str =
    "Agent stopped — use Fork + send, Resume in Sessions, or New Chat";
/// Sentence-form variant of [`TERMINATED_COMPOSER_HINT`] for `aria-label`,
/// where the text is read aloud rather than skimmed.
const TERMINATED_COMPOSER_LABEL: &str =
    "Agent stopped. Use Fork + send, Resume in Sessions, or New Chat.";

/// Visually hidden, still announced. Inline because this is an accessibility
/// invariant of the composer, not a theming choice.
const VISUALLY_HIDDEN: &str = "position:absolute;width:1px;height:1px;padding:0;margin:-1px;\
     overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0;";

/// What the composer announces when a submission is admitted.
///
/// Sighted users see the composer empty itself. A screen-reader user would
/// otherwise just find their text gone, so the move is announced politely.
///
/// It says **queued**, not sent: admission means the frame entered this
/// connection's outbound queue, and the client has no basis for claiming the
/// host received it. A `polite` status, never an alert — the happy path must not
/// interrupt, and it leaves no artifact to dismiss.
const QUEUED_ANNOUNCEMENT: &str = "Message queued to send.";

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueuedRowRef {
    agent_ref: AgentRef,
    id: protocol::QueuedMessageId,
}

#[derive(Clone, Debug, PartialEq)]
struct QueuedEditSubmission {
    request_id: String,
    message: String,
    images: Vec<protocol::ImageData>,
    baseline_message: String,
    baseline_images: Vec<protocol::ImageData>,
}

#[derive(Clone, Debug, PartialEq)]
struct QueuedEditDraft {
    owner: AgentRef,
    id: protocol::QueuedMessageId,
    original_message: String,
    message: String,
    images: Vec<protocol::ImageData>,
    saving: bool,
    admitted: bool,
    submitted: Option<QueuedEditSubmission>,
    missing: bool,
    error: Option<String>,
}

fn queued_entry_is_user_editable(origin: Option<&protocol::MessageOrigin>) -> bool {
    !matches!(
        origin,
        Some(protocol::MessageOrigin::Supervisor | protocol::MessageOrigin::LaneKeepWorking)
    )
}

fn close_queued_edit(
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedRowRef>>,
) {
    if let Some(draft) = queued_edit.get_untracked() {
        let target = QueuedRowRef {
            agent_ref: draft.owner,
            id: draft.id,
        };
        queued_edit.set(None);
        focus_return.set(Some(target));
    }
}

fn schedule_queued_edit_focus(
    focus_return: RwSignal<Option<QueuedRowRef>>,
    target: QueuedRowRef,
    edit_button_ref: NodeRef<leptos::html::Button>,
) {
    let callback_target = target.clone();
    let callback = Closure::once_into_js(move || {
        if focus_return.get_untracked().as_ref() != Some(&callback_target) {
            return;
        }
        let Some(button) = edit_button_ref.get_untracked() else {
            log::warn!("queued edit focus target disappeared before restoration");
            return;
        };
        if button.focus().is_err() {
            log::warn!("queued edit focus restoration was rejected by the webview");
            return;
        }
        let restored = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| active.is_same_node(Some(&button)));
        if restored {
            focus_return.set(None);
        } else {
            log::warn!("queued edit focus restoration did not change the active element");
        }
    });
    let Some(window) = web_sys::window() else {
        log::warn!("queued edit focus restoration has no window");
        return;
    };
    if window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
        .is_err()
    {
        log::warn!("queued edit focus restoration could not schedule a task");
    }
}

fn schedule_queued_editor_focus(
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    target: QueuedRowRef,
    editor_ref: NodeRef<leptos::html::Textarea>,
) {
    let callback = Closure::once_into_js(move || {
        let still_editing = queued_edit.with_untracked(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| draft.owner == target.agent_ref && draft.id == target.id)
        });
        if !still_editing {
            return;
        }
        let Some(textarea) = editor_ref.get_untracked() else {
            log::warn!("queued editor focus target disappeared before autofocus");
            return;
        };
        resize_queued_editor(&textarea);
        if textarea.focus().is_err() {
            log::warn!("queued editor autofocus was rejected by the webview");
            return;
        }
        let focused = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.active_element())
            .is_some_and(|active| active.is_same_node(Some(&textarea)));
        if !focused {
            log::warn!("queued editor autofocus did not change the active element");
        }
    });
    let Some(window) = web_sys::window() else {
        log::warn!("queued editor autofocus has no window");
        return;
    };
    if window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
        .is_err()
    {
        log::warn!("queued editor autofocus could not schedule a task");
    }
}

fn copy_queued_draft(text: String, status: RwSignal<&'static str>) {
    spawn_local(async move {
        let copied = if let Some(window) = web_sys::window() {
            JsFuture::from(window.navigator().clipboard().write_text(&text))
                .await
                .is_ok()
        } else {
            false
        };
        status.set(if copied { "Copied" } else { "Copy failed" });
    });
}

/// One outbound user submission as the composer sees it: where it is going, and
/// what the user put in it.
///
/// Bundled rather than passed as loose parameters — the destination, the text,
/// and the attachments travel together or they are not a submission, and
/// splitting them into a seven-argument call is what invites a caller to pass
/// the host of one message with the text of another.
struct OutboundSubmission {
    human_input_id: protocol::HumanInputId,
    origin: crate::state::SubmissionOriginId,
    draft: crate::recovery::CapturedDraft,
    action: protocol::HumanInputAction,
    local_host_id: LocalHostId,
    target: SubmissionTarget,
    text: String,
    images: Vec<protocol::ImageData>,
}

impl OutboundSubmission {
    fn new(
        state: &AppState,
        action: protocol::HumanInputAction,
        local_host_id: LocalHostId,
        target: SubmissionTarget,
        text: String,
        images: Vec<protocol::ImageData>,
    ) -> Self {
        Self {
            human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
            origin: state.mint_submission_origin(),
            draft: crate::recovery::CapturedDraft::capture(state, target.clone()),
            action,
            local_host_id,
            target,
            text,
            images,
        }
    }

    fn custody(&self) -> crate::recovery::InputCustody {
        crate::recovery::InputCustody {
            id: self.human_input_id.clone(),
            origin: Some(self.origin),
            draft: Some(self.draft.clone()),
        }
    }
}

/// The composer's own handles: its text and photos, the live region that
/// announces a move, and the in-flight latch.
///
/// `Copy`, so it can be handed to a `spawn_local` future without cloning
/// ceremony at every call site.
#[derive(Clone, Copy)]
struct Composer {
    textarea: NodeRef<leptos::html::Textarea>,
    images: RwSignal<Vec<PendingImage>>,
    compress_images: RwSignal<bool>,
    edit_id: RwSignal<uuid::Uuid>,
    attachment_error: RwSignal<Option<String>>,
    announcement: RwSignal<String>,
    /// Set while a submission is unsettled.
    ///
    /// This is a real guard, not a side effect. Before the fix, the composer was
    /// cleared *before* the send was awaited, so a second tap read an empty box
    /// and fell out of `if text.is_empty()`. Preserving the user's text across
    /// the in-flight window — the whole point — removed that accident. Nothing
    /// then stopped a double-tap from emitting two `SpawnAgent` frames, which is
    /// two agents, two backend sessions, and two paid turns.
    ///
    /// It does not rely on the send resolving in the same microtask. It holds
    /// even when the send genuinely yields.
    submitting: RwSignal<bool>,
}

impl Composer {
    fn new(state: &AppState) -> Self {
        Self {
            textarea: NodeRef::new(),
            images: state.chat_images,
            compress_images: state.chat_compress_images,
            edit_id: state.chat_edit_id,
            attachment_error: RwSignal::new(None),
            announcement: RwSignal::new(String::new()),
            submitting: RwSignal::new(false),
        }
    }

    fn is_busy(&self) -> bool {
        self.submitting.get_untracked()
    }

    fn begin(&self) {
        self.submitting.set(true);
    }

    fn finish(&self) {
        self.submitting.set(false);
    }

    /// Empty the composer. Called only from [`settle_submission`], and only once
    /// the complete submission has a holder.
    fn clear(&self, state: &AppState) {
        let destination = state
            .native_chat_destination
            .get_untracked()
            .filter(|target| {
                target.source_draft.is_some()
                    && target.draft_id == state.chat_draft_id.get_untracked()
                    && target.source_agent == state.active_agent.get_untracked()
            });
        state.set_chat_input(String::new());
        if let Some(mut destination) = destination {
            destination.source_draft = None;
            destination.source_edit_id = state.chat_edit_id.get_untracked();
            state.native_chat_destination.set(Some(destination));
        }
        self.images.set(Vec::new());
        self.compress_images.set(true);
        self.attachment_error.set(None);
        if let Some(textarea) = self.textarea.get_untracked() {
            textarea.set_value("");
            resize_chat_input(&textarea);
        }
    }

    fn image_payload(&self) -> Result<Vec<protocol::ImageData>, String> {
        let compress = self.compress_images.get_untracked();
        self.images.with_untracked(|images| {
            images
                .iter()
                .map(|image| image.wire_payload(compress))
                .collect()
        })
    }

    fn validate_payload_size(
        &self,
        text: &str,
        images: &[protocol::ImageData],
    ) -> Result<(), String> {
        if images.is_empty() {
            return Ok(());
        }
        let estimated_bytes = text.len()
            + images
                .iter()
                .map(|image| image.media_type.len() + image.data.len() + 64)
                .sum::<usize>()
            + 1024;
        if estimated_bytes <= protocol::framing::MAX_LOGICAL_HEADER {
            return Ok(());
        }
        if !self.compress_images.get_untracked() {
            Err("Attached images exceed the 16 MiB message limit. Enable Compress images or remove an attachment.".to_owned())
        } else {
            Err("Attached images exceed the 16 MiB message limit. Remove an attachment before sending.".to_owned())
        }
    }
}

fn selected_backend_kind(state: &AppState) -> Option<protocol::BackendKind> {
    if let Some(active) = state.active_agent.get_untracked()
        && let Some(kind) = state.agents.with_untracked(|agents| {
            agents
                .iter()
                .find(|agent| {
                    agent.local_host_id == active.local_host_id && agent.agent_id == active.agent_id
                })
                .map(|agent| agent.backend_kind)
        })
    {
        return Some(kind);
    }

    state
        .draft_backend_override
        .get()
        .or_else(|| {
            state
                .draft_default_profile()
                .map(|entry| entry.backend_kind())
        })
        .or_else(|| {
            state
                .active_host_settings_untracked()
                .and_then(|settings| settings.default_backend)
        })
        .or_else(|| {
            state
                .active_host_settings_untracked()
                .and_then(|settings| settings.enabled_backends.first().copied())
        })
}

const IMAGE_COMPRESS_MAX_DIMENSION: u32 = 2048;
const IMAGE_COMPRESS_MIN_RAW_BYTES: usize = 256 * 1024;
const IMAGE_COMPRESS_JPEG_QUALITY: f64 = 0.85;

fn is_compressible_image_media_type(media_type: &str) -> bool {
    !matches!(media_type, "image/gif" | "image/svg+xml")
}

fn scaled_image_dimensions(width: u32, height: u32, max_dimension: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_dimension {
        return (width, height);
    }
    let scale = f64::from(max_dimension) / f64::from(longest);
    let target_w = ((f64::from(width) * scale).round() as u32).max(1);
    let target_h = ((f64::from(height) * scale).round() as u32).max(1);
    (target_w, target_h)
}

async fn load_image_from_blob(blob: &web_sys::Blob) -> Result<web_sys::HtmlImageElement, String> {
    let url = web_sys::Url::create_object_url_with_blob(blob)
        .map_err(|_| "Failed to create object URL for image".to_owned())?;
    let image = web_sys::HtmlImageElement::new()
        .map_err(|_| "Failed to allocate image decoder".to_owned())?;
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let tx = std::rc::Rc::new(std::cell::RefCell::new(Some(tx)));
    let ok_tx = tx.clone();
    let on_load = Closure::<dyn FnMut()>::new(move || {
        if let Some(sender) = ok_tx.borrow_mut().take() {
            let _ = sender.send(Ok(()));
        }
    });
    let err_tx = tx;
    let on_error = Closure::<dyn FnMut()>::new(move || {
        if let Some(sender) = err_tx.borrow_mut().take() {
            let _ = sender.send(Err("Image could not be decoded".to_owned()));
        }
    });
    image.set_onload(Some(on_load.as_ref().unchecked_ref()));
    image.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    image.set_src(&url);
    let result = rx
        .await
        .map_err(|_| "Image decoding was interrupted".to_owned())?;
    image.set_onload(None);
    image.set_onerror(None);
    let _ = web_sys::Url::revoke_object_url(&url);
    drop(on_load);
    drop(on_error);
    result?;
    Ok(image)
}

async fn compress_image_blob(
    name: &str,
    blob: &web_sys::Blob,
    media_type: &str,
    raw_bytes_len: usize,
    original_base64_len: usize,
) -> Result<Option<protocol::ImageData>, String> {
    if !is_compressible_image_media_type(media_type) {
        return Ok(None);
    }
    let image = load_image_from_blob(blob)
        .await
        .map_err(|error| format!("Failed to compress {name}: {error}"))?;
    let width = image.natural_width();
    let height = image.natural_height();
    if width == 0 || height == 0 {
        return Err(format!(
            "Failed to compress {name}: image has zero dimensions"
        ));
    }
    if width <= IMAGE_COMPRESS_MAX_DIMENSION
        && height <= IMAGE_COMPRESS_MAX_DIMENSION
        && raw_bytes_len <= IMAGE_COMPRESS_MIN_RAW_BYTES
    {
        return Ok(None);
    }
    let (target_w, target_h) = scaled_image_dimensions(width, height, IMAGE_COMPRESS_MAX_DIMENSION);
    let document = web_sys::window()
        .and_then(|window| window.document())
        .ok_or_else(|| format!("Failed to compress {name}: document unavailable"))?;
    let canvas: web_sys::HtmlCanvasElement = document
        .create_element("canvas")
        .map_err(|_| format!("Failed to compress {name}: could not create canvas"))?
        .dyn_into()
        .map_err(|_| format!("Failed to compress {name}: unexpected canvas element type"))?;
    canvas.set_width(target_w);
    canvas.set_height(target_h);
    let ctx: web_sys::CanvasRenderingContext2d = canvas
        .get_context("2d")
        .map_err(|_| format!("Failed to compress {name}: could not open 2D canvas context"))?
        .ok_or_else(|| format!("Failed to compress {name}: 2D canvas context unavailable"))?
        .dyn_into()
        .map_err(|_| format!("Failed to compress {name}: unexpected 2D context type"))?;
    ctx.draw_image_with_html_image_element_and_dw_and_dh(
        &image,
        0.0,
        0.0,
        f64::from(target_w),
        f64::from(target_h),
    )
    .map_err(|_| format!("Failed to compress {name}: canvas draw failed"))?;
    let has_alpha = if matches!(media_type, "image/jpeg" | "image/jpg") {
        false
    } else {
        let pixels = ctx
            .get_image_data(0.0, 0.0, f64::from(target_w), f64::from(target_h))
            .map_err(|_| format!("Failed to compress {name}: could not inspect image alpha"))?;
        pixels
            .data()
            .0
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[3] < 255)
    };
    let data_url = if has_alpha {
        canvas
            .to_data_url_with_type("image/png")
            .map_err(|_| format!("Failed to compress {name}: PNG encoding failed"))?
    } else {
        canvas
            .to_data_url_with_type_and_encoder_options(
                "image/jpeg",
                &wasm_bindgen::JsValue::from_f64(IMAGE_COMPRESS_JPEG_QUALITY),
            )
            .map_err(|_| format!("Failed to compress {name}: JPEG encoding failed"))?
    };
    let (header, encoded) = data_url
        .split_once(";base64,")
        .ok_or_else(|| format!("Failed to compress {name}: invalid encoded data URL"))?;
    let encoded_media_type = header
        .strip_prefix("data:")
        .ok_or_else(|| format!("Failed to compress {name}: missing data URL media type"))?;
    if encoded.len() >= original_base64_len {
        return Ok(None);
    }
    Ok(Some(protocol::ImageData {
        media_type: encoded_media_type.to_owned(),
        data: encoded.to_owned(),
    }))
}

async fn read_image_file(file: web_sys::File) -> Result<PendingImage, String> {
    let name = file.name();
    let media_type = file.type_();
    if !media_type.starts_with("image/") {
        return Err(format!("{name} is not an image file"));
    }

    let buffer = JsFuture::from(file.array_buffer()).await.map_err(|error| {
        error
            .as_string()
            .unwrap_or_else(|| format!("Failed to read {name}"))
    })?;
    let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let compression =
        match compress_image_blob(&name, file.as_ref(), &media_type, bytes.len(), data.len()).await
        {
            Ok(Some(compressed)) => ImageCompressionState::Compressed(compressed),
            Ok(None) => ImageCompressionState::NotApplicable,
            Err(error) => ImageCompressionState::Failed { error },
        };
    Ok(PendingImage {
        name,
        media_type,
        data,
        compression,
    })
}

fn queued_message_preview(entry: &protocol::QueuedMessageEntry) -> String {
    let mut preview = entry.message.trim().to_string();
    if preview.is_empty() {
        preview = match entry.images.len() {
            0 => "Queued message".to_owned(),
            1 => "Image attachment".to_owned(),
            count => format!("{count} image attachments"),
        };
    } else if !entry.images.is_empty() {
        let suffix = if entry.images.len() == 1 {
            "image"
        } else {
            "images"
        };
        preview.push_str(&format!(" (+{} {suffix})", entry.images.len()));
    }

    let chars: Vec<char> = preview.chars().collect();
    if chars.len() > 80 {
        chars[..80].iter().collect::<String>() + "…"
    } else {
        preview
    }
}

/// The instance stream of the active agent, **only while it can still be
/// addressed**.
///
/// After `AgentError { fatal: true }` the stream is dead and no frame sent to
/// it will ever be answered. This is the single capability choke point for the
/// composer's Send, Steer, and Interrupt: returning `None` here rejects a stale
/// click or keyboard shortcut that a reactive `disabled` attribute had not yet
/// caught up with. Rendering is guarded separately; a disabled control is not a
/// transport guard.
fn active_agent_stream(
    state: &AppState,
    active: &crate::state::ActiveAgentRef,
) -> Option<protocol::StreamPath> {
    state.agents.with_untracked(|agents| {
        agents
            .iter()
            .find(|a| a.local_host_id == active.local_host_id && a.agent_id == active.agent_id)
            .filter(|a| a.fatal_error.is_none())
            .map(|a| a.instance_stream.clone())
    })
}

/// True when the exact `AgentRef` is terminated by a fatal error. Host-scoped,
/// so a same-named agent on another host is never implicated.
pub(crate) fn agent_ref_is_fatal(state: &AppState, agent_ref: &AgentRef) -> bool {
    state.agents.with_untracked(|agents| {
        agents.iter().any(|agent| {
            agent.local_host_id == agent_ref.local_host_id
                && agent.agent_id == agent_ref.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

/// True when the exact active agent is terminated by a fatal error.
fn active_agent_is_terminated_tracked(state: &AppState) -> bool {
    let Some(active) = state.active_agent.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.local_host_id == active.local_host_id
                && agent.agent_id == active.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

/// Untracked twin of [`active_agent_is_terminated_tracked`] for action guards,
/// which must not subscribe the caller to the agent list.
fn active_agent_is_terminated(state: &AppState) -> bool {
    let Some(active) = state.active_agent.get_untracked() else {
        return false;
    };
    state.agents.with_untracked(|agents| {
        agents.iter().any(|agent| {
            agent.local_host_id == active.local_host_id
                && agent.agent_id == active.agent_id
                && agent.fatal_error.is_some()
        })
    })
}

fn active_agent_is_running_tracked(state: &AppState) -> bool {
    let Some(active) = state.active_agent.get() else {
        return false;
    };
    // Fatal wins before `agent_turn_active` is consulted. The reducer normally
    // clears the turn, but a stale or late-arriving turn flag must never render
    // Cancel/Queue on an agent that cannot receive either.
    if active_agent_is_terminated_tracked(state) {
        return false;
    }
    let agent_ref = active.as_agent_ref();
    if state
        .agent_turn_active
        .with(|turns| turns.get(&agent_ref).copied().unwrap_or(false))
    {
        return true;
    }
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.local_host_id == active.local_host_id
                && agent.agent_id == active.agent_id
                && !agent.started
                && agent.fatal_error.is_none()
        })
    })
}

/// True when the server reports the active agent as parked on the user's
/// answer. Not a running turn, but still cancellable: cancelling withdraws the
/// pending request.
fn active_agent_is_awaiting_user_tracked(state: &AppState) -> bool {
    let Some(active) = state.active_agent.get() else {
        return false;
    };
    if active_agent_is_terminated_tracked(state) {
        return false;
    }
    let agent_ref = active.as_agent_ref();
    state
        .agent_awaiting_user
        .with(|awaiting| awaiting.contains(&agent_ref))
}

/// A pending question already shows its own form, in the transcript or above the
/// composer, and so does a permission request. Only other waits (plan approvals)
/// need the composer's notice.
fn active_agent_has_pending_form_tracked(state: &AppState) -> bool {
    state.active_agent.get().is_some_and(|active| {
        let owner = active.as_agent_ref();
        state
            .pending_permission_requests
            .with(|requests| requests.contains_key(&owner))
            || state.pending_user_questions.with(|questions| {
                questions
                    .get(&owner)
                    .is_some_and(|requests| !requests.is_empty())
            })
    })
}

/// True when the active agent has reported a backend session id, which is
/// required to fork via "Fork + send".
fn active_agent_has_session_id_tracked(state: &AppState) -> bool {
    let Some(active) = state.active_agent.get() else {
        return false;
    };
    state.agents.with(|agents| {
        agents.iter().any(|agent| {
            agent.local_host_id == active.local_host_id
                && agent.agent_id == active.agent_id
                && agent.session_id.is_some()
        })
    })
}

fn save_queued_edit(
    state: &AppState,
    row: &QueuedRowRef,
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedRowRef>>,
) {
    let Some(draft) = queued_edit.get_untracked() else {
        return;
    };
    if draft.id != row.id || draft.owner != row.agent_ref || draft.saving || draft.missing {
        return;
    }
    if draft.message.trim().is_empty() && draft.images.is_empty() {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error =
                    Some("Add text or keep at least one image before saving.".to_owned());
            }
        });
        return;
    }
    if draft.message == draft.original_message {
        close_queued_edit(queued_edit, focus_return);
        return;
    }

    let current_entry = state.agent_message_queue.with_untracked(|queues| {
        queues
            .get(&row.agent_ref)
            .and_then(|entries| entries.iter().find(|entry| entry.id == row.id))
            .cloned()
    });
    let Some(current_entry) = current_entry else {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.missing = true;
                current.error = None;
            }
        });
        return;
    };
    if !queued_entry_is_user_editable(current_entry.origin.as_ref()) {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.error = Some("This queued message can no longer be edited.".to_owned());
            }
        });
        return;
    }
    if agent_ref_is_fatal(state, &row.agent_ref) {
        queued_edit.update(|current| {
            if let Some(current) = current {
                current.missing = true;
                current.error = None;
            }
        });
        return;
    }

    let request_id = uuid::Uuid::new_v4().to_string();
    queued_edit.update(|current| {
        if let Some(current) = current {
            current.saving = true;
            current.admitted = false;
            current.submitted = Some(QueuedEditSubmission {
                request_id: request_id.clone(),
                message: draft.message.clone(),
                images: draft.images.clone(),
                baseline_message: current_entry.message.clone(),
                baseline_images: current_entry.images.clone(),
            });
            current.error = None;
        }
    });
    let state = state.clone();
    let agent_ref = row.agent_ref.clone();
    let payload = protocol::EditQueuedMessagePayload {
        request_id: Some(request_id.clone()),
        id: draft.id,
        message: draft.message,
        images: draft.images,
    };
    spawn_local(async move {
        match crate::actions::edit_queued_message(&state, &agent_ref, payload.clone()).await {
            Ok(()) => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == agent_ref
                    && current.id == payload.id
                    && current
                        .submitted
                        .as_ref()
                        .is_some_and(|save| save.request_id == request_id)
                {
                    current.admitted = true;
                }
            }),
            Err(error) => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == agent_ref
                    && current.id == payload.id
                    && current
                        .submitted
                        .as_ref()
                        .is_some_and(|save| save.request_id == request_id)
                {
                    current.saving = false;
                    current.admitted = false;
                    current.submitted = None;
                    current.error = Some(format!("Could not save this edit: {error}"));
                }
            }),
        }
    });
}

#[component]
fn QueuedMessageControlRow(
    row: QueuedRowRef,
    queued_edit: RwSignal<Option<QueuedEditDraft>>,
    focus_return: RwSignal<Option<QueuedRowRef>>,
) -> impl IntoView {
    let state = use_context::<AppState>().unwrap();

    let preview_agent = row.agent_ref.clone();
    let preview_id = row.id.clone();
    let preview_state = state.clone();
    let editor_ref: NodeRef<leptos::html::Textarea> = NodeRef::new();
    let edit_button_ref: NodeRef<leptos::html::Button> = NodeRef::new();
    let editor_focus_requested = RwSignal::new(false);
    let preview = move || {
        preview_state.agent_message_queue.with(|queues| {
            queues
                .get(&preview_agent)
                .and_then(|entries| entries.iter().find(|entry| entry.id == preview_id))
                .map(queued_message_preview)
                .unwrap_or_default()
        })
    };

    let editable_agent = row.agent_ref.clone();
    let editable_id = row.id.clone();
    let editable_state = state.clone();
    let editable = Signal::derive(move || {
        editable_state.agent_message_queue.with(|queues| {
            queues
                .get(&editable_agent)
                .and_then(|entries| entries.iter().find(|entry| entry.id == editable_id))
                .is_some_and(|entry| queued_entry_is_user_editable(entry.origin.as_ref()))
        })
    });

    let editing_agent = row.agent_ref.clone();
    let editing_id = row.id.clone();
    let is_editing = Signal::derive(move || {
        queued_edit.with(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| draft.owner == editing_agent && draft.id == editing_id)
        })
    });

    let edit_agent = row.agent_ref.clone();
    let edit_id = row.id.clone();
    let edit_state = state.clone();
    let on_edit = move |_| {
        if queued_edit.get_untracked().is_some() {
            return;
        }
        let entry = edit_state.agent_message_queue.with_untracked(|queues| {
            queues
                .get(&edit_agent)
                .and_then(|entries| entries.iter().find(|entry| entry.id == edit_id))
                .cloned()
        });
        let Some(entry) = entry else {
            return;
        };
        if !queued_entry_is_user_editable(entry.origin.as_ref()) {
            return;
        }
        focus_return.set(None);
        queued_edit.set(Some(QueuedEditDraft {
            owner: edit_agent.clone(),
            id: entry.id,
            original_message: entry.message.clone(),
            message: entry.message,
            images: entry.images,
            saving: false,
            admitted: false,
            submitted: None,
            missing: false,
            error: None,
        }));
    };

    let send_now_agent = row.agent_ref.clone();
    let send_now_id = row.id.clone();
    let send_now_state = state.clone();
    let on_send_now = move |_| {
        let state = send_now_state.clone();
        let agent_ref = send_now_agent.clone();
        let id = send_now_id.clone();
        // "Send next" is a same-actor send. The row is already hidden for a dead
        // owner, so this only catches a click that was already in flight when
        // the fatal error landed — but a hidden control is not a guard.
        if agent_ref_is_fatal(&state, &agent_ref) {
            return;
        }
        spawn_local(async move {
            if let Err(error) =
                crate::actions::send_queued_message_now(&state, &agent_ref, id).await
            {
                report_send_error(
                    &state,
                    format!("Failed to send queued message now: {error}"),
                );
            }
        });
    };

    let delete_agent = row.agent_ref.clone();
    let delete_id = row.id.clone();
    let delete_state = state.clone();
    let on_delete = move |_| {
        let state = delete_state.clone();
        let agent_ref = delete_agent.clone();
        let id = delete_id.clone();
        // Delete is gated on the same exact owner as Send Now.
        //
        // It is tempting to leave it live "so a stranded entry can still be
        // cleared", but that is not what happens: the whole row unmounts when
        // the owner dies, so no user can reach Delete afterwards. The only
        // behavior the ungated callback actually had was the stale-click race —
        // firing `CancelQueuedMessage` at a terminal instance stream through
        // `agent_instance_stream`, which is deliberately fatal-unfiltered
        // because Rename/Close/Load still need it. So the component callback is
        // the required guard, and this also restores desktop parity.
        if agent_ref_is_fatal(&state, &agent_ref) {
            return;
        }
        spawn_local(async move {
            if let Err(error) = crate::actions::cancel_queued_message(&state, &agent_ref, id).await
            {
                report_send_error(&state, format!("Failed to delete queued message: {error}"));
            }
        });
    };

    let focus_row = row.clone();
    Effect::new(move |_| {
        let editing = queued_edit.with(|draft| {
            draft
                .as_ref()
                .is_some_and(|draft| draft.owner == focus_row.agent_ref && draft.id == focus_row.id)
        });
        if editing {
            if !editor_focus_requested.get() {
                editor_focus_requested.set(true);
                schedule_queued_editor_focus(queued_edit, focus_row.clone(), editor_ref);
            }
        } else {
            editor_focus_requested.set(false);
        }
    });

    let return_focus_row = row.clone();
    Effect::new(move |_| {
        if is_editing.get()
            || focus_return.get().as_ref() != Some(&return_focus_row)
            || !editable.get()
        {
            return;
        }
        schedule_queued_edit_focus(focus_return, return_focus_row.clone(), edit_button_ref);
    });

    let save_row = row.clone();
    let save_state = state.clone();
    let on_save = move |_| save_queued_edit(&save_state, &save_row, queued_edit, focus_return);
    let key_row = row.clone();
    let key_state = state.clone();
    let on_keydown = move |event: leptos::ev::KeyboardEvent| {
        if event.key() == "Escape" {
            event.prevent_default();
            close_queued_edit(queued_edit, focus_return);
        } else if event.key() == "Enter" && (event.meta_key() || event.ctrl_key()) {
            event.prevent_default();
            save_queued_edit(&key_state, &key_row, queued_edit, focus_return);
        }
    };
    let copy_status = RwSignal::new("Copy draft");
    let value_id = row.id.clone();
    let value_owner = row.agent_ref.clone();
    let input_id = row.id.clone();
    let input_owner = row.agent_ref.clone();
    let notice_id = row.id;
    let notice_owner = row.agent_ref;

    view! {
        <div class="chat-input-queued-row" data-mobile-test="chat-input-queued-row">
            <div class="chat-input-queued-display" hidden=move || is_editing.get()>
                <span class="chat-input-queued-preview">{preview}</span>
                <button
                    type="button"
                    class="chat-input-queued-action chat-input-queued-edit"
                    node_ref=edit_button_ref
                    aria-label="Edit queued message"
                    data-mobile-test="chat-input-queued-edit"
                    hidden=move || !editable.get()
                    disabled=move || queued_edit.get().is_some()
                    on:click=on_edit
                >
                    "Edit"
                </button>
                <button
                    type="button"
                    class="chat-input-queued-action chat-input-queued-send-now"
                    aria-label="Send queued message next"
                    data-mobile-test="chat-input-queued-send-now"
                    on:click=on_send_now
                >
                    "Send next"
                </button>
                <button
                    type="button"
                    class="chat-input-queued-action chat-input-queued-delete"
                    aria-label="Delete queued message"
                    data-mobile-test="chat-input-queued-delete"
                    on:click=on_delete
                >
                    "Delete"
                </button>
            </div>
            <div class="chat-input-queued-editor" hidden=move || !is_editing.get()>
                    <textarea
                        class="chat-input-queued-textarea"
                        rows=1
                        aria-label="Edit queued message"
                        data-mobile-test="chat-input-queued-editor"
                        node_ref=editor_ref
                        prop:value=move || queued_edit.with(|draft| {
                            draft.as_ref().filter(|draft| {
                                draft.owner == value_owner && draft.id == value_id
                            })
                                .map(|draft| draft.message.clone()).unwrap_or_default()
                        })
                        on:input=move |event| {
                            let textarea = event_target::<web_sys::HtmlTextAreaElement>(&event);
                            let value = textarea.value();
                            queued_edit.update(|draft| {
                                if let Some(draft) = draft
                                    && draft.owner == input_owner
                                    && draft.id == input_id
                                {
                                    draft.message = value;
                                    draft.error = None;
                                }
                            });
                            resize_queued_editor(&textarea);
                        }
                        on:keydown=on_keydown
                    />
                    {move || queued_edit.with(|draft| {
                        let Some(draft) = draft.as_ref().filter(|draft| {
                            draft.owner == notice_owner && draft.id == notice_id
                        }) else {
                            return view! { <span></span> }.into_any();
                        };
                        if draft.missing {
                            view! {
                                <div class="chat-input-queued-recovery" role="status" data-mobile-test="chat-input-queued-recovery">
                                    <span>"This message left the queue. Your edit is still here; copy it before closing."</span>
                                    <button
                                        type="button"
                                        class="chat-input-queued-action"
                                        on:click=move |_| {
                                            let text = queued_edit.with_untracked(|draft| {
                                                draft.as_ref().map(|draft| draft.message.clone()).unwrap_or_default()
                                            });
                                            copy_queued_draft(text, copy_status);
                                        }
                                    >
                                        {move || copy_status.get()}
                                    </button>
                                </div>
                            }.into_any()
                        } else if let Some(error) = &draft.error {
                            view! { <div class="chat-input-queued-error" role="alert">{error.clone()}</div> }.into_any()
                        } else {
                            view! { <span></span> }.into_any()
                        }
                    })}
                    <div class="chat-input-queued-edit-actions">
                        <button
                            type="button"
                            class="chat-input-queued-action chat-input-queued-save"
                            data-mobile-test="chat-input-queued-save"
                            disabled=move || queued_edit.with(|draft| draft.as_ref().is_none_or(|draft| draft.saving || draft.missing))
                            on:click=on_save
                        >
                            {move || if queued_edit.with(|draft| draft.as_ref().is_some_and(|draft| draft.saving)) { "Saving…" } else { "Save" }}
                        </button>
                        <button
                            type="button"
                            class="chat-input-queued-action"
                            data-mobile-test="chat-input-queued-cancel"
                            on:click=move |_| close_queued_edit(queued_edit, focus_return)
                        >
                            "Cancel"
                        </button>
                    </div>
            </div>
        </div>
    }
}

fn backend_value(backend: protocol::BackendKind) -> &'static str {
    match backend {
        protocol::BackendKind::Tycode => "tycode",
        protocol::BackendKind::Kiro => "kiro",
        protocol::BackendKind::Claude => "claude",
        protocol::BackendKind::Codex => "codex",
        protocol::BackendKind::Antigravity => "antigravity",
        protocol::BackendKind::Hermes => "hermes",
        protocol::BackendKind::Grok => "grok",
        protocol::BackendKind::Bob => "bob",
        protocol::BackendKind::Opencode => "opencode",
        protocol::BackendKind::Muse => "muse",
    }
}

pub(crate) fn backend_label(backend: protocol::BackendKind) -> &'static str {
    match backend {
        protocol::BackendKind::Tycode => "Tycode",
        protocol::BackendKind::Kiro => "Kiro",
        protocol::BackendKind::Claude => "Claude",
        protocol::BackendKind::Codex => "Codex",
        protocol::BackendKind::Antigravity => "Antigravity",
        protocol::BackendKind::Hermes => "Hermes",
        protocol::BackendKind::Grok => "Grok",
        protocol::BackendKind::Bob => "IBM Bob",
        protocol::BackendKind::Opencode => "OpenCode",
        protocol::BackendKind::Muse => "Muse",
    }
}

fn parse_backend(value: &str) -> Option<protocol::BackendKind> {
    match value {
        // `acp` is the spelling this value carried before the backend was
        // named for the agent; a persisted selection still parses.
        "kiro" | "acp" => Some(protocol::BackendKind::Kiro),
        "claude" => Some(protocol::BackendKind::Claude),
        "codex" => Some(protocol::BackendKind::Codex),
        "antigravity" => Some(protocol::BackendKind::Antigravity),
        "hermes" => Some(protocol::BackendKind::Hermes),
        "grok" => Some(protocol::BackendKind::Grok),
        "bob" => Some(protocol::BackendKind::Bob),
        "opencode" => Some(protocol::BackendKind::Opencode),
        "muse" => Some(protocol::BackendKind::Muse),
        _ => None,
    }
}

#[component]
pub(super) fn NewChatOptions() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();

    let backend_state = state.clone();
    let enabled_backends = Memo::new(move |_| {
        backend_state
            .active_host_settings()
            .map(|settings| settings.enabled_backends)
            .unwrap_or_default()
    });
    let default_state = state.clone();
    let default_backend_label = move || {
        if let Some(entry) = default_state.default_profile_entry() {
            let label = match entry {
                protocol::LaunchProfileEntry::Ready { profile } => profile.label,
                protocol::LaunchProfileEntry::Unavailable { label, .. } => label,
            };
            return format!("Host default ({label})");
        }
        default_state
            .active_host_settings()
            .and_then(|settings| settings.default_backend)
            .map(|backend| format!("Host default ({})", backend_label(backend)))
            .unwrap_or_else(|| "Host default".to_owned())
    };
    let selected_backend_state = state.clone();
    let selected_backend = move || {
        selected_backend_state
            .draft_backend_override
            .get()
            .map(backend_value)
            .unwrap_or_default()
    };
    let change_backend_state = state.clone();
    let on_backend_change = move |event| {
        let value = event_target_value(&event);
        let backend = parse_backend(&value);
        log::debug!("Mobile backend selection: value={value:?}, backend={backend:?}");
        change_backend_state.chat_edit_id.set(uuid::Uuid::new_v4());
        change_backend_state.draft_backend_override.set(backend);
        // Session settings are keyed by the backend's own schema, so a draft
        // carrying the previous backend's model name is not a preference the
        // new backend can honour — it is a spawn the server would reject.
        change_backend_state
            .draft_session_settings
            .set(protocol::SessionSettingsValues::default());
    };

    let custom_agents_state = state.clone();
    let custom_agents = Memo::new(move |_| {
        let mut agents = custom_agents_state
            .active_host_custom_agents()
            .into_values()
            .filter(|agent| !agent.hidden && agent.id.0 != "tyde-default")
            .collect::<Vec<_>>();
        agents.sort_by(|left, right| left.name.cmp(&right.name));
        agents
    });
    let selected_agent_state = state.clone();
    let selected_agent = Signal::derive(move || {
        selected_agent_state
            .draft_custom_agent_id
            .get()
            .or_else(|| {
                if selected_agent_state.active_project.get().is_some() {
                    return None;
                }
                let host = selected_agent_state.active_local_host_id.get()?;
                selected_agent_state
                    .launch_profile_catalog_by_host
                    .with(|catalogs| catalogs.get(&host)?.home_custom_agent_id.clone())
            })
    });
    let selected_agent_value = move || {
        selected_agent
            .get()
            .map(|id| id.0)
            .unwrap_or_else(|| "tyde-default".to_owned())
    };
    let selected_hidden_state = state.clone();
    let selected_hidden_agent = Memo::new(move |_| {
        let id = protocol::CustomAgentId(selected_agent_value());
        selected_hidden_state
            .active_host_custom_agents()
            .get(&id)
            .filter(|agent| agent.hidden)
            .cloned()
    });
    let default_visibility_state = state.clone();
    let default_visible = Memo::new(move |_| {
        !default_visibility_state
            .active_host_custom_agents()
            .values()
            .any(|agent| agent.id.0 == "tyde-default" && agent.hidden)
    });
    let change_agent_state = state.clone();
    let on_agent_change = move |event| {
        change_agent_state
            .draft_custom_agent_id
            .set(Some(protocol::CustomAgentId(event_target_value(&event))));
    };
    let agent_hint_state = state.clone();
    let agent_hint = move || {
        let Some(selected) = selected_agent.get() else {
            return "Use the host's default agent instructions.".to_owned();
        };
        agent_hint_state
            .active_host_custom_agents()
            .get(&selected)
            .map(|agent| agent.description.clone())
            .filter(|description| !description.trim().is_empty())
            .unwrap_or_else(|| "Use this custom agent for the new chat.".to_owned())
    };

    // The project the sheet already settled. Shown rather than re-asked: the
    // user answered on the way in, and a composer that does not say which
    // workspace it is about to spawn into is the same silence that let every
    // mobile agent go out unscoped.
    let project_state = state.clone();
    let project_label = move || {
        let Some(active) = project_state.active_project.get() else {
            return "No project".to_owned();
        };
        project_state
            .projects
            .with(|projects| {
                projects
                    .iter()
                    .find(|info| {
                        info.local_host_id == active.local_host_id
                            && info.project.id == active.project_id
                    })
                    .map(|info| info.project.name.clone())
            })
            .unwrap_or_else(|| active.project_id.0.clone())
    };
    let reopen_state = state.clone();
    let on_change_project = move |_| crate::actions::begin_new_chat(&reopen_state);

    // What the spawn will actually carry, in the schema's own words. Values the
    // user has not touched are the backend's defaults and are named as such
    // rather than listed, so the row says something true at a glance instead of
    // enumerating settings nobody chose.
    let summary_state = state.clone();
    let draft_settings_summary = move || {
        let values = summary_state.effective_draft_session_settings();
        let chosen: Vec<String> = selected_backend_kind(&summary_state)
            .and_then(|backend| {
                let host = summary_state.active_local_host_id.get()?;
                summary_state
                    .draft_session_schema(&host, backend)?
                    .and_then(|entry| entry.ready_schema().map(|schema| schema.fields.clone()))
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|field| {
                let value = values.0.get(&field.key)?;
                let rendered = match value {
                    protocol::SessionSettingValue::String(selected) => field
                        .select_options(&values)
                        .and_then(|options| {
                            options
                                .iter()
                                .find(|option| option.value == *selected)
                                .map(|option| option.label.clone())
                        })
                        .unwrap_or_else(|| selected.clone()),
                    protocol::SessionSettingValue::Bool(flag) => {
                        if *flag { "on" } else { "off" }.to_owned()
                    }
                    protocol::SessionSettingValue::Integer(number) => number.to_string(),
                    protocol::SessionSettingValue::Null => return None,
                };
                Some(format!("{}: {rendered}", field.label))
            })
            .collect();
        if chosen.is_empty() {
            "Backend defaults".to_owned()
        } else {
            chosen.join(" \u{00b7} ")
        }
    };

    let open_settings_state = state.clone();
    let on_open_session_settings = move |_| open_settings_state.session_settings_open.set(true);

    view! {
        <section class="new-chat-options" data-mobile-test="new-chat-options" aria-label="New chat options">
            <div class="new-chat-option new-chat-option-wide">
                <span class="new-chat-option-label">"Project"</span>
                <button
                    type="button"
                    class="new-chat-option-project"
                    data-mobile-test="new-chat-project"
                    aria-label="Change the project for this chat"
                    on:click=on_change_project
                >
                    <span class="new-chat-option-project-name">{project_label}</span>
                    <span class="new-chat-option-project-change">"Change"</span>
                </button>
            </div>
            <label class="new-chat-option">
                <span class="new-chat-option-label">"Backend"</span>
                <select
                    class="new-chat-option-select"
                    data-mobile-test="new-chat-backend"
                    aria-label="Backend"
                    prop:value=selected_backend
                    on:change=on_backend_change
                >
                    <option value="">{default_backend_label}</option>
                    {move || enabled_backends.get().into_iter().map(|backend| view! {
                        <option value=backend_value(backend)>{backend_label(backend)}</option>
                    }).collect::<Vec<_>>()}
                </select>
            </label>
            <label class="new-chat-option">
                <span class="new-chat-option-label">"Agent"</span>
                <select
                    class="new-chat-option-select"
                    data-mobile-test="new-chat-agent"
                    aria-label="Agent"
                    aria-describedby="new-chat-agent-hint"
                    prop:value=selected_agent_value
                    on:change=on_agent_change
                >
                    <Show when=move || default_visible.get()><option value="tyde-default" prop:selected=move || selected_agent_value() == "tyde-default">"Default agent"</option></Show>
                    {move || selected_hidden_agent.get().map(|agent| view! { <option value=agent.id.0 hidden=true prop:selected=true>{agent.name}</option> })}
                    {move || custom_agents.get().into_iter().map(|agent| {
                        let value = agent.id.0;
                        let selected_value = value.clone();
                        view! { <option value=value prop:selected=move || selected_agent_value() == selected_value>{agent.name}</option> }
                    }).collect::<Vec<_>>()}
                </select>
            </label>
            <p id="new-chat-agent-hint" class="new-chat-option-hint">{agent_hint}</p>
            <div class="new-chat-option new-chat-option-wide">
                <span class="new-chat-option-label">"Session settings"</span>
                <button
                    type="button"
                    class="new-chat-option-project"
                    data-mobile-test="new-chat-session-settings"
                    aria-label="Change session settings for this chat"
                    on:click=on_open_session_settings
                >
                    <span class="new-chat-option-project-name">{draft_settings_summary}</span>
                    <span class="new-chat-option-project-change">"Change"</span>
                </button>
            </div>
        </section>
    }
}

/// Mobile chat composer.
///
/// The primary sends the draft, cancelling the current turn when busy, or
/// cancels without sending when the running composer's draft is empty.
/// One primary button sends or cancels; its hold menu contains speech,
/// and state-specific secondary actions. They live in the
/// shared menu so the textarea keeps the width of the capsule.
#[component]
pub fn ChatInput() -> impl IntoView {
    let state = use_context::<AppState>().unwrap();
    let composer = Composer::new(&state);
    let textarea_ref = composer.textarea;
    let photo_input_ref = NodeRef::<leptos::html::Input>::new();
    let attachment_error = composer.attachment_error;
    let loading_photos = RwSignal::new(false);
    let submitting = composer.submitting;
    let queued_edit = RwSignal::new(None::<QueuedEditDraft>);
    crate::native::track_unsaved(Signal::derive(move || {
        !composer.images.get().is_empty()
            || loading_photos.get()
            || submitting.get()
            || queued_edit.get().is_some()
    }));
    let queued_edit_focus_return = RwSignal::new(None::<QueuedRowRef>);

    let do_send = {
        let state = state.clone();
        move |action: protocol::HumanInputAction| {
            // The composer now *keeps* the user's text for the whole in-flight
            // window — that is the entire point of the fix. It also means the old
            // double-send guard is gone: clearing the box early used to make a
            // second tap read empty text and short-circuit. That was never a
            // guard, it was a side effect, and a second `SpawnAgent` costs a
            // second agent and a second paid turn. Guard it explicitly.
            if composer.is_busy() || loading_photos.get_untracked() {
                return;
            }
            // A terminated agent is a deliberate block, not a lookup failure.
            // Falling through to the stream resolution below would surface
            // "agent stream not found", which reads as a transport bug and says
            // nothing about what to do instead. The draft survives either way —
            // it is the payload for Fork + send.
            if active_agent_is_terminated(&state) {
                return;
            }
            let text = state.chat_input.get_untracked().trim().to_string();
            let images = match composer.image_payload() {
                Ok(images) => images,
                Err(error) => {
                    composer.attachment_error.set(Some(error));
                    return;
                }
            };
            if text.is_empty() && images.is_empty() {
                return;
            }
            if let Err(error) = composer.validate_payload_size(&text, &images) {
                composer.attachment_error.set(Some(error));
                return;
            }
            composer.attachment_error.set(None);

            let state = state.clone();
            // Resolve the destination *before* anything moves, so a target we
            // cannot address fails with the composer still full.
            let active_target = match state.active_agent.get_untracked() {
                Some(active) => {
                    let Some(stream) = active_agent_stream(&state, &active) else {
                        report_send_error(
                            &state,
                            "Failed to send message: agent stream not found".into(),
                        );
                        return;
                    };
                    Some((active, stream))
                }
                None => None,
            };

            let host = match &active_target {
                Some((active, _)) => active.local_host_id.clone(),
                None => match state.active_local_host_id.get_untracked() {
                    Some(host) => host,
                    None => {
                        report_send_error(&state, "Failed to send message: no active host".into());
                        return;
                    }
                },
            };
            if refuse_unholdable(&state, &host) {
                return;
            }

            let target = active_target
                .as_ref()
                .map(|(active, _)| SubmissionTarget::Agent(active.as_agent_ref()))
                .unwrap_or(SubmissionTarget::NewChat);
            let submission = OutboundSubmission::new(
                &state,
                action,
                host.clone(),
                target,
                text.clone(),
                images.clone(),
            );
            let human_input_id = submission.human_input_id.clone();
            let custody = submission.custody();
            composer.begin();
            spawn_local(async move {
                // The composer still holds the text through this await. It is
                // cleared only inside `settle_submission`, and only once the
                // record has taken custody.
                let outcome = match active_target {
                    Some((active, stream)) => {
                        let payload = protocol::HumanInputPayload {
                            id: human_input_id.clone(),
                            request_status: true,
                            action,
                            input: protocol::SendMessagePayload {
                                message: text.clone(),
                                images: (!images.is_empty()).then(|| images.clone()),
                                origin: None,
                                tool_response: None,
                            },
                        };
                        state.begin_human_admission(&active.as_agent_ref(), &human_input_id);
                        crate::send::send_composer_owned(
                            &active.local_host_id,
                            stream,
                            &payload,
                            custody.clone(),
                        )
                        .await
                    }
                    None => {
                        // A new chat has no agent yet, and the client must not
                        // guess which `NewAgent` is its own — so this record is
                        // host-scoped, not attached to any agent.
                        crate::actions::spawn_new_chat(
                            &state,
                            text.clone(),
                            images.clone(),
                            custody.clone(),
                        )
                        .await
                    }
                };
                settle_submission(&state, composer, submission, outcome);
            });
        }
    };

    let send_for_key = do_send.clone();
    let on_keydown = move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Enter" && (ev.meta_key() || ev.ctrl_key()) {
            ev.prevent_default();
            send_for_key(protocol::HumanInputAction::InterruptAndSend);
        }
    };

    let goal_state = state.clone();
    let can_set_goal = Memo::new(move |_| {
        let Some(active) = goal_state.active_agent.get() else {
            return false;
        };
        !loading_photos.get()
            && !composer.submitting.get()
            && !active_agent_is_terminated(&goal_state)
            && !goal_state.chat_input.get().trim().is_empty()
            && composer.images.get().is_empty()
            && goal_state.goal_capabilities.with(|caps| {
                caps.get(&active.as_agent_ref())
                    .is_some_and(|caps| caps.set)
            })
    });
    let goal_state = state.clone();
    let on_goal = Callback::new(move |()| {
        if composer.is_busy() || !can_set_goal.get_untracked() {
            return;
        }
        let Some(active) = goal_state.active_agent.get_untracked() else {
            return;
        };
        let Some(stream) = active_agent_stream(&goal_state, &active) else {
            return;
        };
        let state = goal_state.clone();
        let objective = state.chat_input.get_untracked();
        composer.begin();
        spawn_local(async move {
            match crate::send::send_frame(
                &active.local_host_id,
                stream,
                protocol::FrameKind::GoalControl,
                &protocol::GoalControl::Set {
                    objective: objective.clone(),
                },
            )
            .await
            {
                Ok(_) => {
                    if state.chat_input.get_untracked() == objective {
                        state.set_chat_input(String::new());
                    }
                }
                Err(error) => report_send_error(&state, format!("Failed to set goal: {error}")),
            }
            composer.finish();
        });
    });

    let do_steer = {
        let state = state.clone();
        move || {
            if composer.is_busy() || loading_photos.get_untracked() {
                return;
            }
            // Same deliberate-block rule as `do_send`: a dead agent has no turn
            // to steer, and the stream-not-found copy would misdescribe it.
            if active_agent_is_terminated(&state) {
                return;
            }
            let Some(active) = state.active_agent.get_untracked() else {
                return;
            };
            let Some(stream) = active_agent_stream(&state, &active) else {
                report_send_error(&state, "Failed to steer: agent stream not found".into());
                return;
            };

            let text = state.chat_input.get_untracked().trim().to_string();
            let images = match composer.image_payload() {
                Ok(images) => images,
                Err(error) => {
                    composer.attachment_error.set(Some(error));
                    return;
                }
            };
            if let Err(error) = composer.validate_payload_size(&text, &images) {
                composer.attachment_error.set(Some(error));
                return;
            }
            composer.attachment_error.set(None);
            let host = active.local_host_id.clone();
            if (!text.is_empty() || !images.is_empty()) && refuse_unholdable(&state, &host) {
                return;
            }

            let state = state.clone();
            let submission = OutboundSubmission::new(
                &state,
                protocol::HumanInputAction::Steer,
                host.clone(),
                SubmissionTarget::Agent(active.as_agent_ref()),
                text.clone(),
                images.clone(),
            );
            composer.begin();
            spawn_local(async move {
                if text.is_empty() && images.is_empty() {
                    let outcome = crate::send::send_frame(
                        &active.local_host_id,
                        stream,
                        protocol::FrameKind::Interrupt,
                        &protocol::InterruptPayload {},
                    )
                    .await;
                    composer.finish();
                    if let Err(error) = outcome {
                        report_send_error(
                            &state,
                            format!("Failed to interrupt current turn: {error}"),
                        );
                    }
                    return;
                }
                let payload = protocol::SendMessagePayload {
                    message: text.clone(),
                    images: (!images.is_empty()).then(|| images.clone()),
                    origin: None,
                    tool_response: None,
                };
                state.begin_human_admission(&active.as_agent_ref(), &submission.human_input_id);
                let outcome = crate::send::send_composer_owned(
                    &active.local_host_id,
                    stream,
                    &protocol::HumanInputPayload {
                        id: submission.human_input_id.clone(),
                        request_status: true,
                        action: protocol::HumanInputAction::Steer,
                        input: payload,
                    },
                    submission.custody(),
                )
                .await;
                settle_submission(&state, composer, submission, outcome);
            });
        }
    };

    let steer_for_menu = do_steer.clone();

    // Plain interrupt: stop the current turn without sending the draft. The
    // menu's "Interrupt" item can appear while a draft exists, so it needs a
    // handler distinct from steer (which sends the draft into the turn).
    let do_interrupt = {
        let state = state.clone();
        move || {
            // Nothing to interrupt on a dead agent, and no honest error to
            // report about it — the transcript's fatal Error row already says
            // what happened.
            if active_agent_is_terminated(&state) {
                return;
            }
            let Some(active) = state.active_agent.get_untracked() else {
                return;
            };
            let Some(stream) = active_agent_stream(&state, &active) else {
                report_send_error(&state, "Failed to interrupt: agent stream not found".into());
                return;
            };
            let state = state.clone();
            spawn_local(async move {
                if let Err(error) = crate::send::send_frame(
                    &active.local_host_id,
                    stream,
                    protocol::FrameKind::Interrupt,
                    &protocol::InterruptPayload {},
                )
                .await
                {
                    report_send_error(&state, format!("Failed to interrupt current turn: {error}"));
                }
            });
        }
    };
    let usage_interrupt = do_interrupt.clone();
    let cancel_usage_continuation = Callback::new(move |()| usage_interrupt());
    let interrupt_for_menu = do_interrupt;

    // "Fork + send": fork the active agent's session and send the draft to the
    // fork. Enabled only when there is draft text and the active agent has a
    // forkable backend session. The fork is a *new* agent, so — like new chat —
    // its recovery record is host-scoped, never attributed to the agent we
    // forked from.
    let do_btw = {
        let state = state.clone();
        move || {
            if composer.is_busy() || loading_photos.get_untracked() {
                return;
            }
            let text = state.chat_input.get_untracked().trim().to_string();
            let images = match composer.image_payload() {
                Ok(images) => images,
                Err(error) => {
                    composer.attachment_error.set(Some(error));
                    return;
                }
            };
            if text.is_empty() && images.is_empty() {
                return;
            }
            if let Err(error) = composer.validate_payload_size(&text, &images) {
                composer.attachment_error.set(Some(error));
                return;
            }
            composer.attachment_error.set(None);
            let Some(host) = state
                .active_agent
                .get_untracked()
                .map(|active| active.local_host_id)
            else {
                report_send_error(
                    &state,
                    "Failed to start side question: no active agent".into(),
                );
                return;
            };
            if refuse_unholdable(&state, &host) {
                return;
            }
            let state = state.clone();
            let submission = OutboundSubmission::new(
                &state,
                protocol::HumanInputAction::Send,
                host.clone(),
                SubmissionTarget::NewChat,
                text.clone(),
                images.clone(),
            );
            composer.begin();
            spawn_local(async move {
                let outcome = crate::actions::spawn_side_question(
                    &state,
                    text.clone(),
                    images.clone(),
                    submission.custody(),
                )
                .await;
                settle_submission(&state, composer, submission, outcome);
            });
        }
    };
    let btw_for_menu = do_btw.clone();
    let send_for_menu = do_send.clone();

    let s_input = state.clone();
    crate::shell::install_textarea(textarea_ref);
    let textarea_ref_for_effect = textarea_ref;
    Effect::new(move |_| {
        let draft = s_input.chat_input.get();
        if let Some(textarea) = textarea_ref_for_effect.get() {
            if textarea.value() != draft {
                log::debug!(
                    "Shared composer sizing: synchronizing programmatic draft before input notification"
                );
                textarea.set_value(&draft);
            }
            resize_chat_input(&textarea);
        }
    });

    let s_input = state.clone();
    let running_state = state.clone();
    let is_running = Memo::new(move |_| active_agent_is_running_tracked(&running_state));
    let working_state = state.clone();
    let is_working = Memo::new(move |_| {
        working_state.active_agent.get().is_some_and(|active| {
            working_state
                .agent_turn_active
                .with(|turns| turns.get(&active.as_agent_ref()).copied().unwrap_or(false))
        })
    });
    let awaiting_state = state.clone();
    let is_awaiting_user =
        Memo::new(move |_| active_agent_is_awaiting_user_tracked(&awaiting_state));
    let form_state = state.clone();
    let has_pending_form = Memo::new(move |_| active_agent_has_pending_form_tracked(&form_state));
    // Cancel is offered with an empty draft for a running turn and for a
    // pending question or plan approval alike.
    let can_cancel = Memo::new(move |_| is_running.get() || is_awaiting_user.get());
    let terminated_state = state.clone();
    // The composer target died. Same-actor Send/Steer/Interrupt are off, but the
    // draft, the photo controls, and Fork + send all stay live: the draft is the
    // payload the user forks with, and taking it away would remove the only
    // in-context recovery route.
    let is_terminated = Memo::new(move |_| active_agent_is_terminated_tracked(&terminated_state));
    let has_input_state = state.clone();
    let has_input = Memo::new(move |_| {
        has_input_state
            .chat_input
            .with(|text| !text.trim().is_empty())
            || composer.images.with(|images| !images.is_empty())
    });
    // Keep the one control focusable for its menu even when Send is unavailable.
    let send_unavailable = Memo::new(move |_| {
        is_terminated.get()
            || (!(can_cancel.get() && !has_input.get())
                && (!has_input.get() || submitting.get() || loading_photos.get()))
    });
    let btw_state = state.clone();
    let can_btw =
        Memo::new(move |_| has_input.get() && active_agent_has_session_id_tracked(&btw_state));
    // Steer = thinking + draft text or photos.
    let usage_state = state.clone();
    let usage_pause = Memo::new(move |_| {
        usage_state.active_agent.get().and_then(|active| {
            usage_state.agent_activity_stats.with(|stats| {
                stats
                    .get(&active.as_agent_ref())
                    .and_then(|stats| stats.usage_limit_pause.clone())
            })
        })
    });
    let is_steer = Memo::new(move |_| is_running.get() && has_input.get());
    // Slash-command completion: offered only while the draft is a bare
    // `/prefix`, from the set the active agent's backend last advertised.
    let slash_state = state.clone();
    let slash_matches = Memo::new(move |_| -> Vec<protocol::SlashCommand> {
        let Some(active) = slash_state.active_agent.get() else {
            return Vec::new();
        };
        slash_state.chat_input.with(|draft| {
            slash_state.slash_commands.with(|map| {
                map.get(&active.as_agent_ref())
                    .map(|catalog| catalog.completions(draft).into_iter().cloned().collect())
                    .unwrap_or_default()
            })
        })
    });
    let slash_open = Memo::new(move |_| !slash_matches.get().is_empty());
    let slash_accept_state = state.clone();
    let accept_slash_command = Callback::new(move |name: String| {
        slash_accept_state.set_chat_input(format!("/{name} "));
        if let Some(textarea) = textarea_ref.get_untracked() {
            let _ = textarea.focus();
        }
    });
    let voice_menu_available = crate::voice::composer_menu_available(&state);
    let menu_has_items = Memo::new(move |_| {
        voice_menu_available.get() || can_btw.get() || can_set_goal.get() || can_cancel.get()
    });
    let menu_open = state.chat_send_menu_open;
    let send_button_ref = NodeRef::<leptos::html::Button>::new();
    let send_menu_ref = NodeRef::<leptos::html::Div>::new();
    Effect::new(move |_| {
        let open = menu_open.get();
        if !menu_has_items.get() && open {
            menu_open.set(false);
        } else if open && let Some(menu) = send_menu_ref.get() {
            let _ = menu.focus();
        }
    });
    let long_pressed = RwSignal::new(false);
    Effect::new(move |_| {
        if !menu_open.get() {
            long_pressed.set(false);
        }
    });
    let press_timer = RwSignal::new(None::<TimeoutHandle>);
    let cancel_press = move || {
        if let Some(timer) = press_timer.get_untracked() {
            timer.clear();
            press_timer.set(None);
        }
    };
    on_cleanup(cancel_press);
    let menu_owner = state.active_agent;
    let menu_tab = state.active_tab;
    let menu_chat = state.viewing_chat;
    Effect::new(move |_| {
        menu_owner.track();
        menu_tab.track();
        menu_chat.track();
        cancel_press();
        long_pressed.set(false);
        menu_open.set(false);
    });
    let close_menu = Callback::new(move |()| {
        menu_open.set(false);
        if let Some(button) = send_button_ref.get_untracked() {
            let _ = button.focus();
        }
    });
    let press_error_state = state.clone();
    let on_press_error = Callback::new(move |error: String| {
        long_pressed.set(true);
        report_send_error(&press_error_state, error);
    });
    let on_split_keydown = move |ev: web_sys::KeyboardEvent| {
        if ev.key() == "Enter" || ev.key() == " " {
            long_pressed.set(false);
        }
        if ev.key() == "ArrowDown" || (ev.shift_key() && ev.key() == "F10") {
            ev.prevent_default();
            if menu_has_items.get_untracked() {
                menu_open.set(true);
            }
        } else if ev.key() == "Escape" && menu_open.get() {
            ev.prevent_default();
            close_menu.run(());
        }
    };

    let add_photo_state = state.clone();
    let on_add_photo = Callback::new(move |_| {
        if !selected_backend_kind(&add_photo_state)
            .map(protocol::BackendKind::supports_image_input)
            .unwrap_or(false)
        {
            attachment_error.set(Some(
                "The selected agent backend does not support photo input.".to_owned(),
            ));
            return;
        }
        attachment_error.set(None);
        if let Some(input) = photo_input_ref.get_untracked() {
            let input: web_sys::HtmlElement = input.unchecked_into();
            input.click();
        }
    });

    let native_destination = state.native_chat_destination;
    let choose_photo_state = state.clone();
    let photo_owner = Owner::current().unwrap();
    let on_photos_chosen = move |ev| {
        let input = event_target::<web_sys::HtmlInputElement>(&ev);
        let files = input.files();

        if !selected_backend_kind(&choose_photo_state)
            .map(protocol::BackendKind::supports_image_input)
            .unwrap_or(false)
        {
            input.set_value("");
            attachment_error.set(Some(
                "The selected agent backend does not support photo input.".to_owned(),
            ));
            return;
        }

        let Some(files) = files else {
            return;
        };
        let files = (0..files.length())
            .filter_map(|index| files.get(index))
            .collect::<Vec<_>>();
        input.set_value("");
        if files.is_empty() {
            return;
        }

        native_destination.set(None);
        loading_photos.set(true);
        attachment_error.set(None);
        let photo_state = choose_photo_state.clone();
        let draft_id = photo_state.chat_draft_id.get_untracked();
        let host = photo_state.active_local_host_id.get_untracked();
        let agent = photo_state.active_agent.get_untracked();
        photo_owner.with(|| {
            leptos::task::spawn_local_scoped_with_cancellation(async move {
                let mut added = Vec::new();
                let mut errors = Vec::new();
                for file in files {
                    match read_image_file(file).await {
                        Ok(image) => added.push(image),
                        Err(error) => errors.push(error),
                    }
                }
                let _ = loading_photos.try_update(|loading| *loading = false);
                // The image buffer now outlives this component; a discarded draft's
                // file completion must not write into its replacement.
                if photo_state.chat_draft_id.get_untracked() != draft_id
                    || photo_state.active_local_host_id.get_untracked() != host
                    || photo_state.active_agent.get_untracked() != agent
                {
                    return;
                }
                if !added.is_empty() {
                    if composer.compress_images.get_untracked() {
                        for image in &added {
                            if let ImageCompressionState::Failed { error } = &image.compression {
                                errors.push(format!(
                                    "{error} Disable Compress images to send the original file, or remove the attachment."
                                ));
                            }
                        }
                    }
                    composer.edit_id.set(uuid::Uuid::new_v4());
                    composer.images.update(|images| images.extend(added));
                }
                if !errors.is_empty() {
                    attachment_error.set(Some(errors.join(" ")));
                }
                loading_photos.set(false);
            })
        });
    };

    let reason_state = state.clone();
    let project_move_holds_queue = Signal::derive(move || {
        reason_state.active_agent.get().is_some_and(|active| {
            reason_state.agent_message_queue.with(|queues| {
                queues.get(&active.as_agent_ref()).is_some_and(|entries| {
                    entries.iter().any(|entry| entry.queued_for_project_move)
                })
            })
        })
    });
    let queue_state = state.clone();
    let queued_rows = Memo::new(move |_| {
        let Some(active) = queue_state.active_agent.get() else {
            return Vec::new();
        };
        // A dead agent will never dequeue anything, so "Send Now" and the
        // queued list are dead controls. The queue itself is server-owned and
        // stays in state untouched — this hides the actions, it does not
        // discard the messages.
        if active_agent_is_terminated_tracked(&queue_state) {
            return Vec::new();
        }
        let agent_ref = active.as_agent_ref();
        queue_state.agent_message_queue.with(|queues| {
            queues
                .get(&agent_ref)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|entry| QueuedRowRef {
                            agent_ref: agent_ref.clone(),
                            id: entry.id.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    });

    let queued_render_state = state.clone();
    let queued_rows_for_render = Signal::derive(move || {
        let mut rows = queued_rows.get();
        let active = queued_render_state
            .active_agent
            .get()
            .map(|active| active.as_agent_ref());
        if let Some(draft) = queued_edit.get()
            && active.as_ref() == Some(&draft.owner)
            && !rows
                .iter()
                .any(|row| row.agent_ref == draft.owner && row.id == draft.id)
        {
            rows.push(QueuedRowRef {
                agent_ref: draft.owner,
                id: draft.id,
            });
        }
        rows
    });

    let confirmation_state = state.clone();
    Effect::new(move |_| {
        let Some(draft) = queued_edit.get() else {
            return;
        };
        let fatal = agent_ref_is_fatal(&confirmation_state, &draft.owner);
        let entry = confirmation_state.agent_message_queue.with(|queues| {
            queues
                .get(&draft.owner)
                .and_then(|entries| entries.iter().find(|entry| entry.id == draft.id))
                .cloned()
        });
        match entry {
            Some(entry) if draft.saving && draft.admitted => {
                let Some(submitted) = draft.submitted.as_ref() else {
                    queued_edit.update(|current| {
                        if let Some(current) = current
                            && current.owner == draft.owner
                            && current.id == draft.id
                        {
                            current.saving = false;
                            current.admitted = false;
                            current.error = Some(
                                "The save could not be confirmed. Your draft is preserved."
                                    .to_owned(),
                            );
                        }
                    });
                    return;
                };
                if let Some(error) = confirmation_state.command_errors_by_request.with(|errors| {
                    errors.get(&submitted.request_id).cloned()
                }) {
                    confirmation_state.command_errors_by_request.update(|errors| {
                        errors.remove(&submitted.request_id);
                    });
                    queued_edit.update(|current| {
                        if let Some(current) = current {
                            current.saving = false;
                            current.admitted = false;
                            current.submitted = None;
                            current.error = Some(error);
                        }
                    });
                    return;
                }
                if entry.message == submitted.message && entry.images == submitted.images {
                    if draft.message == submitted.message && draft.images == submitted.images {
                        close_queued_edit(queued_edit, queued_edit_focus_return);
                    } else {
                        queued_edit.update(|current| {
                            if let Some(current) = current
                                && current.owner == draft.owner
                                && current.id == draft.id
                            {
                                current.original_message = submitted.message.clone();
                                current.saving = false;
                                current.admitted = false;
                                current.submitted = None;
                                current.missing = false;
                                current.error = Some(
                                    "The saved version is in the queue. Your newer edits are still here."
                                        .to_owned(),
                                );
                            }
                        });
                    }
                } else if entry.message != submitted.baseline_message
                    || entry.images != submitted.baseline_images
                {
                    queued_edit.update(|current| {
                        if let Some(current) = current
                            && current.owner == draft.owner
                            && current.id == draft.id
                        {
                            current.saving = false;
                            current.admitted = false;
                            current.submitted = None;
                            current.missing = false;
                            current.error = Some(
                                "The queued message changed before this save was confirmed. Your draft is preserved."
                                    .to_owned(),
                            );
                        }
                    });
                }
            }
            None if !draft.missing => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft.owner
                    && current.id == draft.id
                {
                    current.missing = true;
                    current.saving = false;
                    current.admitted = false;
                    current.submitted = None;
                    current.error = None;
                }
            }),
            Some(_) if draft.missing && !fatal => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft.owner
                    && current.id == draft.id
                {
                    current.missing = false;
                    current.error = Some(
                        "This message returned to the queue. Review your preserved draft before saving."
                            .to_owned(),
                    );
                }
            }),
            Some(_) if fatal && !draft.missing => queued_edit.update(|current| {
                if let Some(current) = current
                    && current.owner == draft.owner
                    && current.id == draft.id
                {
                    current.missing = true;
                    current.saving = false;
                    current.admitted = false;
                    current.submitted = None;
                    current.error = None;
                }
            }),
            _ => {}
        }
    });

    view! {
        <div
            class="chat-input-container tws-composer"
            data-mobile-test="chat-input-container"
        >
            // The composer emptying itself is visible feedback for a sighted
            // user and silence for everyone else. This announces the move — and
            // says "queued", never "sent", because that is all the client knows.
            <div
                role="status"
                aria-live="polite"
                style=VISUALLY_HIDDEN
                data-mobile-test="chat-input-announcement"
            >
                {move || composer.announcement.get()}
            </div>
            <Show when=move || is_awaiting_user.get() && !has_pending_form.get()>
                <div class="chat-input-queued-title" role="status" data-mobile-test="chat-awaiting-user">
                    <span>"Needs your answer — respond above, or Cancel to withdraw the request."</span>
                </div>
            </Show>
            <Show when=move || usage_pause.get().is_some() && !is_terminated.get()>
                <div class="chat-input-queued-title" role="status">
                    <span>{move || usage_pause.get().map(|pause| pause.status_message())}</span>
                    <Show when=move || usage_pause.get().is_some_and(|pause| pause.resume_interrupted_turn)>
                        <button type="button" on:click={move |_| cancel_usage_continuation.run(())}>
                            "Cancel continuation"
                        </button>
                    </Show>
                </div>
            </Show>
            <Show when=move || !queued_rows_for_render.get().is_empty()>
                <div class="chat-input-queued-list" data-mobile-test="chat-input-queued-list" aria-live="polite">
                    <div class="chat-input-queued-title">
                        {move || {
                            let n = queued_rows_for_render.get().len();
                            format!("{n} message{} queued{}", if n == 1 { "" } else { "s" }, if project_move_holds_queue.get() { " until project move completes" } else { "" })
                        }}
                    </div>
                    <For
                        each=move || queued_rows_for_render.get()
                        key=|row| format!("{}:{}:{}", row.agent_ref.local_host_id, row.agent_ref.agent_id, row.id)
                        let:row
                    >
                        <QueuedMessageControlRow
                            row=row
                            queued_edit=queued_edit
                            focus_return=queued_edit_focus_return
                        />
                    </For>
                </div>
            </Show>
            <input
                class="chat-photo-input"
                type="file"
                accept="image/*"
                multiple=true
                aria-label="Choose photos"
                data-mobile-test="chat-photo-input"
                node_ref=photo_input_ref
                on:change=on_photos_chosen
            />
            <Show when=move || !composer.images.get().is_empty()>
                <div
                    class="chat-photo-tray"
                    aria-label="Attached photos"
                    data-mobile-test="chat-photo-tray"
                >
                    {move || {
                        composer
                            .images
                            .get()
                            .into_iter()
                            .enumerate()
                            .map(|(index, image)| {
                                let src = format!(
                                    "data:{};base64,{}",
                                    image.media_type, image.data
                                );
                                let alt = image.name.clone();
                                view! {
                                    <div class="chat-photo-preview">
                                        <img src=src alt=alt />
                                        <button
                                            type="button"
                                            class="chat-photo-remove"
                                            aria-label=format!("Remove {}", image.name)
                                            on:click=move |_| {
                                                composer.edit_id.set(uuid::Uuid::new_v4());
                                                composer.images.update(|images| {
                                                    if index < images.len() {
                                                        native_destination.set(None);
                                                        images.remove(index);
                                                    }
                                                });
                                                if composer.images.with_untracked(Vec::is_empty) {
                                                    composer.compress_images.set(true);
                                                }
                                                attachment_error.set(None);
                                            }
                                        >
                                            "×"
                                        </button>
                                    </div>
                                }
                            })
                            .collect::<Vec<_>>()
                    }}
                </div>
                <div class="chat-photo-options">
                    <label class="chat-photo-compress-toggle">
                        <input
                            type="checkbox"
                            prop:checked=move || composer.compress_images.get()
                            data-mobile-test="chat-photo-compress"
                            on:change=move |ev| {
                                let checked = event_target_checked(&ev);
                                composer.edit_id.set(uuid::Uuid::new_v4());
                                composer.compress_images.set(checked);
                                if checked {
                                    let failed = composer.images.with_untracked(|images| {
                                        images
                                            .iter()
                                            .filter_map(|image| match &image.compression {
                                                ImageCompressionState::Failed { error } => {
                                                    Some(format!(
                                                        "{error} Disable Compress images to send the original file, or remove the attachment."
                                                    ))
                                                }
                                                _ => None,
                                            })
                                            .collect::<Vec<_>>()
                                    });
                                    attachment_error.set(
                                        (!failed.is_empty()).then(|| failed.join(" ")),
                                    );
                                } else {
                                    attachment_error.set(None);
                                }
                            }
                        />
                        <span>"Compress images"</span>
                    </label>
                </div>
            </Show>
            <Show when=move || attachment_error.get().is_some()>
                <div
                    class="chat-photo-error"
                    role="alert"
                    data-mobile-test="chat-photo-error"
                >
                    {move || attachment_error.get().unwrap_or_default()}
                </div>
            </Show>
            <crate::voice::MobileVoiceComposerBar />
            <Show when=move || slash_open.get()>
                <div
                    class="chat-slash-menu"
                    role="listbox"
                    aria-label="Slash commands"
                    data-mobile-test="chat-slash-menu"
                >
                    {move || {
                        slash_matches
                            .get()
                            .into_iter()
                            .map(|command| {
                                let protocol::SlashCommand { name, description, input_hint } = command;
                                let label = format!("/{name}");
                                view! {
                                    <button
                                        type="button"
                                        class="chat-slash-option"
                                        role="option"
                                        data-mobile-test="chat-slash-option"
                                        on:click=move |_| accept_slash_command.run(name.clone())
                                    >
                                        <span class="chat-slash-name">{label}</span>
                                        {input_hint.map(|hint| view! { <span class="chat-slash-hint">{hint}</span> })}
                                        {description.map(|text| view! { <span class="chat-slash-desc">{text}</span> })}
                                    </button>
                                }
                            })
                            .collect::<Vec<_>>()
                    }}
                </div>
            </Show>
            <crate::components::activity_drawer::ActivityDrawer />
            <div class="chat-input-row tws-composer" data-mobile-test="chat-input-capsule">
                <Show when=move || is_working.get()>
                    <div
                        class="chat-thinking-ring"
                        data-mobile-test="chat-thinking-ring"
                        aria-hidden="true"
                    ></div>
                </Show>
                <span class="visually-hidden" role="status" data-mobile-test="chat-working-announcement">
                    {move || if is_working.get() { "Working" } else { "" }}
                </span>
                <button
                    type="button"
                    class="chat-attach-button"
                    aria-label="Attach image"
                    title="Attach image"
                    data-mobile-test="chat-add-photo"
                    disabled=move || loading_photos.get() || submitting.get()
                    on:click=move |_| on_add_photo.run(())
                >
                    <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                        <path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" />
                    </svg>
                </button>
                <textarea
                    class="chat-input-field"
                    // Visible, not just a tooltip. On a touch UI `title` never
                    // appears, so the placeholder is the only place the Resume
                    // and New Chat routes can actually be read. The field stays
                    // editable — the draft is the payload for Fork + send.
                    placeholder=move || {
                        if is_terminated.get() { TERMINATED_COMPOSER_HINT }
                        else { "Message..." }
                    }
                    aria-label="Message composer"
                    enterkeyhint="enter"
                    rows=1
                    data-mobile-test="chat-input"
                    node_ref=textarea_ref
                    prop:value=move || s_input.chat_input.get()
                    on:input=move |ev| {
                        let textarea = event_target::<web_sys::HtmlTextAreaElement>(&ev);
                        let val = textarea.value();
                        if s_input.chat_input.get_untracked() != val {
                            s_input.set_chat_input(val);
                        }
                    }
                    on:keydown=on_keydown
                />
                <div
                    class="chat-send-split"
                    role="group"
                    aria-label="Send actions"
                    data-mobile-test="chat-send-split"
                    on:keydown=on_split_keydown
                >
                    <button
                        type="button"
                        class="send-button"
                        node_ref=send_button_ref
                        aria-haspopup=move || if menu_has_items.get() { "menu" } else { "false" }
                        aria-expanded=move || (menu_open.get() && menu_has_items.get()).to_string()
                        on:pointerdown=move |event: web_sys::PointerEvent| {
                            if event.button() != 0 || !menu_has_items.get_untracked() { return; }
                            cancel_press();
                            long_pressed.set(false);
                            match set_timeout_with_handle(move || {
                                long_pressed.set(true);
                                menu_open.set(true);
                                press_timer.set(None);
                            }, std::time::Duration::from_millis(450)) {
                                Ok(timer) => press_timer.set(Some(timer)),
                                Err(error) => on_press_error.run(format!("Cannot open send actions: {error:?}")),
                            }
                        }
                        on:pointerup=move |_| cancel_press()
                        on:pointercancel=move |_| cancel_press()
                        on:pointerleave=move |_| cancel_press()
                        on:contextmenu=move |event: web_sys::MouseEvent| {
                            event.prevent_default();
                            cancel_press();
                            if menu_has_items.get_untracked() {
                                long_pressed.set(true);
                                menu_open.set(true);
                            }
                        }
                        aria-label={move || {
                            if is_terminated.get() { TERMINATED_COMPOSER_LABEL }
                            else if can_cancel.get() && !has_input.get() { "Cancel current turn" }
                            else { "Send message" }
                        }}
                        title=move || {
                            if is_terminated.get() { TERMINATED_COMPOSER_HINT } else { "" }
                        }
                        data-mobile-test="chat-send"
                        on:click={
                            let do_interrupt = interrupt_for_menu.clone();
                            let do_send = send_for_menu.clone();
                            move |_| {
                                cancel_press();
                                if long_pressed.get_untracked() {
                                    long_pressed.set(false);
                                    return;
                                }
                                if is_terminated.get_untracked() {
                                    return;
                                }
                                if can_cancel.get_untracked() && !has_input.get_untracked() {
                                    do_interrupt();
                                } else {
                                    do_send(protocol::HumanInputAction::InterruptAndSend);
                                }
                            }
                        }
                        aria-disabled=move || send_unavailable.get().to_string()
                    >
                        {move || {
                            if is_terminated.get() { "Terminated" }
                            else if can_cancel.get() && !has_input.get() { "Cancel" }
                            else { "Send" }
                        }}
                    </button>
                    {move || {
                        if !menu_open.get() || !menu_has_items.get() {
                            return view! { <div></div> }.into_any();
                        }
                        let on_btw = btw_for_menu.clone();
                        let on_steer = steer_for_menu.clone();
                        let on_queue = send_for_menu.clone();
                        let on_cancel = interrupt_for_menu.clone();
                        let show_steer = is_steer.get();
                        let show_btw = can_btw.get();
                        let show_cancel =
                            can_cancel.get();
                        view! {
                            <div
                                class="chat-send-menu-backdrop"
                                data-mobile-test="chat-send-menu-backdrop"
                                on:click=move |_| close_menu.run(())
                            ></div>
                            <div
                                class="chat-send-menu"
                                node_ref=send_menu_ref
                                tabindex="-1"
                                role="menu"
                                aria-label="Send actions"
                                data-mobile-test="chat-send-menu"
                            >
                                <crate::voice::MobileVoiceComposerMenuItems
                                    on_select=Callback::new(move |_| menu_open.set(false))
                                />
                                <Show when=move || can_set_goal.get()>
                                    <button type="button" class="chat-send-menu-item" role="menuitem" data-mobile-test="chat-send-menu-goal" on:click=move |_| { menu_open.set(false); on_goal.run(()); }>"Send as goal"</button>
                                </Show>
                                {show_steer.then(|| view! {
                                    <button
                                        type="button"
                                        class="chat-send-menu-item"
                                        role="menuitem"
                                        data-mobile-test="chat-send-menu-queue"
                                        disabled=move || loading_photos.get() || submitting.get()
                                        on:click=move |_| { menu_open.set(false); on_queue(protocol::HumanInputAction::Send); }
                                    >
                                        "Queue"
                                    </button>
                                })}
                                {show_steer.then(|| view! {
                                    <button
                                        type="button"
                                        class="chat-send-menu-item"
                                        role="menuitem"
                                        data-mobile-test="chat-send-menu-steer"
                                        on:click=move |_| { menu_open.set(false); on_steer(); }
                                    >
                                        "Steer"
                                    </button>
                                })}
                                {show_btw.then(|| view! {
                                    <button
                                        type="button"
                                        class="chat-send-menu-item"
                                        role="menuitem"
                                        data-mobile-test="chat-send-menu-ask-aside"
                                        on:click=move |_| { menu_open.set(false); on_btw(); }
                                    >
                                        "Fork + send"
                                    </button>
                                })}
                                {show_cancel.then(|| view! {
                                    <button
                                        type="button"
                                        class="chat-send-menu-item"
                                        role="menuitem"
                                        data-mobile-test="chat-send-menu-cancel"
                                        on:click=move |_| { menu_open.set(false); on_cancel(); }
                                    >
                                        "Cancel"
                                    </button>
                                })}
                            </div>
                        }.into_any()
                    }}
                </div>
            </div>
        </div>
    }
}

fn resize_chat_input(textarea: &web_sys::HtmlTextAreaElement) {
    if let Ok(event) = web_sys::Event::new("input") {
        let _ = textarea.dispatch_event(&event);
    }
}

fn resize_queued_editor(textarea: &web_sys::HtmlTextAreaElement) {
    let html_el: web_sys::HtmlElement = textarea.clone().unchecked_into();
    let _ = textarea.set_attribute("style", "height: auto; overflow-y: hidden;");
    let scroll_height = html_el.scroll_height();
    let border_height = html_el.offset_height() - html_el.client_height();
    let content_height = scroll_height + border_height;
    let target_height = content_height.clamp(QUEUED_EDIT_MIN_HEIGHT_PX, QUEUED_EDIT_MAX_HEIGHT_PX);
    let overflow = if content_height > QUEUED_EDIT_MAX_HEIGHT_PX {
        "auto"
    } else {
        "hidden"
    };
    let _ = textarea.set_attribute(
        "style",
        &format!("height: {target_height}px; overflow-y: {overflow};"),
    );
}

fn report_send_error(state: &AppState, message: String) {
    log::error!("{message}");
    state
        .mobile_shell_error
        .set(Some(crate::state::MobileShellError {
            code: protocol::MobileAccessErrorCode::TransportFailed,
            message,
        }));
}

/// Settle one outbound user submission.
///
/// **On admission the text and images move into a recovery record and the
/// unchanged composer is cleared in the same synchronous step.** There is never a state in
/// which the user's input exists in neither place. That window was the bug: the
/// composer used to be cleared *before* the send was awaited, so a send that
/// never settled destroyed the text silently — no holder, no error, nothing.
///
/// **On rejection nothing moves.** The text never left the composer, so there is
/// nothing to restore; the user just sees why it did not go.
///
/// Admission means the frame entered this connection's bounded outbound queue.
/// It is not delivery, and this function never claims otherwise: the record is
/// born silent and is only ever surfaced if the transport later reports a
/// failure for it.
fn settle_submission(
    state: &AppState,
    composer: Composer,
    submission: OutboundSubmission,
    outcome: Result<Accepted, SendFrameError>,
) {
    let OutboundSubmission {
        human_input_id,
        origin,
        draft,
        action,
        local_host_id,
        target,
        text,
        images,
    } = submission;
    match outcome {
        Ok(accepted) => {
            let same_target = match &target {
                SubmissionTarget::NewChat => state.active_agent.get_untracked().is_none(),
                SubmissionTarget::Agent(owner) => state
                    .active_agent
                    .get_untracked()
                    .is_some_and(|active| active.as_agent_ref() == *owner),
            };
            let unchanged = same_target
                && draft.matches(state)
                && state.chat_input.get_untracked().trim() == text
                && composer.image_payload().ok().as_deref() == Some(images.as_slice());
            state.hold_submission(PendingSubmission {
                human_input_id,
                failure_reason: None,
                action,
                local_submission_id: accepted.local_submission_id,
                // A fresh logical submission: the user just made this one.
                origin,
                local_host_id,
                connection_instance_id: Some(accepted.connection_instance_id),
                spawn_payload: None,
                target,
                text,
                images,
                // The composer only ever produces plain chat messages. Typed tool
                // responses (a plan approval, a rejection) are submitted by their
                // card, never typed here.
                tool_response: None,
                state: PendingSubmissionState::QueuedLocally,
            });
            if unchanged {
                draft.clear_options(state);
                composer.clear(state);
            }
            composer.announcement.set(QUEUED_ANNOUNCEMENT.to_owned());
        }
        Err(error) => {
            if let SubmissionTarget::Agent(agent) = &target {
                state.cancel_human_admission(agent, &human_input_id);
            }
            // The composer still holds the text — nothing moved, nothing to
            // restore. Say exactly why it did not go.
            composer.announcement.set(String::new());
            let message = match error {
                SendFrameError::Rejected(crate::bridge::SendRejected::InputCustodyUnavailable(
                    reason,
                )) => format!("Message not sent. {reason}"),
                other => other.to_string(),
            };
            report_send_error(state, message);
        }
    }
    composer.finish();
}

/// Refuse a send whose text we could not take custody of, **before** the frame
/// reaches the transport.
///
/// This is the only honest place to enforce the cap. Once a frame is admitted it
/// cannot be un-sent, so a cap enforced afterwards can only make room by
/// destroying a record — and every record, in-flight ones included, is the sole
/// holder of a message the user may still need back.
///
/// So the send simply does not happen, the composer keeps every character, and
/// the user is told why.
fn refuse_unholdable(state: &AppState, host: &LocalHostId) -> bool {
    if state.can_hold_submission_untracked(host) {
        return false;
    }
    report_send_error(
        state,
        "Not sent — too many messages on this host are still unresolved. Deal with the ones \
         waiting below, then send this again. Your text is still here."
            .to_owned(),
    );
    true
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::bridge::{LocalSubmissionId, SendRejected};
    use crate::state::{AgentInfo, AgentRef, AppState, LocalHostId};
    use leptos::mount::mount_to;
    use protocol::{
        AgentId, AgentOrigin, BackendKind, CustomAgent, CustomAgentId, QueuedMessageEntry,
        QueuedMessageId, SessionId, StreamPath,
    };
    use settings_model::HostSettings;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::HtmlElement;

    wasm_bindgen_test_configure!(run_in_browser);

    fn accepted(id: u64) -> Accepted {
        Accepted {
            connection_instance_id: 7,
            local_submission_id: LocalSubmissionId(id),
        }
    }

    #[wasm_bindgen_test]
    async fn native_input_recorder_distinguishes_dom_edits_and_cancellation_without_text() {
        let state = AppState::new();
        let container = make_container();
        let mount_state = state.clone();
        let mount = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        next_tick().await;
        let host = include_str!("../../../ios/Tyde/TydeHostController.swift");
        let script = host
            .split_once("private static let inputDiagnosticScript = #\"\"\"\n")
            .unwrap()
            .1
            .split_once("\n    \"\"\"#")
            .unwrap()
            .0;
        // Constructed DOM events qualify the recorder, not an iOS keyboard.
        let trace = js_sys::Function::new_with_args("root,script", r#"
            const records = [], expected = 'a'.repeat(32);
            const webkit = Object.getOwnPropertyDescriptor(window, 'webkit');
            Object.defineProperty(window, 'webkit', {configurable:true, value:{messageHandlers: {
                nativeInputDiagnostics: {postMessage: json => records.push(JSON.parse(json))}
            }}});
            const stop = Function('tydeInputExpected', 'return ' + script)(expected);
            const field = root.querySelector('[data-mobile-test="chat-input"]');
            field.focus();
            field.value = expected.slice(0, 8);
            if (field.value !== expected.slice(0, 8)) throw new Error('Recorder must forward the original setter');
            field.addEventListener('keypress', event => event.preventDefault(), {once:true});
            const keyAccepted = field.dispatchEvent(new KeyboardEvent('keypress', {
                key:'a', bubbles:true, cancelable:true
            }));
            field.addEventListener('beforeinput', event => event.preventDefault(), {once:true});
            const inputAccepted = field.dispatchEvent(new InputEvent('beforeinput', {
                inputType:'insertText', data:expected, bubbles:true, cancelable:true
            }));
            field.value = 'z'.repeat(32);
            field.value = expected;
            if (field.value !== expected) throw new Error('Recorder must forward the complete setter');
            let snapshot = null;
            const snapshotInput = event => {
                if (event.target === field) queueMicrotask(() => {snapshot = field.value;});
            };
            document.addEventListener('input', snapshotInput, true);
            field.addEventListener('input', () => {field.value = expected.slice(0, 8);}, {once:true});
            field.dispatchEvent(new InputEvent('input', {inputType:'insertText', data:expected, bubbles:true}));
            const other = document.createElement('textarea');
            root.append(other);
            other.value = 'b'.repeat(32);
            other.focus();
            other.dispatchEvent(new KeyboardEvent('keydown', {key:'b', bubbles:true}));
            other.dispatchEvent(new InputEvent('input', {data:other.value, bubbles:true}));
            return {records, expected, field, keyAccepted, inputAccepted, get snapshot() {return snapshot;}, restore:() => {
                document.removeEventListener('input', snapshotInput, true);
                stop();
                if (webkit) Object.defineProperty(window, 'webkit', webkit);
                else delete window.webkit;
            }};
        "#).call2(&wasm_bindgen::JsValue::NULL, &container, &script.into()).unwrap();
        next_tick().await;
        let observation = js_sys::Function::new_with_args("trace", r#"
            const {records, expected, field, keyAccepted, inputAccepted, snapshot} = trace;
            const require = (ok, context) => {if (!ok) throw new Error(context);};
            try {
                require(!keyAccepted && !inputAccepted, 'Recorder must forward cancellation unchanged');
                require(field.value === expected, 'The mounted composer must retain its complete input');
                require(records[0].phase === 'ready', 'Recorder must identify its start');
                require(records.every((r, i) => r.sequence === i + 1), 'Recorder sequence must be contiguous');
                require(records.some(r => r.phase === 'keypress' && r.composer), 'Record the character-event boundary');
                require(records.some(r => r.phase === 'prevent_default' && r.keyKind === 'character'), 'Record character-event cancellation');
                require(records.some(r => r.phase === 'prevent_default' && r.input === 'text'), 'Record beforeinput cancellation');
                require(records.some(r => r.phase === 'setter' && r.length === 32 && !r.exactExpected && !r.expectedPrefix), 'Do not equate length with exact input');
                require(records.some(r => r.phase === 'input' && r.length === 32 && r.exactExpected), 'Observe exact value before input handlers');
                require(records.some(r => r.phase === 'setter' && r.setterBefore === 32 && r.setterBeforeExact && r.length === 8 && !r.exactExpected && r.expectedPrefix), 'Identify an actual shortening setter');
                require(records.some(r => r.phase === 'setter' && r.setterBefore === 8 && r.length === 32 && r.exactExpected), 'Observe the composer restoring its complete stored draft');
                require(snapshot !== null && records.some(r => r.phase === 'settled' && r.length === snapshot.length && r.exactExpected === (snapshot === expected) && r.expectedPrefix === expected.startsWith(snapshot)), 'The microtask record must match the independently observed DOM value');
                require(records.some(r => r.phase === 'focusout' && r.composer), 'Observe composer focus loss');
                require(records.some(r => r.phase === 'keydown' && !r.composer), 'Observe keys routed outside the composer');
                for (const r of records) {
                    require(JSON.stringify(r).length < 1024, 'Recorder must fit the native message limit');
                    require(Number.isFinite(r.documentTime) && r.documentTime >= 0, 'Record a finite document timestamp');
                    require(Object.entries(r).every(([k,v]) => v === null || typeof v === 'number' || typeof v === 'boolean' || ['phase','input','keyKind'].includes(k)), 'Trace must contain only scalars and event classifications');
                    if (!r.composer) require(r.node === 0 && r.length === 0 && r.dataLength === 0 && r.exactExpected === null && r.matchesExpected === null, 'Never inspect another field value or key');
                }
                require(!JSON.stringify(records).includes(expected.slice(0, 8)), 'Trace must not contain input content');
            } finally {trace.restore();}
        "#).call1(&wasm_bindgen::JsValue::NULL, &trace);
        // The real input handler consumed all32 before the fixture shortened the
        // DOM value; its reactive projection correctly restores that full draft.
        assert_eq!(state.chat_input.get_untracked(), "a".repeat(32));
        drop(mount);
        container.remove();
        observation.unwrap();
    }

    #[wasm_bindgen_test]
    async fn usage_recovery_status_is_visible_in_the_composer() {
        let state = AppState::new();
        let agent = AgentRef {
            local_host_id: LocalHostId("host-1".to_owned()),
            agent_id: AgentId("agent-1".to_owned()),
        };
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: agent.local_host_id.clone(),
            agent_id: agent.agent_id.clone(),
        }));
        let container = make_container();
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        for (phase, text) in [
            (
                protocol::UsageLimitPausePhase::WaitingForQuota,
                "fresh usage below 50%",
            ),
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
                stats.insert(
                    agent.clone(),
                    protocol::AgentActivityStats {
                        usage_limit_pause: Some(protocol::UsageLimitPauseState {
                            resume_interrupted_turn: true,
                            compaction_failed: false,
                            phase,
                            resume_below_percent: 50,
                        }),
                        ..Default::default()
                    },
                );
            });
            next_tick().await;
            let visible = container.text_content().unwrap();
            assert!(visible.contains(text), "missing recovery status: {visible}");
            assert!(visible.contains("Cancel continuation"));
        }
        state.agent_activity_stats.update(|stats| {
            stats.get_mut(&agent).unwrap().usage_limit_pause = None;
        });
        next_tick().await;
        assert!(!container.text_content().unwrap().contains("Usage pause:"));
    }

    /// The regression test for the bug this whole model exists to kill.
    ///
    /// The composer used to be cleared *before* the send was awaited. A send
    /// that never settled therefore destroyed the user's text outright: it was
    /// gone from the composer, it was in no record, and no error ever ran. The
    /// message simply vanished.
    ///
    /// The contract now: on admission the text leaves the composer **and**
    /// lands in a record. Both, together. There is no observable state in which
    /// it exists in neither place.
    #[wasm_bindgen_test]
    async fn admission_moves_text_out_of_composer_and_into_a_record() {
        let state = AppState::new();
        let host = LocalHostId("host-1".to_owned());
        state.active_local_host_id.set(Some(host.clone()));
        state.set_chat_input("ship it".to_owned());

        let composer = Composer::new(&state);

        settle_submission(
            &state,
            composer,
            OutboundSubmission {
                origin: state.mint_submission_origin(),
                draft: crate::recovery::CapturedDraft::capture(&state, SubmissionTarget::NewChat),
                human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
                action: protocol::HumanInputAction::Send,
                local_host_id: host.clone(),
                target: SubmissionTarget::NewChat,
                text: "ship it".to_owned(),
                images: Vec::new(),
            },
            Ok(accepted(1)),
        );

        assert_eq!(
            state.chat_input.get_untracked(),
            "",
            "composer must be cleared once the text has a holder"
        );
        let held = state
            .pending_submissions
            .get_untracked()
            .get(&LocalSubmissionId(1))
            .cloned()
            .expect("the admitted text must be held in a recovery record");
        assert_eq!(
            held.text, "ship it",
            "the record must hold the exact text that left the composer"
        );
        assert_eq!(
            held.state,
            PendingSubmissionState::QueuedLocally,
            "an admitted submission is queued locally — never 'sent'"
        );
        assert_eq!(
            held.target,
            SubmissionTarget::NewChat,
            "a new chat has no agent, so the record must not claim one"
        );
        assert_eq!(
            composer.announcement.get_untracked(),
            QUEUED_ANNOUNCEMENT,
            "the move must be announced, so it is not silent for a screen reader"
        );
        assert!(
            !composer.is_busy(),
            "settling must release the in-flight latch, or the composer stays wedged"
        );
    }

    #[wasm_bindgen_test]
    async fn admission_moves_photos_into_the_recovery_record() {
        let state = AppState::new();
        let host = LocalHostId("host-1".to_owned());
        let composer = Composer::new(&state);
        composer.images.set(vec![PendingImage {
            name: "photo.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            data: "cGhvdG8=".to_owned(),
            compression: ImageCompressionState::NotApplicable,
        }]);
        let images = composer.image_payload().unwrap();

        settle_submission(
            &state,
            composer,
            OutboundSubmission {
                origin: state.mint_submission_origin(),
                draft: crate::recovery::CapturedDraft::capture(&state, SubmissionTarget::NewChat),
                human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
                action: protocol::HumanInputAction::Send,
                local_host_id: host,
                target: SubmissionTarget::NewChat,
                text: String::new(),
                images,
            },
            Ok(accepted(2)),
        );

        assert!(
            composer.images.get_untracked().is_empty(),
            "admitted photos must leave the composer"
        );
        let held = state
            .pending_submissions
            .get_untracked()
            .get(&LocalSubmissionId(2))
            .cloned()
            .expect("an admitted photo must have a recovery record");
        assert_eq!(held.images.len(), 1);
        assert_eq!(held.images[0].media_type, "image/jpeg");
        assert_eq!(held.images[0].data, "cGhvdG8=");
    }

    /// A rejected submission never left the composer, so there is nothing to
    /// restore — and nothing to hold. The user sees their text still sitting
    /// there, plus the exact reason it did not go.
    #[wasm_bindgen_test]
    async fn rejection_leaves_the_composer_untouched_and_holds_nothing() {
        let state = AppState::new();
        let host = LocalHostId("host-1".to_owned());
        state.active_local_host_id.set(Some(host.clone()));
        state.set_chat_input("ship it".to_owned());

        let composer = Composer::new(&state);

        settle_submission(
            &state,
            composer,
            OutboundSubmission {
                origin: state.mint_submission_origin(),
                draft: crate::recovery::CapturedDraft::capture(&state, SubmissionTarget::NewChat),
                human_input_id: protocol::HumanInputId(uuid::Uuid::new_v4().to_string()),
                action: protocol::HumanInputAction::Send,
                local_host_id: host,
                target: SubmissionTarget::NewChat,
                text: "ship it".to_owned(),
                images: Vec::new(),
            },
            Err(SendFrameError::Rejected(SendRejected::NotConnected)),
        );

        assert_eq!(
            state.chat_input.get_untracked(),
            "ship it",
            "a rejected send must leave the user's text exactly where it was"
        );
        assert!(
            state.pending_submissions.get_untracked().is_empty(),
            "a rejected send was never admitted, so nothing may be held for it"
        );
        let surfaced = state
            .mobile_shell_error
            .get_untracked()
            .expect("the admission failure must be surfaced, not swallowed");
        assert!(
            surfaced
                .message
                .contains(&SendRejected::NotConnected.to_string()),
            "the exact admission error must be shown, got: {}",
            surfaced.message
        );
    }

    fn make_container() -> HtmlElement {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        container.dyn_into::<HtmlElement>().unwrap()
    }

    fn is_perceivably_visible(element: &web_sys::Element) -> bool {
        let rect = element.get_bounding_client_rect();
        let display = web_sys::window()
            .unwrap()
            .get_computed_style(element)
            .unwrap()
            .unwrap()
            .get_property_value("display")
            .unwrap();
        display != "none" && rect.width() > 0.0 && rect.height() > 0.0
    }

    struct StalledAnimationFrames {
        original: wasm_bindgen::JsValue,
    }

    impl Drop for StalledAnimationFrames {
        fn drop(&mut self) {
            let window = web_sys::window().unwrap();
            js_sys::Reflect::set(
                window.as_ref(),
                &wasm_bindgen::JsValue::from_str("requestAnimationFrame"),
                &self.original,
            )
            .unwrap();
        }
    }

    fn stall_animation_frames() -> StalledAnimationFrames {
        let window = web_sys::window().unwrap();
        let property = wasm_bindgen::JsValue::from_str("requestAnimationFrame");
        let original = js_sys::Reflect::get(window.as_ref(), &property).unwrap();
        let stalled = js_sys::Function::new_with_args("_callback", "return 1;");
        js_sys::Reflect::set(window.as_ref(), &property, stalled.as_ref()).unwrap();
        StalledAnimationFrames { original }
    }

    fn reveal_editor_on_next_task(editor: &HtmlElement) {
        editor.style().set_property("display", "none").unwrap();
        let editor = editor.clone();
        let callback = Closure::once_into_js(move || {
            editor.style().remove_property("display").unwrap();
        });
        web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), 0)
            .unwrap();
    }

    fn set_queued_editor_value(editor: &web_sys::HtmlTextAreaElement, value: &str) {
        editor.set_value(value);
        editor
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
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

    /// The single send control exposes its menu without submitting the draft.
    async fn open_menu(container: &HtmlElement) {
        dispatch_keydown(&primary(container), "ArrowDown", false, false);
        next_tick().await;
    }

    fn primary(container: &HtmlElement) -> web_sys::Element {
        container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .expect("primary button must be present")
    }

    fn menu_trigger(container: &HtmlElement) -> web_sys::Element {
        primary(container)
    }

    fn menu_item_texts(container: &HtmlElement) -> Vec<String> {
        let nodes = container.query_selector_all("[role='menuitem']").unwrap();
        (0..nodes.length())
            .filter_map(|i| nodes.item(i))
            .map(|n| n.text_content().unwrap_or_default().trim().to_owned())
            .collect()
    }

    /// Dispatch a real `keydown` on `target`. The composer's Cmd/Ctrl+Enter send
    /// runs off this event and is not gated by the button's `disabled`
    /// attribute, so it is the send path a fatal guard actually has to stop.
    fn dispatch_keydown(target: &web_sys::Element, key: &str, meta: bool, ctrl: bool) -> bool {
        // Constructed through `Reflect` rather than `KeyboardEventInit`, mirroring
        // the desktop composer's helper: it does not depend on which init-dict
        // setters the pinned web-sys exposes.
        let init = js_sys::Object::new();
        js_sys::Reflect::set(&init, &"key".into(), &key.into()).unwrap();
        js_sys::Reflect::set(
            &init,
            &"metaKey".into(),
            &wasm_bindgen::JsValue::from_bool(meta),
        )
        .unwrap();
        js_sys::Reflect::set(
            &init,
            &"ctrlKey".into(),
            &wasm_bindgen::JsValue::from_bool(ctrl),
        )
        .unwrap();
        js_sys::Reflect::set(&init, &"bubbles".into(), &wasm_bindgen::JsValue::TRUE).unwrap();
        js_sys::Reflect::set(&init, &"cancelable".into(), &wasm_bindgen::JsValue::TRUE).unwrap();
        let ctor = js_sys::Reflect::get(&js_sys::global(), &"KeyboardEvent".into()).unwrap();
        let ctor: js_sys::Function = ctor.unchecked_into();
        let args = js_sys::Array::of2(&"keydown".into(), &init);
        let event = js_sys::Reflect::construct(&ctor, &args).unwrap();
        let event: web_sys::Event = event.unchecked_into();
        target.dispatch_event(&event).unwrap()
    }

    #[wasm_bindgen_test]
    async fn slash_menu_completes_a_typed_command_prefix() {
        let container = make_container();
        let host = LocalHostId("host-1".to_owned());
        let agent_id = AgentId("agent-1".to_owned());
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        state.agents.set(vec![AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
            name: "Agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: Some(SessionId("sess-1".to_owned())),
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }]);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
        }));
        let command =
            |name: &str, description: Option<&str>, hint: Option<&str>| protocol::SlashCommand {
                name: name.to_owned(),
                description: description.map(str::to_owned),
                input_hint: hint.map(str::to_owned),
            };
        state.slash_commands.update(|map| {
            map.insert(
                AgentRef {
                    local_host_id: host.clone(),
                    agent_id: agent_id.clone(),
                },
                protocol::SlashCommandCatalog {
                    commands: vec![
                        command("compact", Some("Summarize the conversation"), Some("focus")),
                        command("context", None, None),
                        command("review", None, None),
                    ],
                },
            );
        });
        let state_for_mount = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(state_for_mount);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let menu = |container: &HtmlElement| {
            container
                .query_selector("[data-mobile-test='chat-slash-menu']")
                .unwrap()
        };
        let option_names = |container: &HtmlElement| -> Vec<String> {
            let nodes = container
                .query_selector_all("[data-mobile-test='chat-slash-option'] .chat-slash-name")
                .unwrap();
            (0..nodes.length())
                .filter_map(|i| nodes.item(i))
                .map(|node| node.text_content().unwrap_or_default().trim().to_owned())
                .collect()
        };
        assert!(menu(&container).is_none(), "an empty draft offers nothing");

        type_text(&container, "/co");
        next_tick().await;
        assert_eq!(option_names(&container), ["/compact", "/context"]);
        let first = container
            .query_selector("[data-mobile-test='chat-slash-option']")
            .unwrap()
            .expect("first completion");
        let first_text = first.text_content().unwrap_or_default();
        assert!(
            first_text.contains("focus") && first_text.contains("Summarize the conversation"),
            "hint and description must be visible, got {first_text:?}"
        );

        let second: HtmlElement = container
            .query_selector_all("[data-mobile-test='chat-slash-option']")
            .unwrap()
            .item(1)
            .expect("second completion")
            .dyn_into()
            .unwrap();
        second.click();
        next_tick().await;
        assert_eq!(state.chat_input.get_untracked(), "/context ");
        let field: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(
            field.value(),
            "/context ",
            "the completed draft reaches the field"
        );
        assert!(
            menu(&container).is_none(),
            "the completed draft has a trailing space, so nothing is offered"
        );

        type_text(&container, "/compact focus");
        next_tick().await;
        assert!(menu(&container).is_none(), "arguments close the menu");
        type_text(&container, "see /compact");
        next_tick().await;
        assert!(
            menu(&container).is_none(),
            "a slash inside prose is not a command"
        );
    }

    fn type_text(container: &HtmlElement, text: &str) {
        let input: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value(text);
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
    }

    /// The real stylesheet, so geometry assertions measure what users see.
    const PROD_STYLES: &str = concat!(
        include_str!("../../vendor/web-shell/shell.css"),
        include_str!("../../styles.css")
    );

    fn ensure_styles_loaded() {
        let document = web_sys::window().unwrap().document().unwrap();
        if document.get_element_by_id("prod-styles").is_some() {
            return;
        }
        let style = document.create_element("style").unwrap();
        style.set_id("prod-styles");
        style.set_text_content(Some(PROD_STYLES));
        document.head().unwrap().append_child(&style).unwrap();
    }

    fn rect(element: &web_sys::Element) -> web_sys::DomRect {
        element.get_bounding_client_rect()
    }

    /// The paperclip stays left of the draft; speech lives in the hold menu.
    /// A live voice session stays above the capsule without overlapping it.
    #[wasm_bindgen_test]
    async fn voice_controls_live_inside_the_composer() {
        ensure_styles_loaded();
        let container = make_container();
        let state = mount_new_chat(&container);
        let host = LocalHostId("host-1".to_owned());
        let mut settings = settings_model::HostSettings::default();
        settings.voice.dictation_enabled = true;
        state.host_settings_by_host.update(|map| {
            map.insert(host.clone(), settings);
        });
        state.voice_capabilities_by_host.update(|caps| {
            caps.insert(
                host,
                protocol::VoiceCapabilitiesPayload::for_connection(false, true, false),
            );
        });
        next_tick().await;

        let capsule = container
            .query_selector("[data-mobile-test='chat-input-capsule']")
            .unwrap()
            .expect("the composer capsule renders");
        let attach = capsule
            .query_selector("[data-mobile-test='chat-add-photo']")
            .unwrap()
            .expect("visible paperclip left of the draft");
        let attach_box = rect(&attach);
        assert_eq!(attach_box.width(), 44.0);
        assert_eq!(attach_box.height(), 44.0);
        let field_box = rect(&capsule.query_selector("textarea").unwrap().unwrap());
        assert!(
            attach_box.right() <= field_box.left(),
            "paperclip precedes the draft"
        );
        assert_eq!(
            attach.get_attribute("aria-label").as_deref(),
            Some("Attach image")
        );
        let icon = attach.query_selector("svg").unwrap().unwrap();
        assert_eq!(rect(&icon).width(), 24.0);
        assert_eq!(rect(&icon).height(), 24.0);
        js_sys::Function::new_with_args("root", r#"
            const picker = root.querySelector('input[type=file]');
            root.pickerClicks = 0;
            picker.addEventListener('click', event => {
                event.preventDefault();
                root.pickerClicks++;
            });
            root.querySelector('[data-mobile-test=chat-add-photo]').click();
            if (root.pickerClicks !== 1) throw new Error('Paperclip did not activate the existing picker');
        "#).call1(&wasm_bindgen::JsValue::NULL, &container).unwrap();
        assert_eq!(
            capsule.query_selector_all("button").unwrap().length(),
            2,
            "the composer has a paperclip and one Send/Cancel button, without a caret"
        );
        let split = container
            .query_selector("[data-mobile-test='chat-send-split']")
            .unwrap()
            .expect("send split");
        assert!(
            rect(&split).width() <= 110.0,
            "the single send control must preserve textarea width, got {}px",
            rect(&split).width()
        );
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .expect("the draft field renders");
        let send = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .expect("the send action renders");
        let field_box = rect(&field);
        let send_box = rect(&send);
        assert!(
            (field_box.height() - send_box.height()).abs() < 1.0,
            "an empty draft field and the send action are one control height, got {}px vs {}px",
            field_box.height(),
            send_box.height()
        );
        let field_mid = field_box.top() + field_box.height() / 2.0;
        let send_mid = send_box.top() + send_box.height() / 2.0;
        assert!(
            (field_mid - send_mid).abs() < 1.0,
            "the draft line sits on the send label's midline, got {field_mid} vs {send_mid}"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-add-photo']")
                .unwrap()
                .is_some(),
            "the attachment action is visible without opening Send actions"
        );
        assert!(
            container
                .query_selector("[data-test='mobile-voice-mode-dictation']")
                .unwrap()
                .is_none(),
            "speech actions must not clutter the closed composer"
        );

        // Advance the product's hold timer explicitly; never wait on wall time.
        struct HoldClock;
        impl Drop for HoldClock {
            fn drop(&mut self) {
                js_sys::eval("window.setTimeout = window.__holdClock.set; window.clearTimeout = window.__holdClock.clear; delete window.__holdClock;").unwrap();
            }
        }
        js_sys::eval(r#"
            window.__holdClock = { set: window.setTimeout, clear: window.clearTimeout, fire: null };
            window.setTimeout = function(callback, delay, ...args) {
                if (delay !== 450) return window.__holdClock.set.call(this, callback, delay, ...args);
                window.__holdClock.fire = () => { window.__holdClock.fire = null; callback(...args); };
                return 2147483646;
            };
            window.clearTimeout = function(id) {
                if (id === 2147483646) window.__holdClock.fire = null;
                else window.__holdClock.clear.call(this, id);
            };
        "#).unwrap();
        let clock = HoldClock;
        let pointer = |name| web_sys::PointerEvent::new(name).unwrap();
        send.dispatch_event(&pointer("pointerdown")).unwrap();
        send.dispatch_event(&pointer("pointercancel")).unwrap();
        assert!(
            js_sys::eval("window.__holdClock.fire === null")
                .unwrap()
                .as_bool()
                .unwrap(),
            "a canceled press must discard the pending menu"
        );
        send.dispatch_event(&pointer("pointerdown")).unwrap();
        js_sys::eval("window.__holdClock.fire()").unwrap();
        next_tick().await;
        send.dispatch_event(&pointer("pointerup")).unwrap();
        send.unchecked_ref::<HtmlElement>().click();
        next_tick().await;
        assert!(state.chat_input.get_untracked().is_empty());
        drop(clock);

        let _menu = container
            .query_selector("[data-mobile-test='chat-send-menu']")
            .unwrap()
            .expect("the shared send menu opens");
        assert!(
            container
                .query_selector(
                    "[data-mobile-test='chat-send-menu'] [data-mobile-test='chat-add-photo']"
                )
                .unwrap()
                .is_none(),
            "Send actions must not duplicate the visible paperclip"
        );
        let photo = container
            .query_selector("[data-mobile-test='chat-add-photo']")
            .unwrap()
            .expect("paperclip stays outside the send menu");
        let dictation = container
            .query_selector("[data-test='mobile-voice-mode-dictation']")
            .unwrap()
            .expect("dictation moves into the send menu");
        assert!(
            photo
                .closest("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none()
                && dictation
                    .closest("[data-mobile-test='chat-send-menu']")
                    .unwrap()
                    .is_some(),
            "photos stay in the capsule while speech stays in the long-press menu"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='voice-session-bar']")
                .unwrap()
                .is_none(),
            "no session strip while idle"
        );

        state.voice_ui.set(crate::voice::MobileVoiceState::Failed(
            "microphone unavailable".to_owned(),
        ));
        next_tick().await;
        let bar = container
            .query_selector("[data-mobile-test='voice-session-bar']")
            .unwrap()
            .expect("a voice session renders its strip in the composer");
        let capsule_rect = rect(&capsule);
        let bar_rect = rect(&bar);
        assert!(
            bar_rect.width() > 0.0 && bar_rect.bottom() <= capsule_rect.top() + 0.5,
            "the session strip sits above the capsule instead of covering it, got strip bottom {} vs capsule top {}",
            bar_rect.bottom(),
            capsule_rect.top()
        );
        assert!(
            (bar_rect.left() - capsule_rect.left()).abs() < 1.0
                && (bar_rect.right() - capsule_rect.right()).abs() < 1.0,
            "the session strip spans the composer width"
        );
        assert!(
            bar.text_content()
                .unwrap()
                .contains("microphone unavailable"),
            "the failure reason is visible"
        );
        assert!(
            container
                .query_selector("[data-test='mobile-voice-mode-dictation']")
                .unwrap()
                .is_none(),
            "speech actions yield to the session strip while a session is open"
        );

        container
            .query_selector("button[aria-label='Dismiss voice error']")
            .unwrap()
            .expect("a failed session offers Dismiss")
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='voice-session-bar']")
                .unwrap()
                .is_none(),
            "Dismiss closes the strip"
        );
        // An empty action menu closes while the voice strip owns the controls.
        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-test='mobile-voice-mode-dictation']")
                .unwrap()
                .is_some(),
            "Dismiss returns speech to the shared menu"
        );
    }

    /// Mount a composer in new-chat mode (no active agent) on a connected host.
    fn mount_new_chat(container: &HtmlElement) -> AppState {
        let handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle_for_mount = handle.clone();
        let h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let host = LocalHostId("host-1".to_owned());
            state.active_local_host_id.set(Some(host.clone()));
            state.host_streams.update(|m| {
                m.insert(host, StreamPath("/host/h1".to_owned()));
            });
            // The backend override is all `spawn_new_chat` needs to pick a
            // backend, so the test does not have to fabricate host settings.
            state.draft_backend_override.set(Some(BackendKind::Claude));
            *handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <ChatInput /> }
        });
        std::mem::forget(h);
        handle.borrow().as_ref().unwrap().clone()
    }

    #[wasm_bindgen_test]
    async fn new_chat_can_choose_backend_and_custom_agent() {
        let send_guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle_for_mount = handle.clone();
        let h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let host = LocalHostId("host-1".to_owned());
            state.active_local_host_id.set(Some(host.clone()));
            state.host_settings_by_host.update(|settings| {
                settings.insert(
                    host.clone(),
                    HostSettings {
                        workbenches: Default::default(),
                        review: Default::default(),
                        self_improvement: Default::default(),
                        enabled_backends: vec![
                            BackendKind::Codex,
                            BackendKind::Claude,
                            BackendKind::Kiro,
                            BackendKind::Antigravity,
                            BackendKind::Hermes,
                            BackendKind::Grok,
                            BackendKind::Opencode,
                            BackendKind::Muse,
                        ],
                        default_backend: Some(BackendKind::Codex),
                        ..HostSettings::default()
                    },
                );
            });
            state.custom_agents_by_host.update(|agents| {
                agents.entry(host.clone()).or_default().insert(
                    CustomAgentId("reviewer".to_owned()),
                    CustomAgent {
                        hidden: false,
                        id: CustomAgentId("reviewer".to_owned()),
                        name: "Reviewer".to_owned(),
                        description: "Review changes before they ship.".to_owned(),
                        instructions: None,
                        skill_ids: Vec::new(),
                        mcp_server_ids: Vec::new(),
                    },
                );
            });
            state.custom_agents_by_host.update(|agents| {
                let mut help = agents[&host][&CustomAgentId("reviewer".to_owned())].clone();
                help.id = CustomAgentId("tyde-help".to_owned());
                help.name = "My setup guide".to_owned();
                help.description = "Hands-on setup".to_owned();
                agents.get_mut(&host).unwrap().insert(help.id.clone(), help);
            });
            state.launch_profile_catalog_by_host.update(|catalogs| {
                catalogs.insert(
                    host.clone(),
                    protocol::LaunchProfileCatalog {
                        home_custom_agent_id: Some(CustomAgentId("tyde-help".to_owned())),
                        ..Default::default()
                    },
                );
            });
            state.host_streams.update(|streams| {
                streams.insert(host, StreamPath("/host/home-help".to_owned()));
            });
            *handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <crate::components::chat_view::ChatView /> }
        });
        std::mem::forget(h);
        next_tick().await;

        container
            .query_selector("[data-mobile-test='chat-more']")
            .unwrap()
            .unwrap()
            .unchecked_ref::<HtmlElement>()
            .click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-menu-rename']")
                .unwrap()
                .is_none()
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-menu-close']")
                .unwrap()
                .is_none()
        );
        container
            .query_selector("[data-mobile-test='chat-menu-send-actions']")
            .unwrap()
            .unwrap()
            .unchecked_ref::<HtmlElement>()
            .click();
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-add-photo']")
                .unwrap()
                .is_some(),
            "empty draft chats expose composer utilities through More without holding a disabled action"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-backdrop']")
                .unwrap()
                .is_none(),
            "the paperclip no longer creates an otherwise empty Send popup"
        );
        let backend: web_sys::HtmlSelectElement = container
            .query_selector("[data-mobile-test='new-chat-backend']")
            .unwrap()
            .expect("backend selector")
            .dyn_into()
            .unwrap();
        assert!(
            backend.text_content().unwrap_or_default().contains("Codex")
                && backend
                    .text_content()
                    .unwrap_or_default()
                    .contains("Claude"),
            "every enabled backend should be offered"
        );
        let state = handle.borrow().as_ref().unwrap().clone();
        for (value, label, expected) in [
            ("codex", "Codex", Some(BackendKind::Codex)),
            ("kiro", "Kiro", Some(BackendKind::Kiro)),
            ("antigravity", "Antigravity", Some(BackendKind::Antigravity)),
            ("hermes", "Hermes", Some(BackendKind::Hermes)),
            ("grok", "Grok", Some(BackendKind::Grok)),
            ("opencode", "OpenCode", Some(BackendKind::Opencode)),
            ("muse", "Muse", Some(BackendKind::Muse)),
            ("", "Host default (Codex)", None),
        ] {
            backend.set_value(value);
            backend
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            next_tick().await;
            assert_eq!(
                state.draft_backend_override.get_untracked(),
                expected,
                "choosing {label} must preserve the backend override"
            );
            assert_eq!(backend.value(), value, "{label} must remain selected");
            let selected = backend.query_selector("option:checked").unwrap().unwrap();
            assert_eq!(selected.text_content().unwrap_or_default(), label);
        }
        crate::components::test_styles::ensure_styles_loaded();
        container.set_class_name("mobile-app tws-shell");
        container
            .style()
            .set_css_text("width:386px;height:700px;position:relative");
        state.host_settings_by_host.update(|settings| {
            settings
                .get_mut(&LocalHostId("host-1".into()))
                .unwrap()
                .default_backend = Some(BackendKind::Claude);
        });
        next_tick().await;
        let window = web_sys::window().unwrap();
        let style = |element: &web_sys::Element, property: &str| {
            window
                .get_computed_style(element)
                .unwrap()
                .unwrap()
                .get_property_value(property)
                .unwrap()
        };
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap();
        let capsule = container
            .query_selector("[data-mobile-test='chat-input-capsule']")
            .unwrap()
            .unwrap();
        // More-menu dismissal restores Send focus; measure the genuinely unfocused baseline.
        menu_trigger(&container)
            .unchecked_ref::<HtmlElement>()
            .blur()
            .unwrap();
        next_tick().await;
        let unfocused_capsule = style(&capsule, "box-shadow");
        let browser_font = style(&backend, "font-size");
        let browser_family = style(&backend, "font-family");
        field.unchecked_ref::<HtmlElement>().focus().unwrap();
        next_tick().await;
        let browser_outline = (
            style(&field, "outline-style"),
            style(&field, "outline-width"),
        );
        container.set_attribute("data-native-host", "").unwrap();
        next_tick().await;
        let mut visual_failures = Vec::new();
        for width in [320, 386, 820] {
            container
                .style()
                .set_property("width", &format!("{width}px"))
                .unwrap();
            next_tick().await;
            let text = backend
                .query_selector("option:checked")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap();
            let probe = window
                .document()
                .unwrap()
                .create_element("span")
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap();
            probe.set_text_content(Some(&text));
            probe
                .style()
                .set_css_text("position:absolute;white-space:pre;visibility:hidden");
            for property in [
                "font-family",
                "font-size",
                "font-weight",
                "font-style",
                "letter-spacing",
            ] {
                probe
                    .style()
                    .set_property(property, &style(&backend, property))
                    .unwrap();
            }
            container.append_child(&probe).unwrap();
            let padding = |property: &str| {
                style(&backend, property)
                    .trim_end_matches("px")
                    .parse::<f64>()
                    .unwrap()
            };
            let available = f64::from(backend.client_width())
                - padding("padding-left")
                - padding("padding-right");
            if rect(&probe).width() > available {
                visual_failures.push(format!(
                    "Native backend text is clipped at {width}px: text={}, available={available}",
                    rect(&probe).width()
                ));
            }
            if style(&backend, "font-size") != browser_font
                || style(&backend, "font-family") != browser_family
            {
                visual_failures
                    .push("Native backend must retain the existing theme font and size".into());
            }
            probe.remove();
        }
        let native_outline = (
            style(&field, "outline-style"),
            style(&field, "outline-width"),
        );
        web_sys::console::log_1(
            &format!(
                "native_composer_focus outline_style={} outline_width={} browser_style={} browser_width={}",
                native_outline.0, native_outline.1, browser_outline.0, browser_outline.1
            ).into(),
        );
        // CSS UI4/WPT outline-009: width no longer computes to zero for style none.
        if native_outline.0 != "none" {
            visual_failures.push(
                "Native editing must not draw a second outline inside the focused capsule".into(),
            );
        }
        if style(&capsule, "box-shadow") == unfocused_capsule {
            visual_failures
                .push("Native editing must retain a visible capsule focus treatment".into());
        }
        menu_trigger(&container)
            .unchecked_ref::<HtmlElement>()
            .focus()
            .unwrap();
        next_tick().await;
        if style(&menu_trigger(&container), "outline-style") == "none"
            || style(&menu_trigger(&container), "outline-width") == "0px"
            || style(&capsule, "box-shadow") != unfocused_capsule
        {
            visual_failures.push(
                "Keyboard-focused send actions need their own indicator, not a second capsule ring"
                    .into(),
            );
        }
        container.remove_attribute("data-native-host").unwrap();
        field.unchecked_ref::<HtmlElement>().focus().unwrap();
        next_tick().await;
        if (
            style(&field, "outline-style"),
            style(&field, "outline-width"),
        ) != browser_outline
        {
            visual_failures
                .push("Native focus styling must not change browser focus styling".into());
        }
        container.remove_attribute("class").unwrap();
        container.remove_attribute("style").unwrap();
        state.host_settings_by_host.update(|settings| {
            settings
                .get_mut(&LocalHostId("host-1".into()))
                .unwrap()
                .default_backend = Some(BackendKind::Codex);
        });
        assert!(visual_failures.is_empty(), "{}", visual_failures.join("; "));

        backend.set_value("claude");
        backend
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();

        let agent: web_sys::HtmlSelectElement = container
            .query_selector("[data-mobile-test='new-chat-agent']")
            .unwrap()
            .expect("agent selector")
            .dyn_into()
            .unwrap();
        assert!(
            agent
                .text_content()
                .unwrap_or_default()
                .contains("Reviewer"),
            "custom agents should be offered by name"
        );
        assert_eq!(
            agent.value(),
            "tyde-help",
            "Home projects the server's preset, including its customized label"
        );
        assert!(
            agent
                .query_selector("option:checked")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap()
                .contains("My setup guide")
        );
        let set_hidden = |hidden| {
            state.custom_agents_by_host.update(|hosts| {
                hosts
                    .get_mut(&LocalHostId("host-1".into()))
                    .unwrap()
                    .get_mut(&CustomAgentId("reviewer".into()))
                    .unwrap()
                    .hidden = hidden;
            })
        };
        set_hidden(true);
        next_tick().await;
        assert!(
            agent
                .query_selector("option[value=reviewer]")
                .unwrap()
                .is_none()
        );
        set_hidden(false);
        next_tick().await;
        assert!(
            agent
                .query_selector("option[value=reviewer]")
                .unwrap()
                .is_some()
        );
        state
            .draft_custom_agent_id
            .set(Some(CustomAgentId("reviewer".into())));
        next_tick().await;
        set_hidden(true);
        next_tick().await;
        assert_eq!(
            agent.value(),
            "reviewer",
            "hiding preserves the chosen template"
        );
        assert!(
            agent
                .query_selector("option[value=reviewer][hidden]")
                .unwrap()
                .is_some()
        );
        set_hidden(false);
        next_tick().await;
        agent.set_value("tyde-default");
        agent
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(agent.value(), "tyde-default");
        assert_eq!(
            state.draft_custom_agent_id.get_untracked(),
            Some(CustomAgentId("tyde-default".to_owned()))
        );
        state.draft_custom_agent_id.set(None);
        state
            .active_project
            .set(Some(crate::state::ActiveProjectRef {
                local_host_id: LocalHostId("host-1".to_owned()),
                project_id: protocol::ProjectId("project".to_owned()),
            }));
        next_tick().await;
        assert_eq!(agent.value(), "tyde-default", "Project chats keep Default");
        state.custom_agents_by_host.update(|hosts| {
            let agents = hosts.get_mut(&LocalHostId("host-1".into())).unwrap();
            let mut default = agents[&CustomAgentId("reviewer".into())].clone();
            default.id = CustomAgentId("tyde-default".into());
            default.hidden = true;
            default.name = "Default agent".into();
            agents.insert(default.id.clone(), default);
        });
        next_tick().await;
        assert_eq!(
            agent.value(),
            "tyde-default",
            "hidden implicit default remains selected"
        );
        assert!(
            agent
                .query_selector("option[value=tyde-default][hidden]")
                .unwrap()
                .is_some()
        );
        state.custom_agents_by_host.update(|hosts| {
            hosts
                .get_mut(&LocalHostId("host-1".into()))
                .unwrap()
                .get_mut(&CustomAgentId("tyde-default".into()))
                .unwrap()
                .hidden = false
        });
        next_tick().await;

        state.active_project.set(None);
        next_tick().await;
        assert_eq!(
            agent.value(),
            "tyde-help",
            "An unspecified Home choice returns to Help"
        );
        agent.set_value("reviewer");
        agent
            .dispatch_event(&web_sys::Event::new("change").unwrap())
            .unwrap();
        next_tick().await;

        let state = handle.borrow().as_ref().unwrap().clone();
        assert_eq!(
            state.draft_backend_override.get_untracked(),
            Some(BackendKind::Claude)
        );
        assert_eq!(
            state.draft_custom_agent_id.get_untracked(),
            Some(CustomAgentId("reviewer".to_owned()))
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Review changes before they ship."),
            "the chosen agent's description should explain the selection"
        );
        type_text(&container, "Bounded question");
        next_tick().await;
        primary(&container).unchecked_ref::<HtmlElement>().click();
        next_tick().await;
        next_tick().await;
        let frames: Vec<serde_json::Value> = crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let spawn = frames
            .iter()
            .find(|f| f["kind"] == "spawn_agent")
            .expect("human chat launch");
        assert_eq!(spawn["payload"]["launch_context"], "human_chat");
        assert_eq!(spawn["payload"]["custom_agent_id"], "reviewer");
        drop(send_guard);
    }

    #[wasm_bindgen_test]
    async fn host_default_profile_applies_unless_backend_is_picked() {
        for (explicit, edited) in [(false, false), (true, false), (false, true)] {
            let send_guard = crate::bridge::test_capture_sends();
            let container = make_container();
            let state = AppState::new();
            let host = LocalHostId("host-default-profile".to_owned());
            state.active_local_host_id.set(Some(host.clone()));
            state.host_streams.update(|streams| {
                streams.insert(host.clone(), StreamPath("/host/default-profile".to_owned()));
            });
            state.host_settings_by_host.update(|settings| {
                settings.insert(
                    host,
                    HostSettings {
                        workbenches: Default::default(),
                        enabled_backends: vec![BackendKind::Codex, BackendKind::Claude],
                        default_backend: Some(BackendKind::Codex),
                        default_launch_profile_id: Some(protocol::LaunchProfileId(
                            "focus".to_owned(),
                        )),
                        ..HostSettings::default()
                    },
                );
            });
            let schema = |backend_kind| protocol::SessionSettingsSchema {
                backend_kind,
                model_resolutions: Default::default(),
                fields: vec![protocol::SessionSettingField {
                    key: "model".to_owned(),
                    label: "Model".to_owned(),
                    description: None,
                    field_type: protocol::SessionSettingFieldType::Select {
                        options: vec![
                            protocol::SelectOption {
                                value: "focused".to_owned(),
                                label: "Focused model".to_owned(),
                            },
                            protocol::SelectOption {
                                value: "other".to_owned(),
                                label: "Other model".to_owned(),
                            },
                        ],
                        default: None,
                        nullable: true,
                    },
                    use_slider: false,
                    select_options_by_setting: None,
                }],
            };
            state.session_schemas_by_host.update(|schemas| {
                schemas.insert(
                    LocalHostId("host-default-profile".to_owned()),
                    [
                        (
                            BackendKind::Codex,
                            protocol::SessionSchemaEntry::Ready {
                                schema: schema(BackendKind::Codex),
                            },
                        ),
                        (
                            BackendKind::Claude,
                            protocol::SessionSchemaEntry::Ready {
                                schema: schema(BackendKind::Claude),
                            },
                        ),
                    ]
                    .into_iter()
                    .collect(),
                );
            });
            crate::dispatch::reset_inbound_seq_for_host(&LocalHostId(
                "host-default-profile".to_owned(),
            ));
            let profile = protocol::LaunchProfile {
                id: protocol::LaunchProfileId("focus".to_owned()),
                kind: protocol::LaunchProfileKind::Custom,
                label: "Focus".to_owned(),
                description: None,
                backend_kind: BackendKind::Codex,
                session_settings: protocol::SessionSettingsValues(
                    [(
                        "model".to_owned(),
                        protocol::SessionSettingValue::String("focused".to_owned()),
                    )]
                    .into_iter()
                    .collect(),
                ),
            };
            crate::dispatch::dispatch_envelope(
                &state,
                &LocalHostId("host-default-profile".to_owned()),
                protocol::Envelope::from_payload(
                    StreamPath("/host/default-profile".to_owned()),
                    protocol::FrameKind::LaunchProfileCatalogNotify,
                    0,
                    &protocol::LaunchProfileCatalogPayload {
                        catalog: protocol::LaunchProfileCatalog {
                            home_custom_agent_id: None,
                            entries: vec![protocol::LaunchProfileEntry::Ready { profile }],
                            default_profile_id: Some(protocol::LaunchProfileId("focus".to_owned())),
                            custom_profile_schemas: vec![protocol::LaunchProfileSessionSchema {
                                launch_profile_id: protocol::LaunchProfileId("focus".to_owned()),
                                schema: protocol::SessionSchemaEntry::Ready {
                                    schema: schema(BackendKind::Codex),
                                },
                            }],
                        },
                    },
                )
                .expect("server catalog notification"),
            );
            let mounted_state = state.clone();
            let handle = mount_to(container.clone(), move || {
                provide_context(mounted_state);
                view! { <crate::components::chat_view::ChatView /> <crate::components::session_settings::SessionSettingsSheet /> }
            });
            next_tick().await;
            let backend = container
                .query_selector("[data-mobile-test='new-chat-backend']")
                .unwrap()
                .expect("new chat backend dropdown")
                .dyn_into::<web_sys::HtmlSelectElement>()
                .unwrap();
            backend.set_value(if explicit { "claude" } else { "" });
            backend
                .dispatch_event(&web_sys::Event::new("change").unwrap())
                .unwrap();
            next_tick().await;
            let settings_button = container
                .query_selector("[data-mobile-test='new-chat-session-settings']")
                .unwrap()
                .expect("settings preview")
                .dyn_into::<HtmlElement>()
                .unwrap();
            if explicit {
                assert!(
                    settings_button
                        .text_content()
                        .unwrap_or_default()
                        .contains("Backend defaults")
                );
            } else {
                assert!(
                    settings_button
                        .text_content()
                        .unwrap_or_default()
                        .contains("Model: Focused model"),
                    "the preview must describe the saved profile, not backend defaults"
                );
            }
            settings_button.click();
            next_tick().await;
            let model = container
                .query_selector("[data-mobile-test='session-setting-model']")
                .unwrap()
                .expect("real model control")
                .dyn_into::<web_sys::HtmlSelectElement>()
                .unwrap();
            assert_eq!(model.value(), if explicit { "" } else { "focused" });
            if edited {
                model.set_value("other");
                model
                    .dispatch_event(&web_sys::Event::new("change").unwrap())
                    .unwrap();
                next_tick().await;
            }

            container
                .query_selector("[data-mobile-test='session-settings-done']")
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
            if edited {
                assert!(
                    settings_button
                        .text_content()
                        .unwrap_or_default()
                        .contains("Model: Other model")
                );
            }
            type_text(&container, "hello");
            next_tick().await;
            primary(&container).unchecked_ref::<HtmlElement>().click();
            next_tick().await;
            next_tick().await;
            let frames: Vec<serde_json::Value> = crate::bridge::test_sent_lines()
                .iter()
                .map(|line| serde_json::from_str(line).expect("sent frame"))
                .collect();
            let frame = frames
                .iter()
                .find(|frame| frame["kind"] == "spawn_agent")
                .expect("Send starts a new chat");
            assert_eq!(
                frame["payload"]["params"]["backend_kind"],
                if explicit { "claude" } else { "codex" }
            );
            if explicit {
                assert!(
                    frame["payload"]["params"]
                        .get("launch_profile_id")
                        .is_none(),
                    "an explicit backend must not inherit the default profile"
                );
            } else {
                assert_eq!(frame["payload"]["params"]["launch_profile_id"], "focus");
                if edited {
                    assert_eq!(
                        frame["payload"]["params"]["session_settings"]["model"],
                        serde_json::json!({"string": "other"})
                    );
                } else {
                    assert!(
                        frame["payload"]["params"].get("session_settings").is_none(),
                        "rendering preset values must not turn them into stale explicit overrides"
                    );
                }
            }
            drop(handle);
            container.remove();
            drop(send_guard);
        }
    }

    /// **A double-tap must never buy two agents.**
    ///
    /// The old code cleared the composer *before* awaiting the send, so a second
    /// tap read an empty box and fell out of `if text.is_empty()`. That was never
    /// a guard — it was a side effect of the very bug being fixed. Preserving the
    /// user's text across the in-flight window removed it, and nothing replaced
    /// it: `Send` stayed enabled the whole time.
    ///
    /// It did not misfire only because `send_line` happened to resolve in the
    /// same microtask drain, so the future finished before the next click could
    /// be dispatched. That is an accident of executor ordering, not a guarantee.
    /// Any future `await` on that chain that genuinely yields — backpressure, an
    /// IndexedDB read, an auth refresh — reopens it, and two `SpawnAgent` frames
    /// is two agents, two backend sessions, and two paid turns.
    ///
    /// So this test makes the send **actually yield** (the deferred seam awaits a
    /// oneshot) and then taps twice. Exactly one frame must go out.
    #[wasm_bindgen_test]
    async fn a_double_tap_during_an_unsettled_send_emits_exactly_one_frame() {
        let _guard = crate::bridge::test_defer_sends();
        let container = make_container();
        let state = mount_new_chat(&container);
        next_tick().await;

        type_text(&container, "start a new chat");
        next_tick().await;

        let send: HtmlElement = primary(&container).dyn_into().unwrap();
        assert!(
            send.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Send must start enabled"
        );

        // First tap. The send is deferred, so it is genuinely unsettled: the
        // future is parked on the oneshot and the composer still holds the text.
        send.click();
        next_tick().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "the first tap must send exactly one frame"
        );
        assert_eq!(
            state.chat_input.get_untracked(),
            "start a new chat",
            "the composer must still hold the text while the send is unsettled — \
             that is the whole point, and it is what removed the accidental guard"
        );
        assert!(
            send.get_attribute("aria-disabled").as_deref() == Some("true"),
            "Send must be disabled while a submission is unsettled"
        );

        // The impatient second tap, while the first is still in flight.
        send.click();
        next_tick().await;
        send.click();
        next_tick().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "a double-tap during an unsettled send must not buy a second agent"
        );

        // Let the first one land; the composer empties and reopens for the next.
        crate::bridge::test_resolve_next_send();
        next_tick().await;
        next_tick().await;

        assert_eq!(
            state.chat_input.get_untracked(),
            "",
            "once admitted, the text moves to the record and the composer clears"
        );
        assert_eq!(
            state.pending_submissions.get_untracked().len(),
            1,
            "exactly one submission must be held"
        );
    }

    /// The same guard, on the other frame kind. `HumanInput` to a live agent does
    /// not create an agent, but a double-tap still delivers the user's message
    /// twice — and a duplicate turn is a duplicate paid turn.
    #[wasm_bindgen_test]
    async fn a_double_tap_on_an_agent_message_emits_exactly_one_frame() {
        let _guard = crate::bridge::test_defer_sends();
        let container = make_container();
        let host = LocalHostId("host-1".to_owned());
        let host_for_mount = host.clone();
        let state = AppState::new();
        crate::dispatch::prime_host_for_tests(&state, &host);
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            let state = mount_state;
            state.active_local_host_id.set(Some(host_for_mount.clone()));
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host_for_mount.clone(),
                agent_id: AgentId("agent-1".to_owned()),
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: Some(SessionId("sess-1".to_owned())),
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_for_mount.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            let agent_ref = state.active_agent.get_untracked().unwrap().as_agent_ref();
            provide_context(state);
            view! { <ChatInput /> <crate::components::pending_submissions::AgentPendingSubmissions agent_ref=agent_ref /> }
        });
        next_tick().await;

        state.agent_turn_active.update(|turns| {
            turns.insert(
                AgentRef {
                    local_host_id: host.clone(),
                    agent_id: AgentId("agent-1".to_owned()),
                },
                true,
            );
        });
        type_text(&container, "run the tests");
        next_tick().await;

        let send: HtmlElement = primary(&container).dyn_into().unwrap();
        send.click();
        next_tick().await;
        assert_eq!(crate::bridge::test_send_attempts(), 1);
        assert!(
            send.get_attribute("aria-disabled").as_deref() == Some("true"),
            "Send must be disabled while the message is unsettled"
        );

        send.click();
        next_tick().await;
        send.click();
        next_tick().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "an impatient double-tap must not send the message twice"
        );
        let lines = crate::bridge::test_sent_lines();
        let envelope: protocol::Envelope = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(envelope.kind, protocol::FrameKind::HumanInput);
        let payload: protocol::HumanInputPayload = envelope.parse_payload().unwrap();
        assert_eq!(payload.action, protocol::HumanInputAction::InterruptAndSend);
        assert_eq!(payload.input.message, "run the tests");
        let outcomes = crate::app::listen_submission_outcomes(&state)
            .await
            .expect("register the production transport-outcome listener");
        let composer = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        type_text(&container, "keep this newer draft");
        crate::bridge::test_resolve_next_send();
        next_tick().await;
        next_tick().await;
        assert_eq!(composer.value(), "keep this newer draft");
        // The socket taking the frame is not actor admission: the message stays
        // held, silently, until the actor's verdict arrives.
        crate::bridge::test_emit_send_outcome(
            &host,
            1,
            crate::bridge::SubmissionTransportOutcome::TransportAcknowledged,
        );
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='pending-submission']")
                .unwrap()
                .is_none()
        );
        crate::dispatch::dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                protocol::StreamPath("/host/host-1".to_owned()),
                protocol::FrameKind::HumanInputStatus,
                0,
                &protocol::HumanInputStatusPayload {
                    agent_id: protocol::AgentId("agent-1".to_owned()),
                    id: payload.id.clone(),
                    status: protocol::HumanInputStatus::Refused {
                        reason: "agent is continuing the turn a host restart interrupted"
                            .to_owned(),
                    },
                },
            )
            .unwrap(),
        );
        next_tick().await;
        let recovery = container
            .query_selector("[data-mobile-test='pending-submission']")
            .unwrap()
            .expect("socket acknowledgement cannot release actor-admission custody");
        let visible = recovery.text_content().unwrap();
        assert!(visible.contains("run the tests"));
        assert!(visible.contains("a host restart interrupted"));
        assert!(visible.contains("Not sent"));
        assert_eq!(composer.value(), "keep this newer draft");
        // A late socket fact cannot retire the actor-refused message either.
        crate::bridge::test_emit_send_outcome(
            &host,
            1,
            crate::bridge::SubmissionTransportOutcome::TransportAcknowledged,
        );
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='pending-submission']")
                .unwrap()
                .is_some_and(|card| card.text_content().unwrap().contains("run the tests"))
        );
        open_menu(&container).await;
        container
            .query_selector("[data-mobile-test='chat-send-menu-queue']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let lines = crate::bridge::test_sent_lines();
        let queued: protocol::Envelope = serde_json::from_str(lines.last().unwrap()).unwrap();
        // A legacy SendMessage could only confirm transport. The action on
        // the acknowledged frame must still enqueue, never steer or interrupt.
        assert_eq!(queued.kind, protocol::FrameKind::HumanInput);
        let queued: protocol::HumanInputPayload = queued.parse_payload().unwrap();
        assert!(queued.request_status);
        assert_eq!(queued.action, protocol::HumanInputAction::Send);
        assert_eq!(queued.input.message, "keep this newer draft");
        crate::bridge::test_resolve_next_send();
        next_tick().await;
        next_tick().await;
        crate::bridge::test_emit_send_outcome(
            &host,
            2,
            crate::bridge::SubmissionTransportOutcome::TransportAcknowledged,
        );
        crate::dispatch::dispatch_envelope(
            &state,
            &host,
            protocol::Envelope::from_payload(
                protocol::StreamPath("/host/host-1".to_owned()),
                protocol::FrameKind::HumanInputStatus,
                1,
                &protocol::HumanInputStatusPayload {
                    agent_id: protocol::AgentId("agent-1".to_owned()),
                    id: queued.id,
                    status: protocol::HumanInputStatus::Refused {
                        reason: "Review queue is full".to_owned(),
                    },
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(container.inner_text().contains("Review queue is full"));
        assert!(container.inner_text().contains("keep this newer draft"));
        let input = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        let composing_input = js_sys::Function::new_with_args(
            "field,value,type,composing",
            r#"
            field.value = value;
            field.dispatchEvent(new InputEvent('input', {
                bubbles:true, inputType:type, isComposing:composing
            }));
        "#,
        );
        // Constructed composition events exercise Leptos, not an iOS keyboard.
        for (wait_before_tap, replace_during_contact, reject, from_empty) in [
            (false, false, false, false),
            (true, false, false, false),
            (false, true, false, false),
            (true, false, false, true),
            (true, true, true, false),
        ] {
            // Keep the original admission fixture: resetting it reuses local IDs
            // and replaces custody records rather than modeling another submission.
            let rejection_guard = reject.then(crate::bridge::test_reject_sends);
            let attempts_before = crate::bridge::test_send_attempts();
            let pending_before = state.pending_submissions.get_untracked().len();
            type_text(&container, if from_empty { "" } else { "existing draft" });
            next_tick().await;
            js_sys::Function::new_with_args(
                "input",
                "input.dispatchEvent(new CompositionEvent('compositionstart', {bubbles:true}))",
            )
            .call1(&wasm_bindgen::JsValue::NULL, &input)
            .unwrap();
            composing_input
                .call4(
                    &wasm_bindgen::JsValue::NULL,
                    &input,
                    &"composing draft".into(),
                    &"insertCompositionText".into(),
                    &wasm_bindgen::JsValue::TRUE,
                )
                .unwrap();
            assert!(
                state.chat_input.get_untracked() == input.value(),
                "composing input reaches the signal synchronously"
            );
            if wait_before_tap {
                next_tick().await;
            }
            send.dispatch_event(&web_sys::Event::new("pointerdown").unwrap())
                .unwrap();
            let expected = if replace_during_contact {
                composing_input
                    .call4(
                        &wasm_bindgen::JsValue::NULL,
                        &input,
                        &"replacement draft".into(),
                        &"insertReplacementText".into(),
                        &wasm_bindgen::JsValue::TRUE,
                    )
                    .unwrap();
                "replacement draft"
            } else {
                "composing draft"
            };
            assert!(send.is_connected());
            assert!(send.is_same_node(Some(&primary(&container))));
            assert!(send.get_attribute("aria-disabled").as_deref() == Some("false"));
            send.dispatch_event(&web_sys::Event::new("pointerup").unwrap())
                .unwrap();
            send.click();
            next_tick().await;
            assert_eq!(crate::bridge::test_send_attempts(), attempts_before + 1);
            assert!(
                input.value() == expected,
                "draft retained until local admission"
            );
            if !reject {
                assert!(send.get_attribute("aria-disabled").as_deref() == Some("true"));
                send.click();
                next_tick().await;
                assert_eq!(crate::bridge::test_send_attempts(), attempts_before + 1);
                let frames = crate::bridge::test_sent_lines();
                assert_eq!(frames.len(), attempts_before + 1);
                let frame: serde_json::Value =
                    serde_json::from_str(frames.last().unwrap()).unwrap();
                assert_eq!(frame["kind"], "human_input");
                let human: protocol::HumanInputPayload =
                    serde_json::from_value(frame["payload"].clone()).unwrap();
                assert_eq!(human.action, protocol::HumanInputAction::InterruptAndSend);
                assert!(
                    human.input.message == expected,
                    "the final observed replacement is submitted"
                );
                crate::bridge::test_resolve_next_send();
                next_tick().await;
                next_tick().await;
                assert!(
                    input.value().is_empty(),
                    "admission clears the native draft"
                );
                assert!(state.chat_input.get_untracked().is_empty());
            }
            js_sys::Function::new_with_args("input", "input.dispatchEvent(new CompositionEvent('compositionend', {bubbles:true})); input.dispatchEvent(new InputEvent('input', {bubbles:true, inputType:'insertFromComposition', isComposing:false}))")
                .call1(&wasm_bindgen::JsValue::NULL, &input).unwrap();
            next_tick().await;
            assert_eq!(
                crate::bridge::test_send_attempts(),
                attempts_before + 1,
                "composition completion must not submit again"
            );
            assert!(input.value() == state.chat_input.get_untracked());
            assert_eq!(
                state.pending_submissions.get_untracked().len(),
                pending_before + usize::from(!reject),
                "admission creates exactly one holder; rejection creates none"
            );
            if reject {
                assert!(
                    input.value() == expected,
                    "rejection preserves the draft after composition ends"
                );
            }
            console_log!(
                "COMPOSITION wait_tick={} mid_contact_replacement={} rejected={} from_empty={} attempts=1 native_signal_equal=true",
                wait_before_tap,
                replace_during_contact,
                reject,
                from_empty
            );
            drop(rejection_guard);
        }
        outcomes.remove();
        drop(_h);
        container.remove();
    }

    // ── State matrix row 1: Idle + empty ─────────────────────────────────────
    // Primary "Send" disabled; the menu still exposes composer utilities.
    #[wasm_bindgen_test]
    async fn idle_empty_send_disabled_menu_opens_utilities() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Send");
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("true"),
            "Send must be disabled when empty"
        );

        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "the menu remains available for speech and turn actions"
        );

        let picker: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='chat-photo-input']")
            .unwrap()
            .expect("the composer must include a phone photo picker")
            .dyn_into()
            .unwrap();
        assert_eq!(picker.accept(), "image/*");
        assert!(picker.multiple(), "the picker should allow multiple photos");
        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-add-photo']")
                .unwrap()
                .is_some(),
            "the photo picker has a permanent touch target"
        );
    }

    /// When there are queued messages, the composer surfaces per-row
    /// controls so a phone can edit, send-next, and delete without borrowing
    /// the main composer.
    /// desktop — without disabling the input.
    #[wasm_bindgen_test]
    async fn queued_controls_appear_when_messages_are_queued() {
        crate::components::test_styles::ensure_styles_loaded();
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            state.set_chat_input("composer draft stays here".to_owned());
            state.agent_message_queue.update(|m| {
                m.insert(
                    agent_ref,
                    vec![
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-1".to_owned()),
                            message: "later".to_owned(),
                            images: Vec::new(),
                            origin: Some(protocol::MessageOrigin::User),
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-supervisor".to_owned()),
                            message: "supervisor kick".to_owned(),
                            images: Vec::new(),
                            origin: Some(protocol::MessageOrigin::Supervisor),
                        },
                        QueuedMessageEntry {
                            queued_for_project_move: false,
                            id: QueuedMessageId("q-review".to_owned()),
                            message: "review follow-up".to_owned(),
                            images: Vec::new(),
                            origin: Some(protocol::MessageOrigin::Review {
                                feedback: None,
                                review_id: protocol::ReviewId("review-1".to_owned()),
                            }),
                        },
                    ],
                );
            });
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;
        let list = container
            .query_selector("[data-mobile-test='chat-input-queued-list']")
            .unwrap()
            .expect("queued controls must render when at least one message is queued");
        let text = list.text_content().unwrap_or_default();
        assert!(
            text.contains("3 messages"),
            "queued controls must mention count: {text}"
        );
        assert!(
            list.query_selector("[data-mobile-test='chat-input-queued-send-now']")
                .unwrap()
                .is_some(),
            "queued row must expose Send next"
        );
        assert!(
            list.query_selector("[data-mobile-test='chat-input-queued-delete']")
                .unwrap()
                .is_some(),
            "queued row must expose Delete"
        );
        let edits = list
            .query_selector_all("[data-mobile-test='chat-input-queued-edit']")
            .unwrap();
        assert_eq!(edits.length(), 3);
        let user_edit = edits.item(0).unwrap().dyn_into::<HtmlElement>().unwrap();
        let supervisor_edit = edits
            .item(1)
            .unwrap()
            .dyn_into::<web_sys::Element>()
            .unwrap();
        let review_edit = edits
            .item(2)
            .unwrap()
            .dyn_into::<web_sys::Element>()
            .unwrap();
        assert!(supervisor_edit.has_attribute("hidden"));
        assert!(
            !is_perceivably_visible(&supervisor_edit),
            "the Supervisor edit action occupies no visible mobile geometry"
        );
        assert!(
            is_perceivably_visible(&review_edit),
            "Review-origin queued entries remain editable"
        );

        user_edit.focus().unwrap();
        assert!(
            web_sys::window()
                .unwrap()
                .document()
                .unwrap()
                .active_element()
                .unwrap()
                .is_same_node(Some(&user_edit)),
            "mobile keyboard activation starts from the visible Edit button"
        );
        user_edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = list
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .expect("Edit must expand inside its queued row")
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "later");
        assert_eq!(editor.rows(), 1);
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("Edit focuses the mobile textarea");
        assert!(active.is_same_node(Some(&editor)));
        let row = editor.closest(".chat-input-queued-row").unwrap().unwrap();
        assert!(
            !is_perceivably_visible(
                &row.query_selector(".chat-input-queued-display")
                    .unwrap()
                    .unwrap()
            ),
            "the mobile queued display occupies no geometry during editing"
        );
        assert!(
            is_perceivably_visible(
                &row.query_selector(".chat-input-queued-editor")
                    .unwrap()
                    .unwrap()
            ),
            "the mobile inline editor is visibly expanded"
        );
        let computed = web_sys::window()
            .unwrap()
            .get_computed_style(&editor)
            .unwrap()
            .unwrap();
        assert_eq!(computed.get_property_value("font-size").unwrap(), "16px");
        let one_line_height = editor.get_bounding_client_rect().height();
        assert!(one_line_height >= 38.0);
        assert!(
            editor.scroll_height() <= editor.client_height(),
            "the one-line mobile editor is not clipped"
        );
        set_queued_editor_value(
            &editor,
            &format!(
                "wrapped content {}\nexplicit second line",
                "word ".repeat(45)
            ),
        );
        let grown_height = editor.get_bounding_client_rect().height();
        console_log!(
            "Queued editor geometry: one_line={} grown={} scroll={} client={} min={} max={} width={} style={}",
            one_line_height,
            grown_height,
            editor.scroll_height(),
            editor.client_height(),
            computed.get_property_value("min-height").unwrap(),
            computed.get_property_value("max-height").unwrap(),
            editor.get_bounding_client_rect().width(),
            editor.get_attribute("style").unwrap_or_default()
        );
        assert!(grown_height > one_line_height);
        set_queued_editor_value(
            &editor,
            &(1..=10)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let ten_line_height = editor.get_bounding_client_rect().height();
        assert!(ten_line_height > grown_height);
        assert!((ten_line_height - 240.0).abs() < 1.1);
        set_queued_editor_value(
            &editor,
            &(1..=14)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let overflow_height = editor.get_bounding_client_rect().height();
        assert!((overflow_height - ten_line_height).abs() < 1.1);
        assert!(editor.scroll_height() > editor.client_height());
        assert_eq!(
            web_sys::window()
                .unwrap()
                .get_computed_style(&editor)
                .unwrap()
                .unwrap()
                .get_property_value("overflow-y")
                .unwrap(),
            "auto"
        );

        let _stalled_animation_frames = stall_animation_frames();
        set_queued_editor_value(&editor, "changed\nwith a plain newline");
        let editor_element: web_sys::Element = editor.clone().unchecked_into();
        assert!(
            dispatch_keydown(&editor_element, "Enter", false, false),
            "plain Enter must not be prevented so it inserts a newline"
        );
        assert!(
            !dispatch_keydown(&editor_element, "Enter", false, true),
            "Ctrl+Enter must be consumed by Save"
        );
        dispatch_keydown(&editor_element, "Escape", false, false);
        next_tick().await;
        next_tick().await;
        let closed_editor = list
            .query_selector(".chat-input-queued-editor")
            .unwrap()
            .unwrap();
        assert!(closed_editor.has_attribute("hidden"));
        assert!(
            !is_perceivably_visible(&closed_editor),
            "Escape removes the mobile editor's flex geometry"
        );
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("Escape returns focus to the row Edit action");
        let returned_edit: HtmlElement = list
            .query_selector("[data-mobile-test='chat-input-queued-edit']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert!(active.is_same_node(Some(&returned_edit)));

        let editor_shell: HtmlElement = list
            .query_selector(".chat-input-queued-editor")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        reveal_editor_on_next_task(&editor_shell);
        returned_edit.click();
        next_tick().await;
        next_tick().await;
        let reopened_editor: web_sys::HtmlTextAreaElement = list
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after mobile Escape focuses the textarea");
        assert!(active.is_same_node(Some(&reopened_editor)));

        let composer: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(composer.value(), "composer draft stays here");

        let editor: web_sys::HtmlTextAreaElement = list
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        set_queued_editor_value(&editor, "");
        list.query_selector("[data-mobile-test='chat-input-queued-save']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        assert!(
            list.text_content()
                .unwrap_or_default()
                .contains("Add text or keep at least one image"),
            "empty attachment-free edits show an in-row error"
        );
        // Composer must remain enabled for queueing more messages.
        assert!(
            !composer.has_attribute("disabled"),
            "composer must stay enabled so users can queue more"
        );
        list.query_selector("[data-mobile-test='chat-input-queued-cancel']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        next_tick().await;
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("Cancel returns focus to the row Edit action");
        let returned_edit: HtmlElement = list
            .query_selector("[data-mobile-test='chat-input-queued-edit']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert!(active.is_same_node(Some(&returned_edit)));
        reveal_editor_on_next_task(&editor_shell);
        returned_edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = list
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after mobile Cancel focuses the textarea");
        assert!(active.is_same_node(Some(&editor)));
    }

    #[wasm_bindgen_test]
    async fn queued_edit_survives_its_server_row_disappearing() {
        let container = make_container();
        let state_slot = std::rc::Rc::new(std::cell::RefCell::new(None::<AppState>));
        let mount_slot = state_slot.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let host = LocalHostId("host-1".to_owned());
            let agent_ref = AgentRef {
                local_host_id: host.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host,
                agent_id: agent_ref.agent_id.clone(),
            }));
            state.agent_message_queue.update(|queues| {
                queues.insert(
                    agent_ref,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-drain".to_owned()),
                        message: "original".to_owned(),
                        images: Vec::new(),
                        origin: Some(protocol::MessageOrigin::User),
                    }],
                );
            });
            *mount_slot.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        container
            .query_selector("[data-mobile-test='chat-input-queued-edit']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        editor.set_value("recover this dirty edit");
        editor
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();

        state_slot
            .borrow()
            .as_ref()
            .unwrap()
            .agent_message_queue
            .update(|queues| queues.clear());
        next_tick().await;

        let recovered: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .expect("dirty edit remains mounted after the queue snapshot drains")
            .dyn_into()
            .unwrap();
        assert_eq!(recovered.value(), "recover this dirty edit");
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-recovery']")
                .unwrap()
                .is_some(),
            "the retained draft explains the drain and offers recovery"
        );

        state_slot
            .borrow()
            .as_ref()
            .unwrap()
            .agent_message_queue
            .update(|queues| {
                queues.insert(
                    AgentRef {
                        local_host_id: LocalHostId("host-1".to_owned()),
                        agent_id: AgentId("agent-1".to_owned()),
                    },
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-drain".to_owned()),
                        message: "server row returned".to_owned(),
                        images: Vec::new(),
                        origin: Some(protocol::MessageOrigin::User),
                    }],
                );
            });
        next_tick().await;
        assert_eq!(recovered.value(), "recover this dirty edit");
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("returned to the queue")
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-recovery']")
                .unwrap()
                .is_none(),
            "a matching reappearing row clears the mobile missing state"
        );
    }

    #[wasm_bindgen_test]
    async fn queued_save_confirmation_preserves_newer_mobile_typing() {
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let state_slot = std::rc::Rc::new(std::cell::RefCell::new(None::<AppState>));
        let mount_slot = state_slot.clone();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let host = LocalHostId("host-race".to_owned());
            let agent_id = AgentId("agent-race".to_owned());
            let agent_ref = AgentRef {
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
            }));
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host,
                agent_id,
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: Some(SessionId("session-race".to_owned())),
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/race/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.agent_message_queue.update(|queues| {
                queues.insert(
                    agent_ref,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-race".to_owned()),
                        message: "original".to_owned(),
                        images: Vec::new(),
                        origin: Some(protocol::MessageOrigin::User),
                    }],
                );
            });
            *mount_slot.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let edit: HtmlElement = container
            .query_selector("[data-mobile-test='chat-input-queued-edit']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        edit.focus().unwrap();
        edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let save = || {
            container
                .query_selector("[data-mobile-test='chat-input-queued-save']")
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
        };
        set_queued_editor_value(&editor, "too large");
        save().click();
        next_tick().await;
        let sent: protocol::Envelope =
            serde_json::from_str(crate::bridge::test_sent_lines().last().unwrap()).unwrap();
        let request: protocol::EditQueuedMessagePayload = sent.parse_payload().unwrap();
        let refusal = protocol::Envelope::from_payload(
            StreamPath("/host/queue-edit".to_owned()),
            protocol::FrameKind::CommandError,
            0,
            &protocol::CommandErrorPayload {
                workbench_reason: None,
                context: None,
                request_id: request.request_id,
                stream: sent.stream,
                request_kind: protocol::FrameKind::EditQueuedMessage,
                operation: "edit_queued_message".to_owned(),
                code: protocol::CommandErrorCode::Conflict,
                message: "Queue size exceeded".to_owned(),
                fatal: false,
            },
        )
        .unwrap();
        crate::dispatch::dispatch_envelope(
            state_slot.borrow().as_ref().unwrap(),
            &LocalHostId("host-race".to_owned()),
            refusal,
        );
        next_tick().await;
        assert!(container.inner_text().contains("Queue size exceeded"));
        assert_eq!(editor.value(), "too large");
        assert!(!save().has_attribute("disabled"));
        set_queued_editor_value(&editor, "submitted version");
        save().click();
        set_queued_editor_value(&editor, "newer mobile typing");
        next_tick().await;

        let row_ref = AgentRef {
            local_host_id: LocalHostId("host-race".to_owned()),
            agent_id: AgentId("agent-race".to_owned()),
        };
        state_slot
            .borrow()
            .as_ref()
            .unwrap()
            .agent_message_queue
            .update(|queues| {
                queues.get_mut(&row_ref).unwrap()[0].message = "submitted version".to_owned();
            });
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "newer mobile typing");
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("newer edits are still here")
        );
        assert_eq!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-save']")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Save"
        );

        container
            .query_selector("[data-mobile-test='chat-input-queued-save']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        state_slot
            .borrow()
            .as_ref()
            .unwrap()
            .agent_message_queue
            .update(|queues| {
                queues.get_mut(&row_ref).unwrap()[0].message =
                    "external concurrent version".to_owned();
            });
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(editor.value(), "newer mobile typing");
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("changed before this save was confirmed")
        );
        assert_eq!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-save']")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Save"
        );

        container
            .query_selector("[data-mobile-test='chat-input-queued-save']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        next_tick().await;
        state_slot
            .borrow()
            .as_ref()
            .unwrap()
            .agent_message_queue
            .update(|queues| {
                queues.get_mut(&row_ref).unwrap()[0].message = "newer mobile typing".to_owned();
            });
        let _stalled_animation_frames = stall_animation_frames();
        next_tick().await;
        next_tick().await;
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("successful mobile save returns focus to Edit");
        let returned_edit: HtmlElement = container
            .query_selector("[data-mobile-test='chat-input-queued-edit']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert!(active.is_same_node(Some(&returned_edit)));
        let editor_shell: HtmlElement = container
            .query_selector(".chat-input-queued-editor")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        reveal_editor_on_next_task(&editor_shell);
        returned_edit.click();
        next_tick().await;
        next_tick().await;
        let editor: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input-queued-editor']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        let active = web_sys::window()
            .unwrap()
            .document()
            .unwrap()
            .active_element()
            .expect("reopening after confirmed mobile save focuses the textarea");
        assert!(active.is_same_node(Some(&editor)));
    }

    // ── State matrix row 4: Thinking + empty ─────────────────────────────────
    // Primary "Cancel" enabled; the menu still exposes composer utilities.
    #[wasm_bindgen_test]
    async fn thinking_empty_primary_cancel_menu_opens_utilities() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            state.agent_turn_active.update(|m| {
                m.insert(agent_ref, true);
            });
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Cancel",
            "primary must be Cancel when thinking with empty composer"
        );
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Cancel must be enabled while thinking"
        );

        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "composer utilities remain available while a turn is running"
        );
        open_menu(&container).await;
        assert_eq!(menu_item_texts(&container), vec!["Cancel".to_owned()]);
    }

    // ── State matrix row 5: Thinking + input, no session ─────────────────────
    // Primary "Send" enabled; menu available; dropdown has "Steer", "Cancel".
    #[wasm_bindgen_test]
    async fn thinking_input_no_session_send_primary_queue_steer_cancel_menu() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            state.agent_turn_active.update(|m| {
                m.insert(agent_ref, true);
            });
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        type_text(&container, "redirect this");
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Send",
            "primary must remain Send when thinking with draft"
        );
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Send must be enabled"
        );

        assert!(
            container
                .query_selector("[data-mobile-test='chat-steer']")
                .unwrap()
                .is_none(),
            "no standalone Steer button — it lives in the dropdown"
        );

        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec!["Queue".to_owned(), "Steer".to_owned(), "Cancel".to_owned()],
            "thinking+input menu must include utilities before turn actions"
        );
    }

    /// Steer is one atomic `HumanInput` frame carrying the draft. The server
    /// decides whether the running turn absorbs it or has to be interrupted, so
    /// the client must never send its own Interrupt.
    #[wasm_bindgen_test]
    async fn steer_sends_one_acknowledged_frame_without_interrupt() {
        let _guard = crate::bridge::test_capture_sends();
        let host = LocalHostId("host-1".to_owned());
        let agent_id = AgentId("agent-1".to_owned());
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        state.agents.set(vec![AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
            name: "Agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }]);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
        }));
        state.agent_turn_active.update(|m| {
            m.insert(
                AgentRef {
                    local_host_id: host.clone(),
                    agent_id: agent_id.clone(),
                },
                true,
            );
        });
        let container = make_container();
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        type_text(&container, "use the other parser");
        next_tick().await;

        open_menu(&container).await;
        let steer: HtmlElement = container
            .query_selector("[data-mobile-test='chat-send-menu-steer']")
            .unwrap()
            .expect("Steer item must be present while thinking with a draft")
            .dyn_into()
            .unwrap();
        steer.click();
        next_tick().await;
        next_tick().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "Steer must emit exactly one frame"
        );
        let frames: Vec<serde_json::Value> = crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str(line).expect("sent frame json"))
            .collect();
        assert_eq!(frames.len(), 1, "Steer must emit exactly one frame");
        assert_eq!(frames[0]["kind"], "human_input");
        assert_eq!(frames[0]["stream"], "/agent/agent-1/inst");
        let steer: protocol::HumanInputPayload =
            serde_json::from_value(frames[0]["payload"].clone()).unwrap();
        assert!(steer.request_status);
        assert_eq!(steer.action, protocol::HumanInputAction::Steer);
        assert_eq!(steer.input.message, "use the other parser");
        assert!(
            frames.iter().all(|frame| frame["kind"] != "interrupt"),
            "Steer must not send a client-side Interrupt"
        );

        assert_eq!(
            state.chat_input.get_untracked(),
            "",
            "once admitted, the steered text must leave the composer"
        );
        let input: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        assert_eq!(
            input.value(),
            "",
            "the visible composer must be empty after Steer"
        );
    }

    /// A question or plan approval the server reports as awaiting the user is
    /// not a running turn, but it must stay cancellable: an async question
    /// left open after its turn ended otherwise has no way to be withdrawn.
    #[wasm_bindgen_test]
    async fn awaiting_user_offers_cancel_and_says_it_needs_an_answer() {
        let _guard = crate::bridge::test_capture_sends();
        let host = LocalHostId("host-1".to_owned());
        let agent_id = AgentId("agent-1".to_owned());
        let state = AppState::new();
        state.active_local_host_id.set(Some(host.clone()));
        state.agents.set(vec![AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
            name: "Agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Codex,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: None,
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }]);
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
        }));
        let container = make_container();
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert_eq!(
            primary(&container)
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Send",
            "control: an idle agent offers Send, not Cancel"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-awaiting-user']")
                .unwrap()
                .is_none(),
            "control: an idle agent has no awaiting notice"
        );

        state.agent_awaiting_user.update(|awaiting| {
            awaiting.insert(AgentRef {
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
            });
        });
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: agent_id.clone(),
        };
        state.pending_user_questions.update(|pending| {
            pending.insert(
                agent_ref.clone(),
                vec![protocol::ToolRequest {
                    tool_call_id: "pending-question".to_owned(),
                    tool_name: "AskUserQuestion".to_owned(),
                    tool_type: protocol::ToolRequestType::AskUserQuestion {
                        mode: protocol::UserQuestionMode::NonBlocking,
                        questions: Vec::new(),
                    },
                }],
            );
        });
        next_tick().await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-awaiting-user']")
                .unwrap()
                .is_none(),
            "a question shows its own form, so the composer adds no second notice"
        );
        assert_eq!(
            primary(&container)
                .text_content()
                .unwrap_or_default()
                .trim(),
            "Cancel",
            "a pending question stays cancellable"
        );
        state.pending_user_questions.update(|pending| {
            pending.remove(&agent_ref);
        });
        next_tick().await;

        let notice = container
            .query_selector("[data-mobile-test='chat-awaiting-user']")
            .unwrap()
            .expect("awaiting the user must be announced in the composer");
        assert!(
            notice
                .text_content()
                .unwrap_or_default()
                .contains("Needs your answer"),
            "the notice must say the agent needs an answer"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-thinking-ring']")
                .unwrap()
                .is_none(),
            "an agent awaiting the user is not thinking"
        );
        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Cancel");
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Cancel must be enabled while the agent awaits the user"
        );
        p.unchecked_ref::<web_sys::HtmlElement>().click();
        next_tick().await;
        next_tick().await;
        let frames: Vec<serde_json::Value> = crate::bridge::test_sent_lines()
            .iter()
            .map(|line| serde_json::from_str(line).expect("sent frame json"))
            .collect();
        assert_eq!(frames.len(), 1, "Cancel must emit exactly one frame");
        assert_eq!(frames[0]["kind"], "interrupt");
        assert_eq!(frames[0]["stream"], "/agent/agent-1/inst");
    }

    // ── State matrix row 3: Idle + input + session ───────────────────────────
    // Primary "Send" enabled; menu available; dropdown has "Fork + send" only.
    #[wasm_bindgen_test]
    async fn idle_input_with_session_menu_fork_send_only() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: Some(SessionId("sess-1".to_owned())),
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        // No draft still leaves composer utilities reachable.
        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "menu must expose composer utilities before there is a draft"
        );

        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none()
        );
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlTextAreaElement>()
            .unwrap();
        field.focus().unwrap();
        type_text(&container, "why is this slow?");
        next_tick().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none(),
            "typing after an unavailable-menu request must not open a popup"
        );
        assert_eq!(
            field.owner_document().unwrap().active_element(),
            Some(field.unchecked_into::<web_sys::Element>()),
            "typing must retain editor focus"
        );

        // Now has draft → menu available, menu has "Fork + send" only.
        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "menu must remain available once draft + session"
        );

        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-ask-aside']")
                .unwrap()
                .is_some(),
            "Fork + send must appear once there is draft text and a forkable session"
        );
        assert_eq!(
            menu_item_texts(&container),
            vec!["Fork + send".to_owned()],
            "idle+session menu retains Fork + send"
        );
        // Fork + send must only exist inside the dropdown, not as a standalone button.
        assert!(
            container
                .query_selector("[data-mobile-test='chat-btw']")
                .unwrap()
                .is_none(),
            "Fork + send must only exist inside the dropdown menu"
        );
    }

    // ── State matrix row 2: Idle + input, no session ─────────────────────────
    // Primary "Send" enabled; the menu exposes composer utilities.
    #[wasm_bindgen_test]
    async fn idle_input_no_session_send_enabled_menu_opens_utilities() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: None,
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        type_text(&container, "anything");
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Send");
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Send must be enabled with draft"
        );

        // No session → Fork + send absent, but utilities remain.
        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "menu must retain composer utilities without a session"
        );
        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none(),
            "no actions means no empty popup or blocking backdrop"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-backdrop']")
                .unwrap()
                .is_none()
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-ask-aside']")
                .unwrap()
                .is_none(),
            "Fork + send must stay hidden when the active agent has no session id"
        );
    }

    // ── State matrix row 6: Thinking + input + session ───────────────────────
    // Primary "Send" enabled; menu available; dropdown has "Steer", "Fork + send", "Cancel".
    #[wasm_bindgen_test]
    async fn thinking_input_with_session_send_primary_full_menu() {
        let host = LocalHostId("host-1".to_owned());
        let host_clone = host.clone();
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let agent_ref = AgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            };
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: Some(SessionId("sess-1".to_owned())),
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: None,
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host_clone.clone(),
                agent_id: AgentId("agent-1".to_owned()),
            }));
            state.agent_turn_active.update(|m| {
                m.insert(agent_ref, true);
            });
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        type_text(&container, "redirect this");
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Send",
            "primary must remain Send when thinking with draft"
        );
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("false"),
            "Send must be enabled"
        );

        let c = menu_trigger(&container);
        assert!(!c.has_attribute("disabled"), "menu must remain available");

        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec![
                "Queue".to_owned(),
                "Steer".to_owned(),
                "Fork + send".to_owned(),
                "Cancel".to_owned(),
            ],
            "thinking+session+input menu must include utilities and turn actions"
        );
    }

    /// Multiline input should grow vertically instead of hiding all but
    /// one or two lines. The resize helper caps growth and then scrolls
    /// internally for very long drafts.
    #[wasm_bindgen_test]
    async fn composer_resizes_for_multiline_input() {
        let container = make_container();
        let _h = mount_to(container.clone(), move || {
            let state = AppState::new();
            provide_context(state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let input: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        input.set_value("one\ntwo\nthree\nfour\nfive\nsix");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;

        let style = input.get_attribute("style").unwrap_or_default();
        assert!(
            style.contains("height:") && style.contains("overflow-y:"),
            "composer should get an inline autosize style, got: {style}"
        );
    }

    // ── Fatal agent lifecycle ───────────────────────────────────────────────

    /// Mount a composer whose active agent died with `AgentError { fatal: true }`
    /// while a turn was still marked active, and while a message sat queued.
    ///
    /// The stale `agent_turn_active` is deliberate: the reducer clears it, but
    /// the composer must not *depend* on that having happened. A late frame, a
    /// replay, or an ordering change would otherwise put Cancel back on a dead
    /// agent.
    fn mount_terminated_agent(container: &HtmlElement, with_session: bool) -> AppState {
        let handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle_for_mount = handle.clone();
        let h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let host = LocalHostId("host-1".to_owned());
            let agent_id = AgentId("agent-1".to_owned());
            let agent_ref = AgentRef {
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
            };
            state.active_local_host_id.set(Some(host.clone()));
            state.host_streams.update(|m| {
                m.insert(host.clone(), StreamPath("/host/h1".to_owned()));
            });
            state.agents.set(vec![AgentInfo {
                owner: None,
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
                name: "Agent".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: with_session.then(|| SessionId("sess-1".to_owned())),
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/agent-1/inst".to_owned()),
                started: true,
                fatal_error: Some("backend crashed".to_owned()),
                review_recipient: false,
            }]);
            state.active_agent.set(Some(crate::state::ActiveAgentRef {
                local_host_id: host.clone(),
                agent_id: agent_id.clone(),
            }));
            state.agent_turn_active.update(|m| {
                m.insert(agent_ref.clone(), true);
            });
            state.agent_message_queue.update(|m| {
                m.insert(
                    agent_ref,
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-1".to_owned()),
                        message: "also fix the flaky test".to_owned(),
                        images: Vec::new(),
                        origin: None,
                    }],
                );
            });
            *handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <ChatInput /> }
        });
        std::mem::forget(h);
        handle.borrow().as_ref().unwrap().clone()
    }

    /// **A dead agent must not present a working Send.**
    ///
    /// Everything on this composer used to stay live: the primary said Cancel
    /// (stale turn) or Send (with a draft), both enabled, and either one
    /// addressed a stream nobody was reading. The user's message would be
    /// admitted, held as "Queued locally", and never delivered.
    ///
    /// The draft itself must survive — it is the payload for Fork + send, which
    /// is the whole recovery route.
    #[wasm_bindgen_test]
    async fn terminated_agent_disables_send_but_keeps_the_draft_and_fork() {
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let state = mount_terminated_agent(&container, true);
        next_tick().await;

        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Terminated",
            "a stale active turn must not render Cancel on a dead agent"
        );
        assert!(
            p.get_attribute("aria-disabled").as_deref() == Some("true"),
            "Terminated is a state, not an action — the control must be disabled"
        );
        // The recovery routes must be *visible*, not only in a tooltip: `title`
        // never renders on a touch UI, so the placeholder is the only place
        // Resume and New Chat can actually be read. Exact copy, so mobile and
        // desktop cannot drift into naming the same routes differently.
        assert_eq!(
            p.get_attribute("aria-label").as_deref(),
            Some(TERMINATED_COMPOSER_LABEL)
        );
        assert_eq!(
            p.get_attribute("title").as_deref(),
            Some(TERMINATED_COMPOSER_HINT)
        );
        let field = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .expect("composer field");
        assert_eq!(
            field.get_attribute("placeholder").as_deref(),
            Some(TERMINATED_COMPOSER_HINT),
            "the terminal guidance must be visible in the composer itself"
        );
        assert!(
            !field.has_attribute("disabled"),
            "the field stays editable — the draft is the payload for Fork + send"
        );

        // A draft arrives. Send stays shut; the draft is untouched.
        type_text(&container, "please continue");
        next_tick().await;
        let p = primary(&container);
        assert_eq!(
            p.text_content().unwrap_or_default().trim(),
            "Terminated",
            "a draft must not turn a dead agent's primary back into Send"
        );
        assert!(p.get_attribute("aria-disabled").as_deref() == Some("true"));

        // Clicking a disabled button is not a real test — the browser never
        // dispatches it. The keyboard path is not gated by `disabled` at all,
        // so Cmd/Ctrl+Enter is the send route that actually has to be guarded.
        assert_eq!(crate::bridge::test_send_attempts(), 0);
        dispatch_keydown(&field, "Enter", true, false);
        next_tick().await;
        dispatch_keydown(&field, "Enter", false, true);
        next_tick().await;
        assert_eq!(
            crate::bridge::test_send_attempts(),
            0,
            "no keyboard send may reach a dead agent's stream"
        );
        assert_eq!(
            state.chat_input.get_untracked(),
            "please continue",
            "and a refused send must leave the draft intact"
        );

        // Fork + send is the escape hatch and stays reachable: it spawns a new
        // agent from the retained session on the *host* stream, never on the
        // dead instance stream. Invoke it for real rather than only reading the
        // menu label — a Fork that was itself broken would pass a label check.
        let c = menu_trigger(&container);
        assert!(
            !c.has_attribute("disabled"),
            "Fork + send must remain available on a dead agent with a session"
        );
        open_menu(&container).await;
        assert_eq!(
            menu_item_texts(&container),
            vec!["Fork + send".to_owned()],
            "a dead agent's menu offers composer utilities and recovery — never Steer or Cancel"
        );

        let fork: HtmlElement = container
            .query_selector("[data-mobile-test='chat-send-menu-ask-aside']")
            .unwrap()
            .expect("Fork + send item")
            .dyn_into()
            .unwrap();
        fork.click();
        next_tick().await;
        next_tick().await;
        assert_eq!(
            crate::bridge::test_send_attempts(),
            1,
            "Fork + send must emit exactly one frame on a dead agent"
        );
        let line = crate::bridge::test_sent_lines()
            .last()
            .cloned()
            .expect("the fork frame must be captured");
        let frame: serde_json::Value = serde_json::from_str(&line).expect("fork frame json");
        let stream = frame
            .get("stream")
            .and_then(|s| s.as_str())
            .unwrap_or_default()
            .to_owned();
        assert_eq!(
            stream, "/host/h1",
            "the fork must go to the host stream, never the dead instance stream"
        );
        assert!(
            !stream.contains("/agent/agent-1/inst"),
            "a fork addressed to the dead instance stream would be the very bug \
             this recovery route exists to avoid: {stream}"
        );
    }

    /// The queue is server-owned and stays in state, but "Send Now" on a dead
    /// agent is a send that can never land. The rows go, the queue does not.
    #[wasm_bindgen_test]
    async fn terminated_agent_hides_the_queued_rows_without_dropping_the_queue() {
        let container = make_container();
        let state = mount_terminated_agent(&container, true);
        next_tick().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-list']")
                .unwrap()
                .is_none(),
            "a dead agent must not offer queued-message actions"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-send-now']")
                .unwrap()
                .is_none(),
            "Send Now on a dead agent is a send that can never be delivered"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-input-queued-delete']")
                .unwrap()
                .is_none(),
            "and no Delete either — the whole row goes"
        );
        assert_eq!(
            state.agent_message_queue.get_untracked().values().len(),
            1,
            "hiding the rows must not discard the server-owned queue"
        );
    }

    /// **The queued-row tap that was already in flight when the owner died.**
    ///
    /// Hiding the row is a *visibility* guard; it says nothing about the
    /// callbacks a dispatched tap still holds. So mount the row component
    /// directly — bypassing the memo that hides it — and click both controls for
    /// real with the exact owner fatal.
    ///
    /// The fixture also puts a healthy agent with the *same textual `AgentId`*
    /// on a second host. If the guard ever degrades to an id-only comparison,
    /// the healthy agent starts being treated as dead, and this test is where
    /// that shows up.
    #[wasm_bindgen_test]
    async fn queued_row_callbacks_refuse_a_fatal_owner_without_touching_other_hosts() {
        let _guard = crate::bridge::test_capture_sends();
        let container = make_container();
        let dead_host = LocalHostId("host-1".to_owned());
        let live_host = LocalHostId("host-2".to_owned());
        let shared_id = AgentId("agent-1".to_owned());
        let dead_ref = AgentRef {
            local_host_id: dead_host.clone(),
            agent_id: shared_id.clone(),
        };
        let live_ref = AgentRef {
            local_host_id: live_host.clone(),
            agent_id: shared_id.clone(),
        };

        let row_for_mount = QueuedRowRef {
            agent_ref: dead_ref.clone(),
            id: QueuedMessageId("q-1".to_owned()),
        };
        let handle: std::rc::Rc<std::cell::RefCell<Option<AppState>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let handle_for_mount = handle.clone();
        let (dead_host_m, live_host_m, id_m) =
            (dead_host.clone(), live_host.clone(), shared_id.clone());
        let h = mount_to(container.clone(), move || {
            let state = AppState::new();
            let dead = AgentInfo {
                owner: None,
                local_host_id: dead_host_m.clone(),
                agent_id: id_m.clone(),
                name: "Dead".to_owned(),
                origin: AgentOrigin::User,
                backend_kind: BackendKind::Claude,
                workspace_roots: Vec::new(),
                project_id: None,
                parent_agent_id: None,
                session_id: None,
                custom_agent_id: None,
                created_at_ms: 0,
                instance_stream: StreamPath("/agent/dead/inst".to_owned()),
                started: true,
                fatal_error: Some("backend crashed".to_owned()),
                review_recipient: false,
            };
            // Same textual AgentId, different host, still alive.
            let live = AgentInfo {
                local_host_id: live_host_m.clone(),
                name: "Live twin".to_owned(),
                instance_stream: StreamPath("/agent/live/inst".to_owned()),
                fatal_error: None,
                review_recipient: false,
                ..dead.clone()
            };
            state.agents.set(vec![dead, live]);
            state.host_streams.update(|m| {
                m.insert(dead_host_m.clone(), StreamPath("/host/h1".to_owned()));
                m.insert(live_host_m.clone(), StreamPath("/host/h2".to_owned()));
            });
            state.agent_message_queue.update(|m| {
                m.insert(
                    AgentRef {
                        local_host_id: dead_host_m.clone(),
                        agent_id: id_m.clone(),
                    },
                    vec![QueuedMessageEntry {
                        queued_for_project_move: false,
                        id: QueuedMessageId("q-1".to_owned()),
                        message: "still queued behind the dead agent".to_owned(),
                        images: Vec::new(),
                        origin: None,
                    }],
                );
            });
            *handle_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            let queued_edit = RwSignal::new(None::<QueuedEditDraft>);
            let focus_return = RwSignal::new(None::<QueuedRowRef>);
            view! {
                <QueuedMessageControlRow
                    row=row_for_mount.clone()
                    queued_edit=queued_edit
                    focus_return=focus_return
                />
            }
        });
        std::mem::forget(h);
        next_tick().await;

        let send_now: HtmlElement = container
            .query_selector("[data-mobile-test='chat-input-queued-send-now']")
            .unwrap()
            .expect("row is mounted directly, so Send Now is present")
            .dyn_into()
            .unwrap();
        let delete: HtmlElement = container
            .query_selector("[data-mobile-test='chat-input-queued-delete']")
            .unwrap()
            .expect("row is mounted directly, so Delete is present")
            .dyn_into()
            .unwrap();

        send_now.click();
        next_tick().await;
        delete.click();
        next_tick().await;
        next_tick().await;

        assert_eq!(
            crate::bridge::test_send_attempts(),
            0,
            "neither SendQueuedMessageNow nor CancelQueuedMessage may reach a \
             terminal instance stream"
        );
        let state = handle.borrow().as_ref().unwrap().clone();
        assert!(
            state.mobile_shell_error.get_untracked().is_none(),
            "a refused queued action must not surface a transport error either"
        );
        assert_eq!(
            state
                .agent_message_queue
                .with_untracked(|m| m.get(&dead_ref).map(|entries| entries.len())),
            Some(1),
            "refusing the actions must not mutate the server-owned queue"
        );

        // The same-id agent on the other host is untouched and still live, so
        // the guard cannot have matched on AgentId alone.
        assert!(
            state.agents.with_untracked(|agents| agents
                .iter()
                .any(|a| a.local_host_id == live_ref.local_host_id
                    && a.agent_id == live_ref.agent_id
                    && a.fatal_error.is_none())),
            "the identically-named agent on host-2 must remain live"
        );
        assert!(agent_ref_is_fatal(&state, &dead_ref));
        assert!(
            !agent_ref_is_fatal(&state, &live_ref),
            "fatality is host-scoped; an id-only check would fail here"
        );
    }

    /// Without a forkable session there is no in-context recovery, but the
    /// composer menu stays available without quietly re-opening same-actor Send.
    #[wasm_bindgen_test]
    async fn terminated_agent_without_a_session_offers_no_send_and_no_fork() {
        let container = make_container();
        let _state = mount_terminated_agent(&container, false);
        next_tick().await;
        type_text(&container, "please continue");
        next_tick().await;

        let p = primary(&container);
        assert_eq!(p.text_content().unwrap_or_default().trim(), "Terminated");
        assert!(p.get_attribute("aria-disabled").as_deref() == Some("true"));
        assert!(
            !menu_trigger(&container).has_attribute("disabled"),
            "attachments remain available even though Fork + send is absent"
        );
        open_menu(&container).await;
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu']")
                .unwrap()
                .is_none(),
            "no actions means no empty popup or blocking backdrop"
        );
        assert!(
            container
                .query_selector("[data-mobile-test='chat-send-menu-backdrop']")
                .unwrap()
                .is_none()
        );
    }
    #[wasm_bindgen_test]
    async fn a_running_turn_lights_the_composer_rim_and_idle_puts_it_out() {
        crate::components::test_styles::ensure_styles_loaded();
        let host = LocalHostId("host-1".to_owned());
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
        };
        let state = AppState::new();
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-1".to_owned()),
        }));
        crate::dispatch::apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::TypingStatusChanged(true),
        );
        let container = make_container();
        container.style().set_property("width", "390px").unwrap();
        let mount_state = state.clone();
        let _h = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        let ring = |container: &HtmlElement| {
            container
                .query_selector("[data-mobile-test='chat-thinking-ring']")
                .unwrap()
        };
        let capsule = container
            .query_selector("[data-mobile-test='chat-input-capsule']")
            .unwrap()
            .expect("composer capsule");
        let ring_el = ring(&container).expect("a running turn draws the ring");

        // The ring traces the whole capsule, not one of its edges.
        let capsule_box = capsule.get_bounding_client_rect();
        let ring_box = ring_el.get_bounding_client_rect();
        for (edge, ring_edge, capsule_edge) in [
            ("left", ring_box.left(), capsule_box.left()),
            ("right", ring_box.right(), capsule_box.right()),
            ("top", ring_box.top(), capsule_box.top()),
            ("bottom", ring_box.bottom(), capsule_box.bottom()),
        ] {
            assert!(
                (ring_edge - capsule_edge).abs() < 1.0,
                "the ring hugs the capsule's {edge} edge ({ring_edge} vs {capsule_edge})"
            );
        }

        let window = web_sys::window().unwrap();
        let capsule_radius = window
            .get_computed_style(&capsule)
            .unwrap()
            .expect("capsule style")
            .get_property_value("border-top-left-radius")
            .unwrap();
        let capsule_radius: f64 = capsule_radius
            .trim_end_matches("px")
            .parse()
            .expect("capsule radius in px");
        let style = window.get_computed_style(&ring_el).unwrap().unwrap();
        let prop = |name: &str| style.get_property_value(name).unwrap();
        assert_eq!(prop("pointer-events"), "none");
        assert_eq!(prop("filter"), "none", "no glowing orbit");
        assert_eq!(prop("padding-top"), "1px", "a one-pixel edge");
        assert_eq!(
            prop("mask-composite"),
            "exclude, exclude",
            "the center is cut out"
        );
        assert_eq!(prop("background-size"), "200% 100%");
        assert_eq!(prop("animation-duration"), "1.6s");
        assert_eq!(prop("animation-timing-function"), "ease-in-out");
        assert_eq!(prop("animation-iteration-count"), "infinite");
        let radius: f64 = prop("border-top-left-radius")
            .trim_end_matches("px")
            .parse()
            .expect("radius in px");
        assert!((radius - capsule_radius).abs() < 0.01);
        let seek = js_sys::Function::new_with_args(
            "element, time",
            "const animation = element.getAnimations()[0]; animation.pause(); animation.currentTime = time;",
        );
        for (time, position) in [(0, "100% 0px"), (800, "0% 0px"), (1600, "100% 0px")] {
            seek.call2(&wasm_bindgen::JsValue::NULL, &ring_el, &time.into())
                .unwrap();
            assert_eq!(prop("background-position"), position, "horizontal sweep");
        }
        for (theme, accent) in [("light", "rgb(0, 108, 118)"), ("dark", "rgb(0, 122, 204)")] {
            container.set_attribute("data-theme", theme).unwrap();
            let gradient = prop("background-image");
            assert_eq!(
                gradient,
                format!(
                    "linear-gradient(90deg, rgba(0, 0, 0, 0) 0%, {accent} 40%, {accent} 60%, rgba(0, 0, 0, 0) 100%)"
                ),
                "one selected-theme accent fades through transparent edges"
            );
        }

        let field: web_sys::HtmlTextAreaElement = container
            .query_selector("[data-mobile-test='chat-input']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        type_text(&container, "Keep this draft");
        for native in [false, true] {
            if native {
                container.set_attribute("data-native-host", "").unwrap();
            } else {
                container.remove_attribute("data-native-host").unwrap();
            }
            for width in [320, 390, 820] {
                container
                    .style()
                    .set_property("width", &format!("{width}px"))
                    .unwrap();
                field.focus().unwrap();
                next_tick().await;
                let bounds = capsule.get_bounding_client_rect();
                let outline = ring(&container).unwrap().get_bounding_client_rect();
                for (actual, expected) in [
                    (outline.left(), bounds.left()),
                    (outline.right(), bounds.right()),
                    (outline.top(), bounds.top()),
                    (outline.bottom(), bounds.bottom()),
                ] {
                    assert!(
                        (actual - expected).abs() < 0.5,
                        "working rim follows the composer at every width"
                    );
                }
                let focused_shadow = window
                    .get_computed_style(&capsule)
                    .unwrap()
                    .unwrap()
                    .get_property_value("box-shadow")
                    .unwrap();
                field.blur().unwrap();
                assert_eq!(
                    focused_shadow,
                    window
                        .get_computed_style(&capsule)
                        .unwrap()
                        .unwrap()
                        .get_property_value("box-shadow")
                        .unwrap(),
                    "focus must not cover the moving edge with solid accent"
                );
                crate::dispatch::apply_chat_event(
                    &state,
                    &agent_ref,
                    protocol::ChatEvent::TypingStatusChanged(false),
                );
                next_tick().await;
                assert!(ring(&container).is_none(), "typed idle removes the rim");
                assert!(
                    (capsule.get_bounding_client_rect().height() - bounds.height()).abs() < 0.5,
                    "working must add no vertical space"
                );
                assert_eq!(field.value(), "Keep this draft");
                crate::dispatch::apply_chat_event(
                    &state,
                    &agent_ref,
                    protocol::ChatEvent::TypingStatusChanged(true),
                );
                next_tick().await;
            }
        }
        let ring_el = ring(&container).unwrap();
        let reduced = js_sys::Function::new_with_args("ring", r#"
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
        "#).call1(&wasm_bindgen::JsValue::NULL, &ring_el).unwrap();
        let reduced = js_sys::Array::from(&reduced);
        assert!(reduced.get(0).as_f64().unwrap() >= 1.0);
        assert_eq!(reduced.get(1).as_string().unwrap(), "none");
        assert_eq!(reduced.get(2).as_string().unwrap(), "none");
        assert_eq!(reduced.get(3).as_string().unwrap(), "0.45");
        let announcement = container
            .query_selector("[data-mobile-test='chat-working-announcement']")
            .unwrap()
            .unwrap();
        assert_eq!(
            announcement.get_attribute("role").as_deref(),
            Some("status")
        );
        assert_eq!(announcement.text_content().unwrap(), "Working");
        assert!(
            announcement.get_bounding_client_rect().height() <= 1.0,
            "status is accessible, not a new visible row"
        );
        crate::dispatch::apply_chat_event(
            &state,
            &agent_ref,
            protocol::ChatEvent::TypingStatusChanged(false),
        );
        let other = AgentRef {
            local_host_id: host,
            agent_id: AgentId("other-working-agent".into()),
        };
        crate::dispatch::apply_chat_event(
            &state,
            &other,
            protocol::ChatEvent::TypingStatusChanged(true),
        );
        next_tick().await;
        assert!(
            ring(&container).is_none(),
            "another agent's work never lights this composer"
        );
        assert_eq!(announcement.text_content().unwrap(), "");
    }

    #[wasm_bindgen_test]
    async fn photo_compression_toggle_defaults_on_and_preserves_full_size_when_disabled() {
        let _send_guard = crate::bridge::test_capture_sends();
        let state = AppState::new();
        let host = LocalHostId("host-photo-compress".to_owned());
        let agent_ref = AgentRef {
            local_host_id: host.clone(),
            agent_id: AgentId("agent-photo-compress".to_owned()),
        };
        state.active_local_host_id.set(Some(host.clone()));
        state.active_agent.set(Some(crate::state::ActiveAgentRef {
            local_host_id: host.clone(),
            agent_id: agent_ref.agent_id.clone(),
        }));
        state.agents.set(vec![AgentInfo {
            owner: None,
            local_host_id: host.clone(),
            agent_id: agent_ref.agent_id.clone(),
            name: "Photo agent".to_owned(),
            origin: AgentOrigin::User,
            backend_kind: BackendKind::Claude,
            workspace_roots: Vec::new(),
            project_id: None,
            parent_agent_id: None,
            session_id: Some(SessionId("sess-photo".to_owned())),
            custom_agent_id: None,
            created_at_ms: 0,
            instance_stream: StreamPath("/agent/agent-photo-compress/s1".to_owned()),
            started: true,
            fatal_error: None,
            review_recipient: false,
        }]);

        let container = make_container();
        let mount_state = state.clone();
        let _mount = mount_to(container.clone(), move || {
            provide_context(mount_state);
            view! { <ChatInput /> }
        });
        next_tick().await;

        assert!(
            container
                .query_selector("[data-mobile-test='chat-photo-compress']")
                .unwrap()
                .is_none(),
            "Compress images toggle must not appear before a photo is in the draft"
        );

        // Generate a real 2400x1600 opaque noisy PNG via canvas and attach it through
        // the real file input so the browser decode + resize + JPEG re-encode path runs.
        let attach_large_png = js_sys::Function::new_with_args(
            "root",
            r#"
            return new Promise((resolve, reject) => {
                const canvas = document.createElement('canvas');
                canvas.width = 2400;
                canvas.height = 1600;
                const ctx = canvas.getContext('2d');
                const img = ctx.createImageData(canvas.width, canvas.height);
                const data = img.data;
                let seed = 1337;
                for (let i = 0; i < data.length; i += 4) {
                    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
                    data[i] = (seed >> 16) & 255;
                    data[i + 1] = ((seed >> 8) ^ (i & 255)) & 255;
                    data[i + 2] = (seed ^ ((i >> 2) & 255)) & 255;
                    data[i + 3] = 255;
                }
                ctx.putImageData(img, 0, 0);
                const dataUrl = canvas.toDataURL('image/png');
                const b64 = dataUrl.split(';base64,')[1];
                const raw = Uint8Array.from(atob(b64), c => c.charCodeAt(0));
                const observer = new MutationObserver(() => {
                    if (root.querySelector('[data-mobile-test="chat-photo-tray"] img')) {
                        observer.disconnect();
                        resolve(b64);
                    } else {
                        const errEl = root.querySelector('[data-mobile-test="chat-photo-error"]');
                        if (errEl) {
                            observer.disconnect();
                            reject(new Error(errEl.textContent));
                        }
                    }
                });
                observer.observe(root, { childList: true, subtree: true, characterData: true });
                const transfer = new DataTransfer();
                transfer.items.add(new File([raw], 'large-asset.png', { type: 'image/png' }));
                const input = root.querySelector('[data-mobile-test="chat-photo-input"]');
                input.files = transfer.files;
                input.dispatchEvent(new Event('change', { bubbles: true }));
            });
            "#,
        );
        let original_b64 = JsFuture::from(js_sys::Promise::from(
            attach_large_png
                .call1(&wasm_bindgen::JsValue::NULL, &container)
                .unwrap(),
        ))
        .await
        .expect("large PNG attachment should succeed")
        .as_string()
        .unwrap();

        let toggle: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='chat-photo-compress']")
            .unwrap()
            .expect("Compress images toggle must appear once a photo is attached")
            .dyn_into()
            .unwrap();
        assert!(
            toggle.checked(),
            "Compress images toggle must default to enabled"
        );

        let send_btn: HtmlElement = container
            .query_selector("[data-mobile-test='chat-send']")
            .unwrap()
            .unwrap()
            .dyn_into()
            .unwrap();
        send_btn.click();
        next_tick().await;
        next_tick().await;

        let sent = crate::bridge::test_sent_lines();
        assert_eq!(sent.len(), 1, "first send should emit one frame");
        let compressed_frame: serde_json::Value = serde_json::from_str(&sent[0]).unwrap();
        let compressed_img = &compressed_frame["payload"]["input"]["images"][0];
        assert_eq!(
            compressed_img["media_type"].as_str(),
            Some("image/jpeg"),
            "opaque oversized PNG should compress to image/jpeg when Compress images is enabled"
        );
        let compressed_len = compressed_img["data"].as_str().unwrap().len();
        assert!(
            compressed_len < original_b64.len() / 2,
            "compressed payload ({compressed_len}) must be significantly smaller than original ({})",
            original_b64.len()
        );

        // Attach the same large PNG again, disable compression, and confirm full-size PNG is sent.
        let _ = JsFuture::from(js_sys::Promise::from(
            attach_large_png
                .call1(&wasm_bindgen::JsValue::NULL, &container)
                .unwrap(),
        ))
        .await
        .expect("second large PNG attachment should succeed");

        let toggle: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='chat-photo-compress']")
            .unwrap()
            .expect("toggle must reappear for the new draft")
            .dyn_into()
            .unwrap();
        assert!(
            toggle.checked(),
            "toggle must reset to enabled for a fresh draft"
        );
        toggle.click();
        next_tick().await;
        assert!(
            !toggle.checked(),
            "clicking toggle must disable compression"
        );

        send_btn.click();
        next_tick().await;
        next_tick().await;

        let sent = crate::bridge::test_sent_lines();
        assert_eq!(sent.len(), 2, "second send should emit a second frame");
        let full_frame: serde_json::Value = serde_json::from_str(&sent[1]).unwrap();
        let full_img = &full_frame["payload"]["input"]["images"][0];
        assert_eq!(
            full_img["media_type"].as_str(),
            Some("image/png"),
            "disabling Compress images must preserve the original media_type"
        );
        assert_eq!(
            full_img["data"].as_str(),
            Some(original_b64.as_str()),
            "disabling Compress images must send the exact full-size original bytes"
        );

        // Oversized uncompressed draft fails fast with a clear inline error instead of sending.
        state.chat_compress_images.set(false);
        state.chat_images.set(vec![PendingImage {
            name: "huge.png".to_owned(),
            media_type: "image/png".to_owned(),
            data: "A".repeat(protocol::framing::MAX_LOGICAL_HEADER),
            compression: ImageCompressionState::NotApplicable,
        }]);
        next_tick().await;
        send_btn.click();
        next_tick().await;
        assert_eq!(
            crate::bridge::test_sent_lines().len(),
            2,
            "over-limit draft must be refused before transport"
        );
        let error_text = container
            .query_selector("[data-mobile-test='chat-photo-error']")
            .unwrap()
            .expect("inline attachment error must render")
            .text_content()
            .unwrap_or_default();
        assert!(
            error_text.contains("Compress images"),
            "error should guide the user to enable Compress images when off: {error_text}"
        );

        // An image whose canvas decode/compression fails must surface an explicit inline
        // error and block sending while Compress images is on (never silently falling back
        // to the original), while still allowing the user to disable Compress images and
        // send the original bytes explicitly.
        state.chat_images.set(Vec::new());
        state.chat_compress_images.set(true);
        next_tick().await;
        let attach_uncompressible_png = js_sys::Function::new_with_args(
            "root",
            r#"
            return new Promise((resolve) => {
                const observer = new MutationObserver(() => {
                    const errEl = root.querySelector('[data-mobile-test="chat-photo-error"]');
                    if (errEl && errEl.textContent) {
                        observer.disconnect();
                        resolve(errEl.textContent);
                    }
                });
                observer.observe(root, { childList: true, subtree: true, characterData: true });
                const transfer = new DataTransfer();
                transfer.items.add(new File([new Uint8Array([1, 2, 3, 4])], 'broken.png', { type: 'image/png' }));
                const input = root.querySelector('[data-mobile-test="chat-photo-input"]');
                input.files = transfer.files;
                input.dispatchEvent(new Event('change', { bubbles: true }));
            });
            "#,
        );
        let corrupt_error = JsFuture::from(js_sys::Promise::from(
            attach_uncompressible_png
                .call1(&wasm_bindgen::JsValue::NULL, &container)
                .unwrap(),
        ))
        .await
        .expect("compression failure must surface an inline attachment error")
        .as_string()
        .unwrap();
        assert!(
            corrupt_error.contains("Failed to compress broken.png"),
            "compression failure must explain why it failed: {corrupt_error}"
        );
        send_btn.click();
        next_tick().await;
        assert_eq!(
            crate::bridge::test_sent_lines().len(),
            2,
            "compression failure must block sending while Compress images is enabled"
        );
        let toggle: web_sys::HtmlInputElement = container
            .query_selector("[data-mobile-test='chat-photo-compress']")
            .unwrap()
            .expect("Compress images toggle must remain available to opt into original bytes")
            .dyn_into()
            .unwrap();
        toggle.click();
        next_tick().await;
        send_btn.click();
        next_tick().await;
        next_tick().await;
        let sent = crate::bridge::test_sent_lines();
        assert_eq!(
            sent.len(),
            3,
            "disabling Compress images must allow sending the original bytes explicitly"
        );
        let original_frame: serde_json::Value = serde_json::from_str(&sent[2]).unwrap();
        assert_eq!(
            original_frame["payload"]["input"]["images"][0]["data"].as_str(),
            Some("AQIDBA=="),
            "disabling Compress images must transmit the exact original bytes"
        );
    }
}
