use std::cell::{Cell, RefCell};

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::bridge;
use crate::components::center_zone::{CenterWorkspaceWidth, workspace_width};
use crate::components::command_palette::{CommandPalette, execute_command, global_command_for};
use crate::components::feedback_modal::FeedbackModal;
use crate::components::header::Header;
use crate::components::help_tour::HelpTour;
use crate::components::host_browser::HostBrowser;
use crate::components::hover_popover::HoverPopover;
use crate::components::project_rail::ProjectRail;
use crate::components::settings_panel::{SettingsPanel, restore_appearance};
use crate::components::workbench::Workbench;
use crate::components::workflows_panel::WorkflowRunModal;
use crate::devtools;
use crate::dispatch::dispatch_envelope;
use crate::send::send_frame;
use crate::state::{AppState, CENTER_SPLIT_RATIO_STORAGE_KEY, ConnectionStatus, SplitRatio, TabId};

use protocol::{
    Envelope, FrameKind, HelloPayload, PROTOCOL_VERSION, ProjectPath, ProjectRootPath, StreamPath,
    TYDE_VERSION,
};

fn generate_host_stream() -> StreamPath {
    let id = (js_sys::Math::random() * 1_000_000_000.0) as u64;
    StreamPath(format!("/host/{id}"))
}

/// Yield once to the browser event loop so any pending paint/layout work
/// runs before we resume. Wasm has no real background threads; this is the
/// closest we get to "after the next frame."
async fn yield_to_browser() {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

struct EventListenerHandle {
    window: web_sys::Window,
    event: &'static str,
    callback: wasm_bindgen::closure::Closure<dyn Fn(web_sys::Event)>,
}

impl EventListenerHandle {
    fn remove(self) {
        let _ = self.window.remove_event_listener_with_callback(
            self.event,
            self.callback.as_ref().unchecked_ref(),
        );
    }
}

struct DocumentEventListenerHandle {
    document: web_sys::Document,
    event: &'static str,
    callback: wasm_bindgen::closure::Closure<dyn Fn(web_sys::Event)>,
}

impl DocumentEventListenerHandle {
    fn remove(self) {
        let _ = self.document.remove_event_listener_with_callback(
            self.event,
            self.callback.as_ref().unchecked_ref(),
        );
    }
}

/// A window listener registered in the **capture** phase (removal must pass the
/// same `capture` flag, hence a distinct handle type).
struct CaptureEventListenerHandle {
    window: web_sys::Window,
    event: &'static str,
    callback: wasm_bindgen::closure::Closure<dyn Fn(web_sys::Event)>,
}

impl CaptureEventListenerHandle {
    fn remove(self) {
        let _ = self.window.remove_event_listener_with_callback_and_bool(
            self.event,
            self.callback.as_ref().unchecked_ref(),
            true,
        );
    }
}

thread_local! {
    static APP_LISTENERS_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static APP_LISTENER_TOKEN: Cell<u64> = const { Cell::new(0) };
    static HOST_LISTENER_HANDLES: RefCell<Vec<bridge::UnlistenHandle>> = const { RefCell::new(Vec::new()) };
    static SETTINGS_MENU_LISTENER_HANDLE: RefCell<Option<bridge::UnlistenHandle>> = const { RefCell::new(None) };
    static MEMORY_OWNER_READER: RefCell<Option<crate::perf::MemoryOwnerReader>> = const { RefCell::new(None) };
    static DEVTOOLS_LISTENER_HANDLE: RefCell<Option<bridge::UnlistenHandle>> = const { RefCell::new(None) };
    static KEYDOWN_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static KEYUP_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static BLUR_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static FOCUS_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static PAGE_SHOW_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static PAGE_HIDE_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static VISIBILITY_LISTENER_HANDLE: RefCell<Option<DocumentEventListenerHandle>> = const { RefCell::new(None) };
    static CLICK_LISTENER_HANDLE: RefCell<Option<EventListenerHandle>> = const { RefCell::new(None) };
    static FILE_DROP_LISTENER_HANDLES: RefCell<Vec<EventListenerHandle>> = const { RefCell::new(Vec::new()) };
    static HOVER_DISMISS_LISTENER_HANDLES: RefCell<Vec<CaptureEventListenerHandle>> = const { RefCell::new(Vec::new()) };
}

fn set_app_listeners_active(active: bool) {
    APP_LISTENERS_ACTIVE.with(|value| value.set(active));
}

fn app_listeners_active() -> bool {
    APP_LISTENERS_ACTIVE.with(Cell::get)
}

fn begin_app_listener_lifecycle() -> u64 {
    clear_app_listeners();
    APP_LISTENER_TOKEN.with(|token| {
        let next = token.get().wrapping_add(1);
        token.set(next);
        next
    })
}

fn app_listener_token_is_current(token: u64) -> bool {
    app_listeners_active() && APP_LISTENER_TOKEN.with(|current| current.get() == token)
}

/// `pub(crate)` so a test that installed the global listeners can take them down
/// again. They live in thread-locals shared by the whole wasm test binary, so a
/// leaked listener would fire against a stale `AppState` in later tests.
pub(crate) fn clear_app_listeners() {
    set_app_listeners_active(false);
    MEMORY_OWNER_READER.with(|reader| {
        reader.borrow_mut().take();
    });
    HOST_LISTENER_HANDLES.with(|handles| {
        for handle in handles.borrow_mut().drain(..) {
            handle.remove();
        }
    });
    SETTINGS_MENU_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    DEVTOOLS_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    KEYDOWN_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    KEYUP_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    BLUR_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    FOCUS_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    PAGE_SHOW_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    PAGE_HIDE_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    VISIBILITY_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    CLICK_LISTENER_HANDLE.with(|handle| {
        if let Some(handle) = handle.borrow_mut().take() {
            handle.remove();
        }
    });
    FILE_DROP_LISTENER_HANDLES.with(|handles| {
        for handle in handles.borrow_mut().drain(..) {
            handle.remove();
        }
    });
    HOVER_DISMISS_LISTENER_HANDLES.with(|handles| {
        for handle in handles.borrow_mut().drain(..) {
            handle.remove();
        }
    });
}

pub(crate) fn cleanup_app_lifecycle() {
    clear_app_listeners();
}

fn keyboard_event_is_cmd_modifier(ev: &web_sys::KeyboardEvent) -> bool {
    ev.ctrl_key() || ev.meta_key() || matches!(ev.key().as_str(), "Control" | "Meta")
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|window| window.local_storage().ok().flatten())
}

/// The split ratio is the only piece of center-zone layout that survives a
/// reload (dev-docs/32 §6). Topology, focus, tabs, and resource placement are
/// deliberately not persisted, so a cold start cannot resurrect a phantom pane
/// or a stale resource. A stored value is clamped on the way in, so a
/// hand-edited or stale entry can never produce an unusable pane.
fn restore_center_split_ratio(state: &AppState) {
    let Some(storage) = local_storage() else {
        return;
    };
    let Ok(Some(raw)) = storage.get_item(CENTER_SPLIT_RATIO_STORAGE_KEY) else {
        return;
    };
    match raw.parse::<f64>() {
        Ok(value) => state.center_split_ratio.set(SplitRatio::new(value)),
        Err(error) => {
            log::warn!("ignoring unparseable stored center split ratio {raw:?}: {error}");
        }
    }
}

fn persist_center_split_ratio(ratio: SplitRatio) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(CENTER_SPLIT_RATIO_STORAGE_KEY, &ratio.get().to_string());
    }
}

/// `pub(crate)` so component tests can install the *real* global handler rather
/// than a stand-in. The Escape interaction between this listener and a modal's own
/// keydown handler is a genuine integration, and a dialog-only fixture cannot see
/// it — which is exactly how the "Escape closes the whole Settings overlay" defect
/// survived a green test suite.
pub(crate) fn install_keydown_listener(state: AppState, workspace_width: CenterWorkspaceWidth) {
    KEYDOWN_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });

    let callback = Closure::<dyn Fn(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let _diagnostic = crate::perf::UiSpan::new(crate::perf::UiOperation::GlobalKeydown, 0, 0);
        let Ok(ev) = ev.dyn_into::<web_sys::KeyboardEvent>() else {
            return;
        };
        let ctrl_or_meta = ev.ctrl_key() || ev.meta_key();
        if keyboard_event_is_cmd_modifier(&ev) {
            state.cmd_held.set(true);
        }
        // Mid-composition keystrokes belong to the IME, not to us. Every
        // binding below is a Ctrl/Cmd chord, so none of them competes with
        // ordinary text entry in an input, textarea, or the chat composer —
        // and Command/Ctrl+Enter is deliberately *not* bound here: it stays
        // element-scoped (palette/explorer/search rows open to the side, the
        // composer sends or steers) per dev-docs/32 §12.
        if ev.is_composing() {
            return;
        }
        // The global chords are *generated* from the command table's `Global`
        // bindings — this handler cannot claim a chord the table did not
        // declare global, which is what keeps `Command/Ctrl+Enter` (the
        // composer's send/steer) out of the window scope by construction rather
        // than by discipline.
        if let Some(command) = global_command_for(&ev) {
            ev.prevent_default();
            execute_command(&state, command, workspace_width.get_untracked());
            return;
        }
        match ev.key().as_str() {
            key if ctrl_or_meta && ev.shift_key() && key.eq_ignore_ascii_case("f") => {
                ev.prevent_default();
                crate::actions::open_search_panel(&state);
            }
            "k" if ctrl_or_meta => {
                ev.prevent_default();
                state.command_palette_open.update(|v| *v = !*v);
            }
            "f" if ctrl_or_meta => {
                ev.prevent_default();
                state.find_bar_open.update(|v| *v = !*v);
            }
            "F12" if ev.shift_key() => {
                // Find-references from the caret in the focused file view.
                ev.prevent_default();
                crate::components::file_view::find_references_from_current_selection(&state);
            }
            "F12" => {
                // Go-to-definition from the caret in the focused file view.
                ev.prevent_default();
                crate::components::file_view::navigate_from_current_selection(&state);
            }
            "Escape" => {
                // Escape is the one binding here that nested handlers also claim,
                // and it dismisses one layer at a time. A component that has
                // already called `prevent_default()` has said it handled this
                // Escape — dismissing *its* layer — so the global must not go on
                // to dismiss another one underneath. Without this, Escape inside a
                // modal in Settings closed the modal and the whole Settings
                // overlay in a single keypress.
                //
                // Every layer this arm owns still closes on Escape: the command
                // palette and find bar each close themselves and are unaffected,
                // and nothing inside Settings claims Escape except a modal that is
                // dismissing itself.
                if ev.default_prevented() {
                    return;
                }
                if state.command_palette_open.get_untracked() {
                    state.command_palette_open.set(false);
                } else if state.settings_open.get_untracked() {
                    state.settings_open.set(false);
                } else if state.find_bar_open.get_untracked() {
                    state.find_bar_open.set(false);
                }
            }
            _ => {}
        }
    });
    let window = web_sys::window().unwrap();
    let _ = window.add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref());
    KEYDOWN_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window,
            event: "keydown",
            callback,
        });
    });
}

fn install_keyup_listener(state: AppState) {
    KEYUP_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });

    let callback = Closure::<dyn Fn(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let Ok(ev) = ev.dyn_into::<web_sys::KeyboardEvent>() else {
            return;
        };
        if keyboard_event_is_cmd_modifier(&ev) {
            state.cmd_held.set(ev.ctrl_key() || ev.meta_key());
        }
    });
    let window = web_sys::window().unwrap();
    let _ = window.add_event_listener_with_callback("keyup", callback.as_ref().unchecked_ref());
    KEYUP_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window,
            event: "keyup",
            callback,
        });
    });
}

fn install_cmd_stuck_clear_listeners(state: AppState) {
    BLUR_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });
    FOCUS_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });
    PAGE_SHOW_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });
    PAGE_HIDE_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });
    VISIBILITY_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });

    let blur_state = state.clone();
    let blur_callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_| {
        blur_state.flush_composer_drafts();
        blur_state.cmd_held.set(false);
        report_lifecycle("blur");
    });
    let window = web_sys::window().unwrap();
    let _ = window.add_event_listener_with_callback("blur", blur_callback.as_ref().unchecked_ref());
    BLUR_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window: window.clone(),
            event: "blur",
            callback: blur_callback,
        });
    });

    let focus_callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_| {
        report_lifecycle("focus");
    });
    let _ =
        window.add_event_listener_with_callback("focus", focus_callback.as_ref().unchecked_ref());
    FOCUS_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window: window.clone(),
            event: "focus",
            callback: focus_callback,
        });
    });

    let page_show_callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_| {
        report_lifecycle("page_show");
    });
    let _ = window
        .add_event_listener_with_callback("pageshow", page_show_callback.as_ref().unchecked_ref());
    PAGE_SHOW_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window: window.clone(),
            event: "pageshow",
            callback: page_show_callback,
        });
    });

    let page_hide_state = state.clone();
    let page_hide_callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_| {
        page_hide_state.flush_composer_drafts();
        report_lifecycle("page_hide");
    });
    let _ = window
        .add_event_listener_with_callback("pagehide", page_hide_callback.as_ref().unchecked_ref());
    PAGE_HIDE_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window,
            event: "pagehide",
            callback: page_hide_callback,
        });
    });

    let document = web_sys::window().unwrap().document().unwrap();
    let visibility_state = state;
    let document_for_callback = document.clone();
    let visibility_callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_| {
        if document_for_callback.hidden() {
            visibility_state.flush_composer_drafts();
            visibility_state.cmd_held.set(false);
            report_lifecycle("hidden");
        } else {
            report_lifecycle("visible");
        }
    });
    let _ = document.add_event_listener_with_callback(
        "visibilitychange",
        visibility_callback.as_ref().unchecked_ref(),
    );
    VISIBILITY_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(DocumentEventListenerHandle {
            document,
            event: "visibilitychange",
            callback: visibility_callback,
        });
    });
    report_lifecycle(
        if web_sys::window()
            .and_then(|window| window.document())
            .is_some_and(|document| document.hidden())
        {
            "hidden"
        } else {
            "visible"
        },
    );
}

fn report_lifecycle(event: &'static str) {
    spawn_local(async move {
        if let Err(error) = bridge::report_frontend_lifecycle(event).await {
            log::warn!("failed to report frontend lifecycle event: {error}");
        }
    });
}

/// Intercept link clicks inside rendered chat messages.
///
/// - File-like hrefs are opened in the Tyde file viewer.
/// - External URLs (http/https) are opened in the system browser.
/// - No link ever navigates the webview itself.
fn install_click_listener(state: AppState) {
    CLICK_LISTENER_HANDLE.with(|slot| {
        if let Some(existing) = slot.borrow_mut().take() {
            existing.remove();
        }
    });

    let callback = Closure::<dyn Fn(web_sys::Event)>::new(move |ev: web_sys::Event| {
        let Some(target) = ev.target() else { return };

        // Walk up from the click target to find an <a> element.
        let anchor: Option<web_sys::HtmlAnchorElement> = {
            let mut node: Option<web_sys::Element> = target.dyn_into::<web_sys::Element>().ok();
            loop {
                match node {
                    None => break None,
                    Some(el) => {
                        if let Ok(a) = el.clone().dyn_into::<web_sys::HtmlAnchorElement>() {
                            break Some(a);
                        }
                        node = el.parent_element();
                    }
                }
            }
        };

        let Some(anchor) = anchor else { return };

        // Only intercept links inside rendered chat content.
        let in_chat = anchor.closest(".chat-card-body").ok().flatten().is_some();
        if !in_chat {
            return;
        }

        let href = anchor.get_attribute("href").unwrap_or_default();
        if href.is_empty() {
            return;
        }

        ev.prevent_default();

        if is_external_href(&href) {
            spawn_local(async move {
                if let Err(err) = bridge::open_external_url(href.clone()).await {
                    log::warn!("failed to open external chat link {href}: {err}");
                }
            });
        } else {
            let project = state.active_project_info_untracked();
            let path = project
                .as_ref()
                .and_then(|project| resolve_chat_file_href(&href, &project.project));
            if let Some(path) = path {
                crate::actions::open_project_path(&state, path);
            } else {
                log::warn!("ignoring unsupported chat link target: {href}");
            }
        }
    });

    let window = web_sys::window().unwrap();
    let _ = window.add_event_listener_with_callback("click", callback.as_ref().unchecked_ref());
    CLICK_LISTENER_HANDLE.with(|slot| {
        slot.borrow_mut().replace(EventListenerHandle {
            window,
            event: "click",
            callback,
        });
    });
}

/// Dismiss the code-intel hover popover on **any** press anywhere in the app
/// (left click or context menu). Registered in the capture phase so a
/// component that stops propagation — tab strips, context menus — can never
/// strand an open popover floating over unrelated content. Public within the
/// crate so wasm tests can install it against a fixture state.
pub(crate) fn install_hover_dismiss_listeners(state: AppState) {
    HOVER_DISMISS_LISTENER_HANDLES.with(|handles| {
        for handle in handles.borrow_mut().drain(..) {
            handle.remove();
        }
    });

    let window = web_sys::window().unwrap();
    let mut handles = Vec::new();
    for event in ["mousedown", "contextmenu"] {
        let state = state.clone();
        let callback = Closure::<dyn Fn(web_sys::Event)>::new(move |_ev: web_sys::Event| {
            crate::actions::dismiss_hover(&state);
        });
        let _ = window.add_event_listener_with_callback_and_bool(
            event,
            callback.as_ref().unchecked_ref(),
            true,
        );
        handles.push(CaptureEventListenerHandle {
            window: window.clone(),
            event,
            callback,
        });
    }
    HOVER_DISMISS_LISTENER_HANDLES.with(|slot| {
        *slot.borrow_mut() = handles;
    });
}

fn is_external_href(href: &str) -> bool {
    let Some((scheme, _)) = href.split_once(':') else {
        return false;
    };

    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("mailto")
}

pub(crate) fn drag_event_offers_external_files(ev: &web_sys::DragEvent) -> bool {
    let Some(data_transfer) = ev.data_transfer() else {
        return false;
    };

    if data_transfer.types().iter().any(|value| {
        value.as_string().is_some_and(|offered_type| {
            offered_type.eq_ignore_ascii_case("Files")
                || offered_type.eq_ignore_ascii_case("text/uri-list")
        })
    }) {
        return true;
    }

    data_transfer
        .files()
        .is_some_and(|files| files.length() > 0)
}

pub(crate) fn install_file_drop_navigation_guard() {
    FILE_DROP_LISTENER_HANDLES.with(|handles| {
        for handle in handles.borrow_mut().drain(..) {
            handle.remove();
        }
    });

    let window = web_sys::window().unwrap();
    let mut handles = Vec::new();
    for event in ["dragover", "drop"] {
        let callback = Closure::<dyn Fn(web_sys::Event)>::new(move |ev: web_sys::Event| {
            if ev
                .dyn_ref::<web_sys::DragEvent>()
                .is_some_and(drag_event_offers_external_files)
            {
                ev.prevent_default();
            }
        });
        let _ = window.add_event_listener_with_callback(event, callback.as_ref().unchecked_ref());
        handles.push(EventListenerHandle {
            window: window.clone(),
            event,
            callback,
        });
    }

    FILE_DROP_LISTENER_HANDLES.with(|slot| {
        slot.borrow_mut().extend(handles);
    });
}

fn resolve_chat_file_href(href: &str, project: &protocol::Project) -> Option<ProjectPath> {
    let project_roots = project.root_paths();
    let decoded = percent_decode_path(href).unwrap_or_else(|| href.to_owned());
    let normalized = project
        .host_path_for_runtime(&normalize_file_reference(&decoded)?)
        .ok()?;

    if let Some(path) = project_path_from_absolute(&normalized, &project_roots) {
        return Some(path);
    }

    if is_absolute_path(&normalized) {
        return None;
    }

    if project_roots.len() != 1 {
        return None;
    }
    let root = project_roots.first()?.clone();
    Some(ProjectPath {
        root,
        relative_path: normalized,
    })
}

fn normalize_file_reference(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }

    let without_scheme = trimmed.strip_prefix("file://").unwrap_or(trimmed);
    let without_fragment = without_scheme.split('#').next().unwrap_or(without_scheme);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let without_line_suffix = strip_trailing_line_suffix(without_query);
    let normalized = without_line_suffix
        .trim_start_matches("./")
        .replace('\\', "/");

    if normalized.trim().is_empty() {
        return None;
    }

    Some(normalized)
}

fn strip_trailing_line_suffix(path: &str) -> &str {
    let mut candidate = path;
    for _ in 0..2 {
        let Some((prefix, suffix)) = candidate.rsplit_once(':') else {
            break;
        };
        if suffix.chars().all(|ch| ch.is_ascii_digit()) {
            candidate = prefix;
        } else {
            break;
        }
    }
    candidate
}

fn project_path_from_absolute(
    path: &str,
    project_roots: &[ProjectRootPath],
) -> Option<ProjectPath> {
    for root in project_roots {
        let normalized_root = root.0.replace('\\', "/");
        if path == normalized_root {
            return None;
        }

        if let Some(rest) = path.strip_prefix(&normalized_root) {
            if !rest.starts_with('/') {
                continue;
            }
            let relative_path = rest.trim_start_matches('/');
            if relative_path.is_empty() {
                return None;
            }
            return Some(ProjectPath {
                root: root.clone(),
                relative_path: relative_path.to_owned(),
            });
        }
    }

    None
}

fn is_absolute_path(path: &str) -> bool {
    path.starts_with('/')
        || matches!(
            path.as_bytes(),
            [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()
        )
}

fn percent_decode_path(value: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(value.len());
    let mut chars = value.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        match byte {
            b'%' => {
                let high = chars.next()?;
                let low = chars.next()?;
                let decoded = (decode_hex_nibble(high)? << 4) | decode_hex_nibble(low)?;
                bytes.push(decoded);
            }
            _ => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).ok()
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// Only an active-tab change should update the hot set, not every rename or
// draft upgrade. Both panes' visible tabs are pinned by mounted_tab_ids.
pub(crate) fn install_tab_lru_effect(state: &AppState) {
    let center_zone = state.center_zone;
    let active_tab: Memo<Option<TabId>> =
        Memo::new(move |_| center_zone.with(|cz| cz.active_tab_id()));
    let state = state.clone();
    Effect::new(move |_| {
        if let Some(active) = active_tab.get() {
            state.bump_tab_lru(active);
        }
    });
}

#[component]
pub fn App() -> impl IntoView {
    let state = AppState::new();
    let app_shell_ref = NodeRef::<leptos::html::Div>::new();
    let frontend_ready_sent = StoredValue::new(false);
    restore_appearance(&state);
    // Reactive wiring is installed here, at the one place that mounts and
    // therefore has an executor, rather than inside the constructor.
    #[cfg(target_arch = "wasm32")]
    state.install_browser_effects();
    #[cfg(target_arch = "wasm32")]
    state.install_sidebar_persistence();
    provide_context(state.clone());
    let voice_support_state = state.clone();
    spawn_local(async move {
        let supported = voice_support_after_probe(
            voice_support_state.native_voice_supported.get_untracked(),
            bridge::voice_media_supported().await,
        );
        voice_support_state.native_voice_supported.set(supported);
    });
    // One measurement of the center workspace, shared by the center zone (which
    // measures it), the command palette, and the global shortcuts (which gate
    // split availability on it). The handle carries no signal of its own — it
    // resolves the one thread-local measurement — so parking it in the keydown
    // listener below cannot outlive anybody's reactive owner.
    let center_width = workspace_width();
    restore_center_split_ratio(&state);

    let ratio_state = state.clone();
    Effect::new(move |_| {
        persist_center_split_ratio(ratio_state.center_split_ratio.get());
    });

    let listener_token = begin_app_listener_lifecycle();
    MEMORY_OWNER_READER.with(|reader| {
        *reader.borrow_mut() = Some(crate::perf::MemoryOwnerReader::new(state.clone()));
    });
    set_app_listeners_active(true);
    on_cleanup(cleanup_app_lifecycle);

    // Pre-warm syntect AFTER first paint so the first file open / first
    // markdown render doesn't pay the ~50-200ms grammar-deserialization cost
    // synchronously. The setTimeout(0) yield lets the initial mount complete
    // before we touch the lazy statics.
    //
    // Same idea for the highlight Web Worker: spawn it eagerly here so the
    // ~700ms wasm-init in the worker context happens during idle time,
    // not when the user opens their first file. Without this the first
    // file pays the cold-start latency and shows uncoloured text for a
    // visibly-jarring second.
    spawn_local(async {
        yield_to_browser().await;
        crate::perf::startup_phase(crate::perf::FrontendStartupPhase::HighlightWarmupBegin);
        crate::syntax_highlight::warm_up();
        let _ = crate::highlight_worker::shared();
        crate::perf::startup_phase(crate::perf::FrontendStartupPhase::HighlightWarmupEnd);
    });
    Effect::new(move |_| {
        if app_shell_ref.get().is_none() || frontend_ready_sent.get_value() {
            return;
        }
        frontend_ready_sent.set_value(true);
        spawn_local(async {
            yield_to_browser().await;
            if let Err(error) = bridge::mark_frontend_ready().await {
                log::error!("failed to acknowledge frontend readiness: {error}");
                crate::components::header::report_user_error(format!(
                    "Tyde’s interface loaded, but the desktop shell did not acknowledge it. Restart Tyde. {error}"
                ));
            } else {
                crate::perf::startup_phase(crate::perf::FrontendStartupPhase::ReadyAcknowledged);
            }
        });
    });

    let state_for_startup = state.clone();
    Effect::new(move |_| {
        let state = state_for_startup.clone();
        let listener_token = listener_token;
        spawn_local(async move {
            initialize_hosts(state, listener_token).await;
        });
    });

    let state_for_devtools = state.clone();
    Effect::new(move |_| {
        let state = state_for_devtools.clone();
        let listener_token = listener_token;
        spawn_local(async move {
            match devtools::install_listener(state).await {
                Ok(handle) => {
                    if app_listener_token_is_current(listener_token) {
                        DEVTOOLS_LISTENER_HANDLE.with(|slot| {
                            if let Some(existing) = slot.borrow_mut().replace(handle) {
                                existing.remove();
                            }
                        });
                    } else {
                        handle.remove();
                    }
                }
                Err(err) => {
                    log::error!("failed to install ui debug listener: {err}");
                }
            }
        });
    });

    let state_for_settings_menu = state.clone();
    Effect::new(move |_| {
        let state = state_for_settings_menu.clone();
        spawn_local(async move {
            match install_settings_menu_listener(state).await {
                Ok(handle) => {
                    if app_listener_token_is_current(listener_token) {
                        SETTINGS_MENU_LISTENER_HANDLE.with(|slot| {
                            if let Some(existing) = slot.borrow_mut().replace(handle) {
                                existing.remove();
                            }
                        });
                    } else {
                        handle.remove();
                    }
                }
                Err(error) => log::error!("failed to install Settings menu listener: {error}"),
            }
        });
    });

    install_tab_lru_effect(&state);

    let state_for_keys = state.clone();
    let state_for_keyup = state.clone();
    let state_for_cmd_clear = state.clone();
    let state_for_clicks = state.clone();
    Effect::new(move |_| {
        install_keydown_listener(state_for_keys.clone(), center_width);
    });
    Effect::new(move |_| {
        install_keyup_listener(state_for_keyup.clone());
    });
    Effect::new(move |_| {
        install_cmd_stuck_clear_listeners(state_for_cmd_clear.clone());
    });
    Effect::new(move |_| {
        install_click_listener(state_for_clicks.clone());
    });
    Effect::new(move |_| {
        install_file_drop_navigation_guard();
    });
    let state_for_hover_dismiss = state.clone();
    Effect::new(move |_| {
        install_hover_dismiss_listeners(state_for_hover_dismiss.clone());
    });

    view! {
        <div class="app-shell" node_ref=app_shell_ref>
            <Header />
            <crate::components::app_updates::AppUpdateRuntime />
            <crate::components::app_updates::UpdatePrompt />
            <AppBody />
            <CommandPalette />
            <WorkflowRunModal />
            <FeedbackModal />
            <HostBrowser />
            <crate::components::project_rail::ProjectEditor />
            <crate::components::people::AssignOwnerDialog />
            <HelpTour />
            <crate::components::home_view::GettingStarted />
            <HoverPopover />
            <crate::voice::VoiceRuntime />
        </div>
    }
}

#[component]
pub fn AppBody() -> impl IntoView {
    view! {
        <div class="app-body">
            <ProjectRail />
            <Workbench />
            <SettingsPanel />
        </div>
    }
}

fn voice_support_after_probe(current: bool, probe: Result<bool, String>) -> bool {
    match probe {
        Ok(false) => false,
        Ok(true) | Err(_) => current,
    }
}

async fn initialize_hosts(state: AppState, listener_token: u64) {
    let handles = match install_host_listeners(state.clone()).await {
        Ok(handles) => handles,
        Err(error) => {
            log::error!("failed to install host listeners: {error}");
            crate::components::header::report_user_error(format!(
                "Tyde could not start its host event listeners. Restart Tyde. {error}"
            ));
            return;
        }
    };

    crate::perf::startup_phase(crate::perf::FrontendStartupPhase::HostListenersReady);

    if app_listener_token_is_current(listener_token) {
        HOST_LISTENER_HANDLES.with(|slot| {
            slot.borrow_mut().extend(handles);
        });
    } else {
        for handle in handles {
            handle.remove();
        }
        return;
    }

    refresh_configured_hosts(&state).await;
    crate::perf::startup_phase(crate::perf::FrontendStartupPhase::ConfiguredHostsRefreshReturned);

    if !app_listener_token_is_current(listener_token) {
        return;
    }

    let auto_connect_hosts = state
        .configured_hosts
        .get_untracked()
        .into_iter()
        .filter(|host| {
            host.auto_connect
                || matches!(host.transport, bridge::HostTransportConfig::LocalEmbedded)
        })
        .map(|host| host.id)
        .collect::<Vec<_>>();

    for host_id in auto_connect_hosts {
        let state = state.clone();
        spawn_local(async move { connect_one_host(state, host_id).await });
    }
    crate::perf::startup_phase(crate::perf::FrontendStartupPhase::HostConnectionsScheduled);
}

fn configured_host_label(state: &AppState, host_id: &str) -> Option<String> {
    state.configured_hosts.with_untracked(|hosts| {
        hosts
            .iter()
            .find(|host| host.id == host_id)
            .map(|host| host.label.clone())
    })
}

fn prepare_host_failure_message(label: Option<&str>, error: &str) -> String {
    match label {
        Some(label) => format!("Tyde could not prepare host “{label}”: {error}"),
        None => format!("Tyde could not prepare this host: {error}"),
    }
}

fn connect_host_failure_message(label: Option<&str>, error: &str) -> String {
    match label {
        Some(label) => format!("Tyde could not connect to host “{label}”: {error}"),
        None => format!("Tyde could not connect to this host: {error}"),
    }
}

fn reported_host_error_message(label: Option<&str>, error: &str) -> String {
    match label {
        Some(label) => format!("Host “{label}” reported an error. {error}"),
        None => format!("A host reported an error. {error}"),
    }
}

pub(crate) async fn install_settings_menu_listener(
    state: AppState,
) -> Result<bridge::UnlistenHandle, String> {
    bridge::listen_open_settings(move || {
        log::info!("app_menu event=open_settings_received");
        state.command_palette_open.set(false);
        state.settings_open.set(true);
    })
    .await
}

pub(crate) async fn install_host_listeners(
    state: AppState,
) -> Result<Vec<bridge::UnlistenHandle>, String> {
    let mut handles = Vec::with_capacity(5);

    let line_state = state.clone();
    handles.push(
        bridge::listen_host_line(move |event| {
            let mut diagnostic = crate::perf::UiSpan::new(
                crate::perf::UiOperation::HostReceive,
                event.line.len(),
                1,
            );
            if host_is_manually_disconnected(&line_state, &event.host_id) {
                return;
            }
            match serde_json::from_str::<Envelope>(&event.line) {
                Ok(envelope) => {
                    diagnostic.set_frame(envelope.kind);
                    log::trace!(
                        "host_frame_rx host={} stream={} seq={} kind={}",
                        event.host_id,
                        envelope.stream,
                        envelope.seq,
                        envelope.kind
                    );
                    dispatch_envelope(&line_state, &event.host_id, envelope)
                }
                Err(error) => {
                    log::error!(
                        "failed to parse envelope from host {}: {error}",
                        event.host_id
                    );
                    line_state.connection_statuses.update(|statuses| {
                        statuses.insert(
                            event.host_id.clone(),
                            ConnectionStatus::Error(format!(
                                "failed to parse host envelope: {error}"
                            )),
                        );
                    });
                }
            }
        })
        .await?,
    );

    let recovery_state = state.clone();
    handles.push(
        bridge::listen_host_recovery(move |event| {
            crate::components::header::resolve_host_warnings(&event.host_id);
            if !recovery_state
                .configured_hosts
                .with_untracked(|hosts| hosts.iter().any(|host| host.id == event.host_id))
                || matches!(
                    recovery_state
                        .connection_statuses
                        .get_untracked()
                        .get(&event.host_id),
                    Some(ConnectionStatus::Disconnected)
                )
            {
                return;
            }
            recovery_state.connection_statuses.update(|statuses| {
                statuses.insert(
                    event.host_id,
                    if event.connected {
                        ConnectionStatus::Connected
                    } else {
                        ConnectionStatus::Reconnecting {
                            attempt: event.attempt,
                            retry_in_seconds: event.retry_in_seconds,
                            message: event.message,
                        }
                    },
                );
            });
        })
        .await?,
    );

    let disconnect_state = state.clone();
    handles.push(
        bridge::listen_host_disconnected(move |event| {
            let state = disconnect_state.clone();
            let host_id = event.host_id;
            if !state
                .configured_hosts
                .with_untracked(|hosts| hosts.iter().any(|host| host.id == host_id))
            {
                return;
            }
            if matches!(
                state.connection_statuses.get_untracked().get(&host_id),
                Some(ConnectionStatus::Disconnected)
            ) {
                return;
            }
            state.connection_statuses.update(|statuses| {
                statuses.insert(
                    host_id.clone(),
                    ConnectionStatus::Reconnecting {
                        attempt: 1,
                        retry_in_seconds: 1,
                        message: "Refreshing connection…".into(),
                    },
                );
            });
            state.unconfirm_composer_submissions(&host_id);
            let epoch = state.cancel_host_connect(&host_id);
            spawn_local(async move {
                if wait_for_host_retry(&state, &host_id, epoch).await {
                    connect_one_host(state, host_id).await;
                }
            });
        })
        .await?,
    );

    let error_state = state.clone();
    handles.push(
        bridge::listen_host_error(move |event| {
            if host_is_manually_disconnected(&error_state, &event.host_id) {
                return;
            }
            log::error!("host {} error: {}", event.host_id, event.message);
            let label = configured_host_label(&error_state, &event.host_id);
            if error_state.connection_statuses.with_untracked(|statuses| {
                matches!(
                    statuses.get(&event.host_id),
                    Some(ConnectionStatus::Connected)
                )
            }) {
                // Host errors include failed voice operations on a still-live stream.
                crate::components::header::report_user_error(reported_host_error_message(
                    label.as_deref(),
                    &event.message,
                ));
                return;
            }
            error_state.connection_statuses.update(|statuses| {
                statuses.insert(event.host_id, ConnectionStatus::Error(event.message));
            });
        })
        .await?,
    );

    let warning_state = state.clone();
    handles.push(
        bridge::listen_host_warning(move |event| {
            if host_is_manually_disconnected(&warning_state, &event.host_id) {
                return;
            }
            if matches!(
                warning_state
                    .connection_statuses
                    .get_untracked()
                    .get(&event.host_id),
                Some(ConnectionStatus::Reconnecting { .. })
            ) {
                log::warn!(
                    "host {} reconnect diagnostic: {}",
                    event.host_id,
                    event.message
                );
                return;
            }
            let label = configured_host_label(&warning_state, &event.host_id);
            let message = match label {
                Some(label) => format!("Host “{label}” reported: {}", event.message),
                None => format!("A host reported: {}", event.message),
            };
            crate::components::header::hold_host_warning(&warning_state, event.host_id, message);
        })
        .await?,
    );

    let lifecycle_state = state.clone();
    handles.push(
        bridge::listen_host_lifecycle(move |event| {
            if host_is_manually_disconnected(&lifecycle_state, &event.host_id) {
                return;
            }
            if let host_config::RemoteHostLifecycleStatus::Snapshot { snapshot } = &event.status {
                let version = match &snapshot.running {
                    host_config::RemoteTydeRunningState::Managed { version } => Some(version),
                    _ => snapshot.current_link_version.as_ref(),
                };
                crate::components::app_updates::observe_server_version(&lifecycle_state, version);
            }
            lifecycle_state.host_lifecycle_statuses.update(|statuses| {
                statuses.insert(event.host_id, event.status);
            });
        })
        .await?,
    );

    Ok(handles)
}

pub async fn refresh_configured_hosts(state: &AppState) {
    match bridge::list_configured_hosts().await {
        Ok(store) => {
            state.configured_hosts.set(store.hosts.clone());
            state.selected_host_id.set(store.selected_host_id.clone());
            state.connection_statuses.update(|statuses| {
                statuses.retain(|host_id, _| store.hosts.iter().any(|host| &host.id == host_id));
                for host in &store.hosts {
                    statuses
                        .entry(host.id.clone())
                        .or_insert(ConnectionStatus::Disconnected);
                }
            });
            state.host_lifecycle_statuses.update(|statuses| {
                statuses.retain(|host_id, _| store.hosts.iter().any(|host| &host.id == host_id));
            });
        }
        Err(error) => {
            log::error!("failed to load configured hosts: {error}");
            crate::components::header::report_user_error(format!(
                "Tyde could not load the configured hosts, so setup cannot continue. {error}"
            ));
        }
    }
}

fn host_is_manually_disconnected(state: &AppState, host_id: &str) -> bool {
    state.connection_statuses.with_untracked(|statuses| {
        matches!(statuses.get(host_id), Some(ConnectionStatus::Disconnected))
    })
}

pub(crate) async fn disconnect_one_host(state: AppState, host_id: String) -> Result<(), String> {
    log::info!("host.disconnect.manual host={host_id}");
    batch(|| {
        state.cancel_host_connect(&host_id);
        state.connection_statuses.update(|statuses| {
            statuses.insert(host_id.clone(), ConnectionStatus::Disconnected);
        });
        state.clear_host_runtime(&host_id);
        state.clear_upgrade_attempted(&host_id);
    });
    bridge::disconnect_host(host_id).await
}

pub async fn connect_one_host(state: AppState, host_id: String) {
    let epoch = state.cancel_host_connect(&host_id);
    let mut attempt = 0u32;
    loop {
        attempt = attempt.saturating_add(1);
        connect_host_attempt(state.clone(), host_id.clone(), epoch).await;
        if state
            .host_connection_epochs
            .with_untracked(|epochs| epochs.get(&host_id).copied())
            != Some(epoch)
        {
            return;
        }
        let Some(ConnectionStatus::Error(message)) = state
            .connection_statuses
            .with_untracked(|statuses| statuses.get(&host_id).cloned())
        else {
            return;
        };
        log::warn!(
            "host.connect.retry host={host_id} attempt={attempt} delay_seconds=1 error={message}"
        );
        state.connection_statuses.update(|statuses| {
            statuses.insert(
                host_id.clone(),
                ConnectionStatus::Reconnecting {
                    attempt: attempt.saturating_add(1),
                    retry_in_seconds: 1,
                    message,
                },
            );
        });
        if !wait_for_host_retry(&state, &host_id, epoch).await {
            return;
        }
    }
}

async fn wait_for_host_retry(state: &AppState, host_id: &str, epoch: u64) -> bool {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 1000);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    state
        .host_connection_epochs
        .with_untracked(|epochs| epochs.get(host_id).copied())
        == Some(epoch)
        && !state.connection_statuses.with_untracked(|statuses| {
            matches!(
                statuses.get(host_id),
                Some(ConnectionStatus::Disconnected | ConnectionStatus::Connected)
            )
        })
}

async fn connect_host_attempt(state: AppState, host_id: String, epoch: u64) {
    let epoch_state = state.clone();
    let epoch_host = host_id.clone();
    let current = move || {
        epoch_state
            .host_connection_epochs
            .with_untracked(|epochs| epochs.get(&epoch_host) == Some(&epoch))
    };
    let recovering = matches!(
        state.connection_statuses.get_untracked().get(&host_id),
        Some(ConnectionStatus::Reconnecting { .. })
    );
    let target_label = configured_host_label(&state, &host_id);
    log::info!("host.connect.start host={}", host_id);
    state.connection_statuses.update(|statuses| {
        if let Some(ConnectionStatus::Reconnecting {
            retry_in_seconds, ..
        }) = statuses.get_mut(&host_id)
        {
            *retry_in_seconds = 0;
        } else {
            statuses.insert(host_id.clone(), ConnectionStatus::Connecting);
        }
    });

    if is_managed_remote_host(&state, &host_id) {
        let readiness = bridge::ensure_configured_host_ready(host_id.clone()).await;
        if !current() {
            return;
        }
        match readiness {
            Ok(snapshot) => {
                state.host_lifecycle_statuses.update(|statuses| {
                    statuses.insert(
                        host_id.clone(),
                        bridge::RemoteHostLifecycleStatus::Snapshot { snapshot },
                    );
                });
            }
            Err(error) => {
                log::error!("failed to prepare remote host {}: {}", host_id, error);
                if !recovering {
                    log::warn!(
                        "{}",
                        prepare_host_failure_message(target_label.as_deref(), &error)
                    );
                }
                state.host_lifecycle_statuses.update(|statuses| {
                    statuses.insert(
                        host_id.clone(),
                        bridge::RemoteHostLifecycleStatus::Error {
                            message: error.clone(),
                        },
                    );
                });
                state.connection_statuses.update(|statuses| {
                    statuses.insert(
                        host_id,
                        ConnectionStatus::Error(format!("failed to prepare remote host: {error}")),
                    );
                });
                return;
            }
        }
    }

    let device = bridge::client_device().await;
    if !current() {
        return;
    }
    let device = match device {
        Ok(device) => device,
        Err(error) => {
            log::error!("cannot identify this device to host {host_id}: {error}");
            state.connection_statuses.update(|statuses| {
                statuses.insert(
                    host_id,
                    ConnectionStatus::Error(format!("This device has no identity: {error}")),
                );
            });
            return;
        }
    };

    let connected = bridge::connect_host(bridge::HostIdRequest {
        host_id: host_id.clone(),
    })
    .await;
    if !current() {
        return;
    }
    if let Err(error) = connected {
        log::error!("failed to connect host {}: {}", host_id, error);
        if !recovering {
            log::warn!(
                "{}",
                connect_host_failure_message(target_label.as_deref(), &error)
            );
        }
        state.connection_statuses.update(|statuses| {
            statuses.insert(host_id, ConnectionStatus::Error(error));
        });
        return;
    }

    state.unconfirm_composer_submissions(&host_id);
    state.prepare_host_refresh(&host_id);

    // The native router replaces any existing connection for this host
    // without emitting a disconnect event. Start a fresh protocol epoch here
    // because the replacement server validators begin every stream at seq 0.
    crate::send::clear_host_seqs(&host_id);
    crate::dispatch::reset_inbound_state_for_host(&host_id);

    // Panels send as soon as the host has a stream, and the host accepts nothing
    // before Hello, so nothing may be awaited between here and sending it.
    let host_stream = generate_host_stream();
    state.host_streams.update(|streams| {
        streams.insert(host_id.clone(), host_stream.clone());
    });

    let hello = HelloPayload {
        device: Some(device),
        protocol_version: PROTOCOL_VERSION,
        tyde_version: TYDE_VERSION,
        client_name: "tyde-desktop".to_owned(),
        platform: "wasm".to_owned(),
    };

    let sent = send_frame(&host_id, host_stream, FrameKind::Hello, &hello).await;
    if !current() {
        return;
    }
    if let Err(error) = sent {
        log::error!("failed to send hello to host {}: {}", host_id, error);
        state.connection_statuses.update(|statuses| {
            statuses.insert(
                host_id.clone(),
                ConnectionStatus::Error(format!("failed to send hello: {error}")),
            );
        });
        return;
    }
    log::info!("host.connect.done host={}", host_id);
}

pub(crate) fn is_managed_remote_host(state: &AppState, host_id: &str) -> bool {
    state
        .configured_hosts
        .get_untracked()
        .into_iter()
        .any(|host| {
            host.id == host_id
                && matches!(
                    host.transport,
                    bridge::HostTransportConfig::SshStdio {
                        lifecycle: bridge::RemoteHostLifecycleConfig::ManagedTyde,
                        ..
                    }
                )
        })
}

#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use wasm_bindgen::JsValue;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    fn install_connection_bridge(host_id: &str) {
        js_sys::eval(&format!(
            r#"
            (function() {{
                window.__connection_seq_generation = 0;
                window.__connection_seq_frames = [];
                window.__TAURI__ = window.__TAURI__ || {{}};
                window.__TAURI__.core = window.__TAURI__.core || {{}};
                window.__TAURI__.core.invoke = function(cmd, args) {{
                    if (cmd === "connect_host" && args.hostId === {host_id}) {{
                        window.__connection_seq_generation += 1;
                        return Promise.resolve();
                    }}
                    if (cmd === "send_host_line" && args.hostId === {host_id}) {{
                        const envelope = JSON.parse(args.line);
                        window.__connection_seq_frames.push({{
                            generation: window.__connection_seq_generation,
                            envelope: envelope,
                        }});
                        return Promise.resolve();
                    }}
                    if (cmd === "client_device") {{
                        return new Promise(resolve => setTimeout(() => resolve({{ id: "laptop-id", name: "Laptop" }}), 0));
                    }}
                    return Promise.resolve();
                }};
            }})();
            "#,
            host_id = serde_json::to_string(host_id).expect("encode host id"),
        ))
        .expect("install connection bridge");
    }

    fn project_access_sequences() -> Vec<(u64, u64)> {
        let raw = js_sys::eval(
            r#"
            JSON.stringify(
                (window.__connection_seq_frames || [])
                    .filter(frame => frame.envelope.kind === "project_accessed")
                    .map(frame => [frame.generation, frame.envelope.seq])
            )
            "#,
        )
        .expect("read project-access frames")
        .as_string()
        .expect("project-access frames serialize");
        serde_json::from_str(&raw).expect("decode project-access frames")
    }

    #[wasm_bindgen_test]
    async fn bubblewrap_chat_file_link_reads_the_host_worktree() {
        let host_id = "chat-path-host";
        let project_id = protocol::ProjectId("chat-path-workbench".to_owned());
        let state = AppState::new();
        install_connection_bridge(host_id);
        let sent = js_sys::eval(r#"
            (() => {
                let settled;
                const sent = new Promise(resolve => { settled = resolve; });
                const invoke = window.__TAURI__.core.invoke;
                window.__TAURI__.core.invoke = (cmd, args) => {
                    const result = invoke(cmd, args);
                    if (cmd === 'send_host_line' && JSON.parse(args.line).kind === 'code_intel_subscribe_file') {
                        result.then(() => settled(JSON.stringify(window.__connection_seq_frames)));
                    }
                    return result;
                };
                return sent;
            })()
        "#).unwrap().dyn_into::<js_sys::Promise>().unwrap();
        state.host_streams.update(|streams| {
            streams.insert(host_id.to_owned(), StreamPath(format!("/host/{host_id}")));
        });
        state.projects.set(vec![crate::state::ProjectInfo {
            host_id: host_id.to_owned(),
            project: protocol::Project {
                id: project_id.clone(),
                name: "Chat path workbench".to_owned(),
                sort_order: 0,
                source: protocol::ProjectSource::GitWorkbench {
                    parent_project_id: protocol::ProjectId("chat-path-parent".to_owned()),
                    branch: protocol::GitBranchName("chat-path".to_owned()),
                    roots: vec![protocol::WorkbenchRoot {
                        parent_root: ProjectRootPath("/host/project".to_owned()),
                        worktree_root: ProjectRootPath("/host/project--chat-path".to_owned()),
                    }],
                    environment: protocol::WorkbenchEnvironment::Bubblewrap {
                        manifest_path: protocol::HostAbsPath(
                            "/host/workbench/manifest.json".to_owned(),
                        ),
                        logical_root: ProjectRootPath("/host/project".to_owned()),
                        additional_roots: Vec::new(),
                        build_blockers: Vec::new(),
                        support: Default::default(),
                        lifecycle: Default::default(),
                        initialization: protocol::WorkbenchInitialization::Captured {
                            copy_on_write: true,
                        },
                    },
                },
            },
        }]);
        state
            .active_project
            .set(Some(crate::state::ActiveProjectRef {
                host_id: host_id.to_owned(),
                project_id: project_id.clone(),
            }));
        install_click_listener(state.clone());
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document
            .create_element("div")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        let handle = crate::wasm_test_support::mount_to(container.clone(), || {
            view! {
                <div class="chat-card-body" inner_html=crate::markdown::render_markdown(
                    "[Open source](/host/project/src/main.rs)"
                ) />
            }
        });
        let link = container
            .query_selector("a")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        assert_eq!(link.text_content().as_deref(), Some("Open source"));
        link.click();
        assert_eq!(
            state.pending_file_opens.get_untracked().len(),
            1,
            "clicking the runtime path must request a file open"
        );
        let frames: serde_json::Value = serde_json::from_str(
            &wasm_bindgen_futures::JsFuture::from(sent)
                .await
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        let read: Envelope = serde_json::from_value(
            frames
                .as_array()
                .unwrap()
                .iter()
                .find(|frame| frame["envelope"]["kind"] == "project_read_file")
                .unwrap()["envelope"]
                .clone(),
        )
        .unwrap();
        assert_eq!(
            read.stream,
            StreamPath(format!("/project/{}", project_id.0))
        );
        let payload: protocol::ProjectReadFilePayload = read.parse_payload().unwrap();
        assert_eq!(
            payload.path.root,
            ProjectRootPath("/host/project--chat-path".to_owned())
        );
        assert_eq!(payload.path.relative_path, "src/main.rs");
        CLICK_LISTENER_HANDLE.with(|slot| slot.borrow_mut().take().unwrap().remove());
        drop(handle);
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn replacing_connection_restarts_project_sequence() {
        let host_id = "connection-seq-reproduction";
        let project_stream = StreamPath("/project/connection-seq-reproduction".to_owned());
        let state = AppState::new();
        crate::send::clear_host_seqs(host_id);
        install_connection_bridge(host_id);
        state.configured_hosts.set(vec![bridge::ConfiguredHost {
            id: host_id.to_owned(),
            label: "Laptop host".to_owned(),
            transport: bridge::HostTransportConfig::LocalEmbedded,
            auto_connect: true,
        }]);
        state.selected_host_id.set(Some(host_id.to_owned()));
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document
            .create_element("div")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        let mounted = state.clone();
        let _history = leptos::mount::mount_to(container.clone(), move || {
            provide_context(mounted);
            view! { <crate::components::sessions_panel::SessionsPanel /> }
        });

        connect_one_host(state.clone(), host_id.to_owned()).await;
        crate::send::project_accessed(host_id, project_stream.clone())
            .await
            .expect("send project access on first connection");

        connect_one_host(state, host_id.to_owned()).await;
        crate::send::project_accessed(host_id, project_stream)
            .await
            .expect("send project access on replacement connection");

        assert_eq!(
            project_access_sequences(),
            vec![(1, 0), (2, 0)],
            "each replacement connection has a fresh server-side validator, so its first project frame must start at sequence zero"
        );
        let frames: Vec<serde_json::Value> = serde_json::from_str(
            &js_sys::eval("JSON.stringify(window.__connection_seq_frames)")
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        assert!(
            frames
                .iter()
                .any(|frame| frame["envelope"]["kind"] == "list_sessions"),
            "History asks for its page as soon as the host has a stream"
        );
        for generation in [1, 2] {
            let first = frames
                .iter()
                .find(|frame| frame["generation"] == generation)
                .unwrap();
            assert_eq!(
                first["envelope"]["kind"], "hello",
                "the host closes a connection that does not open with Hello"
            );
            assert_eq!(first["envelope"]["payload"]["device"]["id"], "laptop-id");
        }
        container.remove();
    }

    #[wasm_bindgen_test]
    async fn ui_stall_log_names_the_slow_host_frame_apart_from_pending_waits() {
        let host_id = "stall-attribution-host";
        let capture = crate::perf::diagnostic_tests::Capture::new();
        capture.start();
        let clock = crate::perf::diagnostic_tests::LocalMonitorClock::install();
        let recorded = js_sys::eval(
            r#"
            (() => {
                window.__stallHandlers = {};
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__stallSaved = {
                    listen: window.__TAURI__.event.listen,
                    invoke: window.__TAURI__.core.invoke,
                };
                window.__TAURI__.event.listen = (name, handler) => {
                    window.__stallHandlers[name] = handler;
                    return Promise.resolve(() => {});
                };
                window.__stallViewEntered = new Promise(entered => {
                    window.__stallViewSent = entered;
                });
                window.__stallWaitEntered = new Promise(entered => {
                    window.__stallEntered = entered;
                });
                return new Promise(recorded => {
                    window.__TAURI__.core.invoke = (cmd, args) => {
                        if (cmd === 'log_ui_diagnostic') {
                            recorded(JSON.stringify(args.record));
                            return Promise.resolve(null);
                        }
                        if (cmd === 'send_host_line' && args.line === '{}') {
                            return new Promise(release => {
                                window.__stallRelease = release;
                                window.__stallEntered();
                            });
                        }
                        if (cmd === 'send_host_line' && args.hostId === 'stall-attribution-host'
                            && JSON.parse(args.line).kind === 'project_file_view') {
                            window.__stallViewSent(args.line);
                        }
                        return Promise.resolve(null);
                    };
                });
            })()
            "#,
        )
        .unwrap()
        .dyn_into::<js_sys::Promise>()
        .unwrap();
        let state = AppState::new();
        let handles = install_host_listeners(state.clone()).await.unwrap();

        // An ordinary host wait stays pending across the observed gap.
        let waiting = wasm_bindgen_futures::future_to_promise(async move {
            crate::bridge::send_host_line(crate::bridge::SendHostLineRequest {
                host_id: host_id.to_owned(),
                line: "{}".to_owned(),
            })
            .await
            .map(|()| JsValue::NULL)
            .map_err(JsValue::from)
        });
        wasm_bindgen_futures::JsFuture::from(
            js_sys::eval("window.__stallWaitEntered")
                .unwrap()
                .dyn_into::<js_sys::Promise>()
                .unwrap(),
        )
        .await
        .unwrap();

        let project_id = protocol::ProjectId("stall-attribution".to_owned());
        let listing = protocol::ProjectFileListPayload {
            incremental: false,
            roots: vec![protocol::ProjectRootListing {
                root: ProjectRootPath("/repo".to_owned()),
                status: protocol::ProjectRootStatus::Available,
                entries: ["README.md", "src", "src/main.rs"]
                    .into_iter()
                    .map(|path| protocol::ProjectFileEntry {
                        relative_path: path.to_owned(),
                        kind: if path == "src" {
                            protocol::ProjectFileKind::Directory
                        } else {
                            protocol::ProjectFileKind::File
                        },
                        op: protocol::FileEntryOp::Add,
                    })
                    .collect(),
                partial_dirs: Vec::new(),
            }],
        };
        crate::dispatch::dispatch_envelope(
            &state,
            host_id,
            Envelope::from_payload(
                StreamPath(format!("/project/{}", project_id.0)),
                FrameKind::ProjectFileList,
                0,
                &listing,
            )
            .unwrap(),
        );
        state.switch_active_project(Some(crate::state::ActiveProjectRef {
            host_id: host_id.into(),
            project_id: project_id.clone(),
        }));
        let document = web_sys::window().unwrap().document().unwrap();
        let element = document
            .create_element("div")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        document.body().unwrap().append_child(&element).unwrap();
        let container = crate::wasm_test_support::ScopedRoot::new(element, "stall-file-view");
        let mounted_state = state.clone();
        let handle = crate::wasm_test_support::mount_to(container.clone(), move || {
            provide_context(mounted_state.clone());
            view! { <crate::components::file_explorer::FileExplorer /> }
        });
        let mounted = crate::wasm_test_support::Mounted::new(handle, ());
        leptos::task::tick().await;
        let page = protocol::ProjectFileViewStatePayload {
            view: protocol::ProjectFileView::Directory {
                path: protocol::ProjectPath {
                    root: ProjectRootPath("/repo".into()),
                    relative_path: String::new(),
                },
                window: protocol::ProjectFileWindow::First,
                show_hidden: false,
                filter: String::new(),
            },
            state: protocol::ProjectFileViewState::Ready {
                entries: ["README.md", "main.rs", "lib.rs"]
                    .into_iter()
                    .map(|name| protocol::ProjectFileCursor {
                        path: protocol::ProjectPath {
                            root: ProjectRootPath("/repo".into()),
                            relative_path: name.into(),
                        },
                        kind: protocol::ProjectFileKind::File,
                        score: 0,
                    })
                    .collect(),
                previous: None,
                next: None,
            },
        };
        let declaration: Envelope = serde_json::from_str(
            &wasm_bindgen_futures::JsFuture::from(
                js_sys::eval("window.__stallViewEntered")
                    .unwrap()
                    .dyn_into::<js_sys::Promise>()
                    .unwrap(),
            )
            .await
            .unwrap()
            .as_string()
            .unwrap(),
        )
        .unwrap();
        assert_eq!(declaration.kind, FrameKind::ProjectFileView);
        assert_eq!(
            declaration
                .parse_payload::<protocol::ProjectFileViewPayload>()
                .unwrap()
                .view,
            page.view
        );
        // Gate9 observed two legitimate waits: the held call and this mounted
        // component's declaration. Fence its completion before measuring the
        // gap; a render tick alone does not settle an async bridge invocation.
        crate::send::settle_stream(host_id, &declaration.stream).await;
        let line = serde_json::to_string(
            &Envelope::from_payload(
                StreamPath(format!("/project/{}", project_id.0)),
                FrameKind::ProjectFileViewState,
                1,
                &page,
            )
            .unwrap(),
        )
        .unwrap();
        let deliver = js_sys::Function::new_with_args(
            "line",
            "window.__stallHandlers['tyde://host-line']({event: 'tyde://host-line', \
             payload: {hostId: 'stall-attribution-host', line}});",
        );
        deliver.call1(&JsValue::NULL, &line.clone().into()).unwrap();
        leptos::task::tick().await;
        let files = container.query_selector_all(".fe-file .fe-name").unwrap();
        let visible: Vec<_> = (0..files.length())
            .map(|index| files.item(index).unwrap().text_content().unwrap())
            .collect();
        assert_eq!(
            visible,
            vec!["README.md", "main.rs", "lib.rs"],
            "the attributed frame must render the actual files"
        );

        clock.advance(2000.0);
        clock.tick();
        let record: serde_json::Value = serde_json::from_str(
            &wasm_bindgen_futures::JsFuture::from(recorded)
                .await
                .unwrap()
                .as_string()
                .unwrap(),
        )
        .unwrap();
        let gap = &record["diagnostic"];
        assert_eq!(gap["event"], "event_loop_gap");
        assert!(gap["interval_ms"].as_u64().unwrap() >= 1250);
        assert_eq!(
            gap["pending_bridge_calls"], 1,
            "the pending host wait is reported as waiting, not as the slow work"
        );
        let work = &gap["longest_work"];
        assert_eq!(work["operation"], "host_receive");
        assert_eq!(work["frame"], "project_file_view_state");
        assert_eq!(work["bytes"].as_u64(), Some(line.len() as u64));
        assert_eq!(work["items"], 1);
        assert!(work["duration_ms"].as_u64().unwrap() >= 100);
        let detailed = capture.export();
        assert_eq!(detailed["capabilities"]["longtask"], "unsupported");
        let receive = detailed["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["operation"] == "host_receive")
            .unwrap();
        assert_eq!(receive["detail"], "project_file_view_state");
        assert_eq!(receive["bytes"].as_u64(), Some(line.len() as u64));
        assert_eq!(receive["items"], 1);
        assert!(
            !detailed.to_string().contains("/repo"),
            "frame attribution must not retain payload paths"
        );

        js_sys::eval("window.__stallRelease(null)").unwrap();
        wasm_bindgen_futures::JsFuture::from(waiting).await.unwrap();
        js_sys::eval(
            "window.__TAURI__.event.listen = window.__stallSaved.listen; \
             window.__TAURI__.core.invoke = window.__stallSaved.invoke; \
             delete window.__stallSaved; delete window.__stallHandlers; \
             delete window.__stallRelease; delete window.__stallEntered; \
             delete window.__stallWaitEntered; delete window.__stallViewEntered; \
             delete window.__stallViewSent;",
        )
        .unwrap();
        drop(mounted);
        leptos::task::tick().await;
        drop(handles);
        drop(clock);
        let activity = &gap["activity"];
        assert_eq!(activity["dispatch"]["frame"], "project_file_view_state");
        assert!(
            activity["commands"]
                .as_array()
                .is_some_and(|commands| commands
                    .iter()
                    .any(|command| command["frame"] == "project_file_view")),
            "ordinary typed commands must survive until the gap without a Debug capture"
        );
        assert!(
            activity["transitions"]
                .as_array()
                .is_some_and(|transitions| transitions
                    .iter()
                    .any(|transition| transition["transition"] == "project_switch"))
        );
        assert!(!record.to_string().contains("/repo"));
        assert!(!record.to_string().contains("stall-attribution"));
        assert!(!record.to_string().contains("send_host_line"));
    }
}
