use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::code_intel_dom::{
    TimeoutClosureSlot, caret_at_point, clear_timeout_timer, is_identifier_byte,
    line_byte_for_utf16_col, node_to_element, utf16_col_in_code,
};
use crate::components::code_intel_ui::{
    CodeIntelContextMenu, CodeIntelMenuState, CodeIntelMenuTarget,
};
use crate::components::find_bar::{FindBar, FindState, reveal_match};
use crate::components::review_layer::{
    ComposerState, build_review_decorations, install_drag_listeners,
};
use crate::line_source::FileLines;
use crate::state::{AppState, CodeIntelKey, FileFocus, FileResourceKey, TabId, TabScrollState};
use crate::syntax_highlight::{LineHighlighter, LineTokens, color_to_css, syntax_for_path};

use protocol::{
    ByteRange, CodeIntelDiagnostic, CodeIntelErrorPayload, CodeIntelSeverity, CodeIntelState,
    ProjectFileVersion,
};

/// Honest, user-facing label for a file's code-intelligence state. Mirrors the
/// typed `CodeIntelState` (spec §3) — cold start reads as "Indexing", never as
/// a faked empty result.
fn code_intel_state_label(state: CodeIntelState) -> &'static str {
    match state {
        CodeIntelState::Unsupported => "Unsupported",
        CodeIntelState::Unavailable => "Unavailable",
        CodeIntelState::Starting => "Starting…",
        CodeIntelState::Indexing => "Indexing…",
        CodeIntelState::Disabled => "Off",
        CodeIntelState::Ready => "Ready",
        CodeIntelState::Failed => "Failed",
    }
}

fn code_intel_error_label(error: &CodeIntelErrorPayload) -> String {
    let mut label = format!("Error: {}", error.message);
    if let Some(hint) = error.hint.as_deref()
        && !label.contains(hint)
    {
        label.push_str(" — ");
        label.push_str(hint);
    }
    if let Some(status) = error.exit_status.as_deref() {
        let status = status.trim();
        if !status.is_empty() {
            label.push_str(" (");
            label.push_str(status);
            label.push(')');
        }
    }
    if let Some(stderr) = error.stderr.as_deref() {
        let stderr = stderr.trim();
        if !stderr.is_empty() {
            label.push_str(": ");
            label.push_str(stderr);
        }
    }
    label
}

/// Below this line count we render every line up-front — no spacers, no
/// scroll math. Small files retain normal document scrolling; larger files
/// publish a bounded viewport window.
const VIRTUALIZE_THRESHOLD: usize = 200;

/// Number of buffer lines to render outside the visible viewport on each
/// side, smoothing scroll without rendering the whole file.
const OVERSCAN_LINES: f64 = 50.0;

/// Initial estimate for a single rendered line's height in pixels. Used
/// before the first paint completes and we can measure the real value via
/// `offset_height`. Picking a non-zero default lets virtualization engage
/// on the very first render of a large file rather than rendering every
/// line once and then narrowing — a typical monospace line at the default
/// font size is ~16-20px.
const INITIAL_LINE_HEIGHT_ESTIMATE: f64 = 18.0;

/// Initial estimate for the viewport height before measurement. Combined
/// with `INITIAL_LINE_HEIGHT_ESTIMATE` and `OVERSCAN_LINES` it bounds the
/// first-paint render to ~80-100 lines for any file size.
const INITIAL_VIEWPORT_HEIGHT_ESTIMATE: f64 = 600.0;

/// In-process fallback chunk size when the highlight Web Worker can't be
/// instantiated — typically only in `wasm-bindgen-test` runs (no Trunk
/// bundle in the page) but also covers worker init failures in
/// production.
const FALLBACK_CHUNK_LINES: usize = 200;

/// Above this line count we never highlight — the wasm main thread can't
/// realistically tokenize that much without freezing the UI even with
/// chunking. Mirrors `syntax_highlight::MAX_LINES_TO_HIGHLIGHT`.
const HIGHLIGHT_LINE_CAP: usize = 5000;

fn cancel_highlight_task(active_task_id: &Arc<Mutex<Option<u64>>>) {
    let Some(task_id) = active_task_id
        .lock()
        .expect("highlight task mutex poisoned")
        .take()
    else {
        return;
    };
    if let Some(client) = crate::highlight_worker::shared() {
        client.cancel_task(task_id);
    }
}

fn tab_scroll_state_from_element(el: &web_sys::Element) -> TabScrollState {
    TabScrollState {
        scroll_top: el.scroll_top(),
    }
}

/// Outer `FileView` is intentionally thin: it tracks the loaded file version
/// (cheap `Memo`) and keys the heavy inner `FileViewLoaded` by that version.
/// Opening a different file in another tab still does not rebuild this tab, but
/// a same-resource reload at a new `ProjectFileVersion` remounts the body so the
/// DOM, line table, click/hover versions, and visible-range hints all describe
/// the same contents.
#[component]
pub fn FileView(tab_id: TabId, key: FileResourceKey) -> impl IntoView {
    let state = expect_context::<AppState>();
    let file_key = key.clone();
    let loaded_version = Memo::new(move |_| {
        let generation = state
            .file_view_generations
            .with(|generations| generations.get(&file_key).copied().unwrap_or(0));
        state
            .open_files
            .with(|files| files.get(&file_key).map(|file| (file.version, generation)))
    });

    let key_for_loaded = key.clone();
    let is_markdown = crate::markdown::is_markdown_path(&key.path.relative_path);
    let markdown_rendered = RwSignal::new(is_markdown);
    let find_state = FindState::new(state.find_bar_open);
    let find_visible = find_state.clone();
    let hide_find = Signal::derive(move || markdown_rendered.get() || !find_visible.has_source());
    view! {
        <div class="file-view">
            <FindBar find=find_state.clone() hidden=hide_find />
            <Show
                when=move || loaded_version.get().is_some()
                fallback=move || view! { <div class="panel-empty">"No file open"</div> }
            >
                <For
                    each=move || { loaded_version.get().into_iter().collect::<Vec<_>>() }
                    key=|version| *version
                    children={
                        let key_for_loaded = key_for_loaded.clone();
                        let find_state = find_state.clone();
                        move |(version, _)| {
                            view! {
                                <FileViewLoaded
                                    tab_id=tab_id
                                    key=key_for_loaded.clone()
                                    version=version
                                    is_markdown=is_markdown
                                    markdown_rendered=markdown_rendered
                                    find_state=find_state.clone()
                                />
                            }
                        }
                    }
                />
            </Show>
        </div>
    }
}

/// Per-tab file body. All heavy setup (line table, search source,
/// virtualization signals, async syntect task) runs once per rendered file
/// version. Reads contents untracked from `open_files`; the parent keys this
/// component by `version`, so a same-resource reload remounts with fresh
/// contents.
#[component]
fn FileViewLoaded(
    tab_id: TabId,
    key: FileResourceKey,
    version: ProjectFileVersion,
    is_markdown: bool,
    markdown_rendered: RwSignal<bool>,
    find_state: FindState,
) -> impl IntoView {
    let state = expect_context::<AppState>();
    let composer = RwSignal::new(None::<ComposerState>);
    let drag_selection = RwSignal::new(None);
    install_drag_listeners(drag_selection, composer);

    let draft_state = state.clone();
    let draft_project = key.project_id.clone();
    let draft_host = key.host_id.clone();
    let draft: Memo<Option<(String, protocol::ReviewId)>> = Memo::new(move |_| {
        let id = draft_state.review_summaries.with(|summaries| {
            summaries.get(&draft_project).and_then(|summaries| {
                crate::components::review_view::pick_workspace_draft(summaries)
                    .map(|summary| summary.id.clone())
            })
        })?;
        Some((draft_host.clone(), id))
    });
    let is_draft = Memo::new(move |_| draft.get().is_some());
    crate::components::review_view::subscribe_review_reactive(&state, draft);
    let review_target = protocol::ReviewTarget::RegularFile {
        revision: String::new(),
    };
    let initial_scroll_state = state.tab_scroll_state_untracked(tab_id);

    let f = state
        .open_files
        .with_untracked(|files| files.get(&key).cloned())
        .filter(|file| file.version == version)
        .expect("FileViewLoaded mounted with no open_files entry for version");

    // Key for the code-intel status indicator. Stable per tab (the owning
    // host/project don't change for an open file); the status itself is read
    // reactively from the signal in the header.
    let code_intel_key = CodeIntelKey {
        host_id: key.host_id.clone(),
        project_id: key.project_id.clone(),
        path: key.path.clone(),
    };
    let code_intel_signal = state.code_intel;
    // The version of the contents this view renders. Code-intel status is read
    // at exactly this version, enforcing the version-equals-rendered rule at the
    // render site (spec §6): we never paint status computed against other text.
    let code_intel_version = f.version;
    {
        let state_for_focus = state.clone();
        let focus_key = key.clone();
        let focus_version = f.version;
        Effect::new(move |_| {
            state_for_focus.code_intel_focus.update(|focus| {
                if focus
                    .as_ref()
                    .is_some_and(|focus| focus.tab == tab_id && focus.key == focus_key)
                {
                    *focus = Some(FileFocus {
                        tab: tab_id,
                        key: focus_key.clone(),
                        version: focus_version,
                    });
                }
            });
        });
    }
    let path_display = format!(
        "{}/{}",
        f.path.root.0,
        protocol::visible_file_path(&f.path.relative_path)
    );
    let review_root = f.path.root.clone();
    let review_path = f.path.relative_path.clone();
    let header_button_root = review_root.clone();
    let header_button_path = review_path.clone();
    let header_button_target = review_target.clone();
    let header_thread_root = review_root.clone();
    let header_thread_path = review_path.clone();
    let header_thread_target = review_target.clone();
    let binary_preview = f.binary_preview().or_else(|| {
        f.is_binary.then(|| protocol::ProjectBinaryFilePayload {
            mime_type: "application/octet-stream".to_owned(),
            size_bytes: 0,
            data_base64: None,
            preview_error: Some("Preview data was not provided by this host.".to_owned()),
        })
    });
    let searchable = !f.is_binary && f.contents.is_some();
    let content = if f.is_binary {
        "(binary file)".to_owned()
    } else {
        f.contents.unwrap_or_else(|| "(file not found)".to_owned())
    };
    let is_binary = f.is_binary;
    let binary_key = key.clone();
    let is_markdown = is_markdown && searchable;
    let show_rendered = Memo::new(move |_| is_markdown && markdown_rendered.get());
    let markdown_path = f.path.clone();
    let markdown_target = review_target.clone();

    let state_for_close = state.clone();
    let on_close = move |_| state_for_close.close_tab(tab_id);

    // Hold the entire file content as a single
    // `Arc<str>` plus a per-line byte-offset table.
    // This is critical for huge files: the previous
    // `content.lines().map(|l| l.to_owned()).collect()`
    // allocated one `String` per line (50 000 allocs
    // for a 50K-line file), which takes seconds in
    // debug-build wasm. `FileLines::new` does two
    // allocations total, regardless of line count.
    let perf_key = format!("file:{}", f.path.relative_path);
    crate::perf::log_phase("file_open", "mount", &perf_key, "");
    let lines_t0 = crate::perf::now_ms();
    let lines = FileLines::new(&content);
    let markdown_content = is_markdown.then_some(content);
    let total = lines.len();
    let lines_dt = crate::perf::now_ms() - lines_t0;
    crate::perf::log_phase(
        "file_open",
        "lines_built",
        &perf_key,
        &format!(" lines={total} took={lines_dt:.1}ms"),
    );

    // Async syntax highlighting. We do *zero* sync syntect work on
    // mount — even tokenizing 40 lines of Rust costs ~700ms in
    // debug-build wasm on a cold syntect (first time the language is
    // touched in the session pays onig regex compile costs the
    // pre-emptive `warm_up()` only partially amortizes). Plain-text
    // first paint at <50ms beats colored first paint at >700ms.
    //
    // Tokens stream in via the spawn_local task / worker below: each
    // row reads its own index from `highlighted` reactively, so visible
    // lines render plain text immediately and "fill in" with color
    // over the next ~hundred ms as chunks land.
    //
    // Persistent syntect parser state across chunks is critical: it's
    // how multi-line constructs (block comments, raw strings) still
    // color correctly even though we're processing the file in pieces.
    let initial_tokens: Vec<Option<LineTokens>> = vec![None; total];
    let highlighted: ArcRwSignal<Vec<Option<LineTokens>>> = ArcRwSignal::new(initial_tokens);

    // Generation counter for live re-highlighting on
    // theme change. Bumping this invalidates any
    // in-flight chunked task, which checks the
    // generation each chunk and exits if stale.
    let highlight_gen: ArcRwSignal<u32> = ArcRwSignal::new(0);
    let active_worker_task: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let active_worker_task_for_cleanup = active_worker_task.clone();
    on_cleanup(move || cancel_highlight_task(&active_worker_task_for_cleanup));

    let path_for_effect = f.path.relative_path.clone();
    let syntax_theme = state.syntax_theme;
    let lines_for_effect = lines.clone();
    let highlighted_for_effect = highlighted.clone();
    let gen_for_effect = highlight_gen.clone();
    let active_worker_task_for_effect = active_worker_task.clone();
    Effect::new(move |_| {
        // Subscribe to the theme signal so a theme change drops the
        // current tokens and dispatches a fresh request with the new
        // theme name.
        let theme_name = syntax_theme.get();
        let preview = show_rendered.get();

        let my_gen = gen_for_effect.get_untracked() + 1;
        gen_for_effect.set(my_gen);
        cancel_highlight_task(&active_worker_task_for_effect);

        // Reset highlighted vec to plain text while we re-tokenize.
        // Visible rows momentarily render plain, then fill in with the
        // new theme as chunks stream in from the worker.
        highlighted_for_effect.update(|v| {
            for slot in v.iter_mut() {
                *slot = None;
            }
        });

        if preview || total == 0 || total > HIGHLIGHT_LINE_CAP {
            return;
        }
        let Some(syntax) = syntax_for_path(&path_for_effect) else {
            return;
        };

        // Prefer the worker. If `shared()` returns `None` we're in an
        // environment without the Trunk-emitted bootstrap script
        // (wasm-bindgen-test, e.g.) — fall back to the previous
        // main-thread chunked path so behaviour is preserved for
        // tests and any worker init failure.
        let Some(client) = crate::highlight_worker::shared() else {
            run_fallback_highlight(
                syntax,
                lines_for_effect.clone(),
                highlighted_for_effect.clone(),
                gen_for_effect.clone(),
                my_gen,
                format!("file:{}", path_for_effect),
            );
            return;
        };

        // Snapshot the lines as `Vec<String>` for the worker. We pay
        // one alloc per line on the main thread, then the worker
        // structured-clones them across the postMessage boundary.
        // Cheap enough (~few ms) for files within the 5K-line cap.
        let lines_owned: Vec<String> = (0..lines_for_effect.len())
            .map(|i| lines_for_effect.line(i).to_owned())
            .collect();

        let signal_for_task = highlighted_for_effect.clone();
        let gen_for_task = gen_for_effect.clone();
        let perf_key_for_task = format!("file:{}", path_for_effect);
        let perf_key_for_done = perf_key_for_task.clone();
        let task_t0 = crate::perf::now_ms();
        let first_chunk_logged = std::rc::Rc::new(std::cell::Cell::new(false));
        let first_chunk_logged_for_done = first_chunk_logged.clone();
        crate::perf::log_phase(
            "file_open",
            "hl_started",
            &perf_key_for_task,
            &format!(" lines={total}"),
        );

        let on_chunk = {
            let gen_for_task = gen_for_task.clone();
            Box::new(move |start: usize, tokens: Vec<LineTokens>| {
                // The view cancels its prior worker task before dispatching
                // a new one, but defend in depth — a stale chunk that races
                // a generation bump shouldn't write tokens for a torn-down
                // highlight pass.
                if gen_for_task.get_untracked() != my_gen {
                    return;
                }
                if !first_chunk_logged.get() {
                    first_chunk_logged.set(true);
                    let dt = crate::perf::now_ms() - task_t0;
                    crate::perf::log_phase(
                        "file_open",
                        "hl_first_chunk",
                        &perf_key_for_task,
                        &format!(" through={} took={dt:.1}ms", start + tokens.len()),
                    );
                }
                signal_for_task.update(|v| {
                    for (offset, toks) in tokens.into_iter().enumerate() {
                        if let Some(slot) = v.get_mut(start + offset) {
                            *slot = Some(toks);
                        }
                    }
                });
            })
        };
        let on_done = Box::new(move || {
            // `first_chunk_logged` clone is only present so we don't
            // double-log a "finished" before "first_chunk" fired in
            // the empty-tokens edge case.
            let _ = &first_chunk_logged_for_done;
            let dt = crate::perf::now_ms() - task_t0;
            crate::perf::log_phase(
                "file_open",
                "hl_finished",
                &perf_key_for_done,
                &format!(" took={dt:.1}ms"),
            );
        });

        let task_id = client.highlight_file_concurrent(
            path_for_effect.clone(),
            theme_name,
            lines_owned,
            on_chunk,
            on_done,
        );
        *active_worker_task_for_effect
            .lock()
            .expect("highlight task mutex poisoned") = Some(task_id);
    });

    let pre_ref: NodeRef<leptos::html::Pre> = NodeRef::new();
    let window_body_ref: NodeRef<leptos::html::Div> = NodeRef::new();
    let windowed = total >= VIRTUALIZE_THRESHOLD;

    // ── Open-at-line (from project search) ─────────────────────────────
    // Resolve a pending goto for THIS file *synchronously*, before the virtual
    // window is first computed, so a deep target line lands in the very first
    // rendered window (no top-then-jump flash). Cleared immediately so it
    // fires once. `pending_line` then drives the measured re-snap below.
    let available_line = move |line: u32| {
        if searchable && (1..=total).contains(&(line as usize)) {
            Some(line)
        } else {
            crate::components::header::report_user_error(format!(
                "Line {line} is not available in this file."
            ));
            None
        }
    };
    let initial_goto_line: Option<u32> = state.pending_goto_line.with_untracked(|pending| {
        pending
            .as_ref()
            .and_then(|(target, line)| (*target == tab_id).then_some(*line))
    });
    if initial_goto_line.is_some() {
        state.pending_goto_line.set(None);
    }
    let initial_goto_line = initial_goto_line.and_then(available_line);
    // Go-to-definition targets address by byte offset, not line. Convert with
    // this file's `FileLines` to a 1-based line and feed the same goto path.
    let initial_goto_offset_line: Option<u32> =
        state.pending_goto_offset.with_untracked(|pending| {
            pending
                .as_ref()
                .and_then(|(target, byte)| (*target == tab_id).then_some(*byte))
                .map(|byte| lines.line_for_byte(byte) as u32 + 1)
        });
    if initial_goto_offset_line.is_some() {
        state.pending_goto_offset.set(None);
    }
    let initial_goto: Option<u32> = initial_goto_line.or(initial_goto_offset_line);
    if initial_goto.is_some() {
        markdown_rendered.set(false);
    }

    // Virtualization geometry. Pre-seed the line and
    // viewport heights with reasonable estimates so the
    // very first render of a large file already uses a
    // bounded window. The measurement Effect below
    // refines both values once layout is real. When a goto is pending we seed
    // the scroll to the target line (using the estimate) so the first virtual
    // window already contains it; otherwise we restore any saved scroll.
    let initial_scroll_top = match initial_goto {
        Some(line) => (line.saturating_sub(1) as f64) * INITIAL_LINE_HEIGHT_ESTIMATE,
        None => initial_scroll_state.map_or(0.0_f64, |scroll| scroll.scroll_top as f64),
    };
    let scroll_top = RwSignal::new(initial_scroll_top);
    let viewport_height = RwSignal::new(INITIAL_VIEWPORT_HEIGHT_ESTIMATE);
    let line_height = RwSignal::new(INITIAL_LINE_HEIGHT_ESTIMATE);
    let decoration_height = RwSignal::new(0.0);
    // Set true once the real line height has been measured (drives the
    // one-shot consumption of a goto request — see below).
    let geometry_measured = RwSignal::new(false);

    // The first extent uses estimated row heights and may clamp a saved
    // position near EOF. Restore once the measured extent is in the DOM.
    let restored_initial_scroll = std::rc::Rc::new(std::cell::Cell::new(initial_goto.is_some()));
    let restored_for_effect = restored_initial_scroll.clone();
    let state_for_restore = state.clone();
    Effect::new(move |_| {
        if show_rendered.get()
            || restored_for_effect.get()
            || (total != 0 && !geometry_measured.get())
        {
            return;
        }
        let Some(saved) = initial_scroll_state else {
            return;
        };
        let Some(el) = pre_ref.get() else {
            return;
        };
        let restored = restored_for_effect.clone();
        let state = state_for_restore.clone();
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            leptos::task::tick().await;
            if restored.replace(true) {
                return;
            }
            el.set_scroll_top(saved.scroll_top);
            scroll_top.set(el.scroll_top() as f64);
            let element: web_sys::Element = el.unchecked_into();
            state.save_tab_scroll_state(tab_id, tab_scroll_state_from_element(&element));
        });
    });

    type GeometryObserver = Option<(web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>)>;
    let geometry_observer: StoredValue<GeometryObserver, LocalStorage> =
        StoredValue::new_local(None);
    on_cleanup(move || {
        geometry_observer.update_value(|slot| {
            if let Some((observer, _callback)) = slot.take() {
                observer.disconnect();
            }
        });
    });
    let perf_key_for_measure = format!("file:{}", f.path.relative_path);
    let measure_logged = std::rc::Rc::new(std::cell::Cell::new(false));
    Effect::new(move |_| {
        if show_rendered.get() {
            return;
        }
        let Some(el) = pre_ref.get() else { return };
        let Some(body) = window_body_ref.get() else {
            return;
        };
        el.set_scroll_top(scroll_top.get_untracked() as i32);
        geometry_observer.update_value(|slot| {
            if let Some((observer, _callback)) = slot.take() {
                observer.disconnect();
            }
        });
        let element: web_sys::Element = el.clone().unchecked_into();
        let body_element: web_sys::Element = body.clone().unchecked_into();
        let measure_logged = measure_logged.clone();
        let perf_key_for_measure = perf_key_for_measure.clone();
        let measure = move || {
            if show_rendered.get_untracked() {
                return;
            }
            let vh = el.client_height() as f64;
            if vh > 0.0 && viewport_height.get_untracked() != vh {
                viewport_height.set(vh);
            }
            if let Ok(Some(line_el)) = el.query_selector(".file-line")
                && let Some(html_el) = line_el.dyn_ref::<web_sys::HtmlElement>()
            {
                let lh = html_el.offset_height() as f64;
                if lh > 0.0 && (line_height.get_untracked() - lh).abs() > 0.5 {
                    line_height.set(lh);
                }
                if lh > 0.0 && vh > 0.0 && !measure_logged.get() {
                    measure_logged.set(true);
                    // Signal the goto re-snap Effect that the real line height is
                    // now known so it can correct + consume the request.
                    geometry_measured.set(true);
                    crate::perf::log_phase(
                        "file_open",
                        "first_paint_measured",
                        &perf_key_for_measure,
                        &format!(" viewport_h={vh:.0} line_h={lh:.1}"),
                    );
                }
            }
            if windowed {
                match body.query_selector_all(":scope > .file-line") {
                    Ok(rows) => {
                        let extra = body.offset_height() as f64
                            - rows.length() as f64 * line_height.get_untracked();
                        if decoration_height.get_untracked() != extra {
                            decoration_height.set(extra);
                        }
                    }
                    Err(error) => crate::components::header::report_user_error(format!(
                        "Could not measure file review decorations: {error:?}"
                    )),
                }
            }
            // A resize can also clamp native scrollTop near the end of a file.
            let st = el.scroll_top() as f64;
            if scroll_top.get_untracked() != st {
                scroll_top.set(st);
            }
        };
        measure();
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |_| measure());
        match web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(&element);
                observer.observe(&body_element);
                geometry_observer.set_value(Some((observer, callback)));
            }
            Err(error) => crate::components::header::report_user_error(format!(
                "Could not observe file viewport size: {error:?}"
            )),
        }
    });

    // `pending_line` holds the 1-based target line for THIS file. It is seeded
    // synchronously above (`initial_goto`) for the freshly-opened case, and by
    // the bridge Effect below for an already-open tab being re-targeted.
    let pending_line: RwSignal<Option<u32>> = RwSignal::new(initial_goto);

    // Bridge later global goto requests to this file (already-open tab case).
    // The freshly-opened case was handled by the synchronous seed above.
    let state_for_goto = state.clone();
    Effect::new(move |_| {
        if let Some((target, line)) = state_for_goto.pending_goto_line.get()
            && target == tab_id
        {
            state_for_goto.pending_goto_line.set(None);
            let target = available_line(line);
            if target.is_some() {
                markdown_rendered.set(false);
            }
            pending_line.set(target);
        }
    });

    // Same bridge for byte-offset gotos (go-to-definition into an already-open
    // tab): convert the target byte offset to a 1-based line with this file's
    // `FileLines` and reuse the line-based scroll-snap.
    let state_for_goto_offset = state.clone();
    let lines_for_goto_offset = lines.clone();
    Effect::new(move |_| {
        if let Some((target, byte)) = state_for_goto_offset.pending_goto_offset.get()
            && target == tab_id
        {
            let line = lines_for_goto_offset.line_for_byte(byte) as u32 + 1;
            markdown_rendered.set(false);
            pending_line.set(Some(line));
            state_for_goto_offset.pending_goto_offset.set(None);
        }
    });

    // Transient highlight of the goto target line (B6): without it a
    // go-to-definition whose target is already on screen gives zero feedback,
    // so the user can't tell the jump worked. Set when a goto lands, cleared
    // by a timeout; the row render appends a flash class while it matches.
    let flash_line: RwSignal<Option<u32>> = RwSignal::new(None);
    let flash_timer: TimeoutClosureSlot = StoredValue::new_local(None);
    on_cleanup(move || clear_timeout_timer(flash_timer));

    // Apply / re-snap the scroll. Subscribes to `pending_line`, `line_height`,
    // `geometry_measured`, and the element ref: it aligns first with the
    // estimate, then re-snaps once the real line height is measured and
    // *consumes* the request (clears `pending_line`) so later geometry changes
    // never yank the user back to an old result. It does NOT read `scroll_top`,
    // so the user can freely scroll afterwards without this Effect fighting them.
    let pre_ref_for_goto = pre_ref;
    let state_for_goto_scroll = state.clone();
    let restored_for_goto = restored_initial_scroll.clone();
    Effect::new(move |_| {
        if show_rendered.get() {
            return;
        }
        let Some(line) = pending_line.get() else {
            return;
        };
        let lh = line_height.get();
        let measured = geometry_measured.get();
        let Some(el) = pre_ref_for_goto.get() else {
            return;
        };
        restored_for_goto.set(true);
        let target = (line.saturating_sub(1) as f64) * lh;
        el.set_scroll_top(target as i32);
        scroll_top.set(el.scroll_top() as f64);
        let element: web_sys::Element = el.clone().unchecked_into();
        state_for_goto_scroll
            .save_tab_scroll_state(tab_id, tab_scroll_state_from_element(&element));
        // Flash the target line so an on-screen (no-scroll) jump is visible.
        flash_line.set(Some(line));
        clear_timeout_timer(flash_timer);
        if let Some(window) = web_sys::window() {
            let cb = Closure::<dyn FnMut()>::new(move || {
                flash_line.set(None);
            });
            if let Ok(id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                GOTO_FLASH_MS,
            ) {
                flash_timer.update_value(|slot| *slot = Some((id, cb)));
            }
        }
        if measured {
            // Real geometry applied — consume the request so it fires once.
            pending_line.set(None);
        }
    });

    // Write the native scrollTop straight into the signal. Leptos
    // batches reactive updates within the same task, so a burst of
    // native scroll events still only re-renders the visible window
    // once per microtask. (We previously throttled with rAF, but the
    // rAF callback fires unreliably in Tauri's WKWebView and that
    // pinned the visible window to its initial range.)
    // Debounced hover state lives here so scroll / mouseleave / remount cleanup
    // can cancel a pending request, not just the popover.
    let hover_timer: TimeoutClosureSlot = StoredValue::new_local(None);
    on_cleanup(move || clear_timeout_timer(hover_timer));
    let hovered_offset: RwSignal<Option<u32>> = RwSignal::new(None);

    let state_for_scroll = state.clone();
    let scroll_hover_timer = hover_timer;
    let scroll_hovered_offset = hovered_offset;
    let on_scroll = move |_: web_sys::Event| {
        if show_rendered.get_untracked() {
            return;
        }
        if let Some(el) = pre_ref.get_untracked() {
            scroll_top.set(el.scroll_top() as f64);
            let element: web_sys::Element = el.clone().unchecked_into();
            state_for_scroll.save_tab_scroll_state(tab_id, tab_scroll_state_from_element(&element));
        }
        // A scroll moves the hovered span: cancel a pending hover and dismiss
        // (superseding the hover id so a late result is dropped).
        clear_timeout_timer(scroll_hover_timer);
        scroll_hovered_offset.set(None);
        crate::actions::dismiss_hover(&state_for_scroll);
    };

    // ── Go-to-definition (Cmd/Ctrl+click) + hover ──────────────────────────
    // Cmd/Ctrl+click resolves the definition under the click. M3: it first
    // consults the pushed model for an already-resolved target (instant local
    // jump); only on a miss does it fall back to the on-demand
    // `code_intel_navigate` (M2). A plain click only records this file as the
    // F12 focus.
    let lines_for_click = lines.clone();
    let state_for_click = state.clone();
    let click_key = key.clone();
    let click_version = f.version;
    let on_content_click = move |ev: web_sys::MouseEvent| {
        state_for_click.code_intel_focus.set(Some(FileFocus {
            tab: tab_id,
            key: click_key.clone(),
            version: click_version,
        }));
        if !(ev.ctrl_key() || ev.meta_key()) {
            return;
        }
        ev.prevent_default();
        if let Some(offset) =
            byte_offset_at_point(&lines_for_click, ev.client_x() as f64, ev.client_y() as f64)
        {
            crate::actions::navigate_to_definition(
                &state_for_click,
                tab_id,
                click_key.clone(),
                click_version,
                offset,
            );
        }
    };

    // ── Right-click context menu (Go to Definition / Show References) ───────
    // Opening the menu resolves the byte offset under the pointer with the same
    // helper the F12 path uses and records this file as the code-intel focus,
    // so keyboard and menu agree on the target. `None` means the menu is closed.
    let context_menu: RwSignal<Option<CodeIntelMenuState>> = RwSignal::new(None);
    let lines_for_ctx = lines.clone();
    let state_for_ctx = state.clone();
    let ctx_resource_key = key.clone();
    let ctx_version = f.version;
    let ctx_code_intel_key = code_intel_key.clone();
    let on_content_contextmenu = move |ev: web_sys::MouseEvent| {
        ev.prevent_default();
        state_for_ctx.code_intel_focus.set(Some(FileFocus {
            tab: tab_id,
            key: ctx_resource_key.clone(),
            version: ctx_version,
        }));
        let x = ev.client_x() as f64;
        let y = ev.client_y() as f64;
        let offset = byte_offset_at_point(&lines_for_ctx, x, y);
        let disabled_reason = crate::components::code_intel_ui::status_disabled_reason(
            &state_for_ctx,
            &ctx_code_intel_key,
            ctx_version,
            offset,
        );
        context_menu.set(Some(CodeIntelMenuState {
            x,
            y,
            target: offset.map(|offset| CodeIntelMenuTarget {
                tab_id,
                key: ctx_resource_key.clone(),
                version: ctx_version,
                offset,
            }),
            disabled_reason,
        }));
    };

    // Debounced hover: a settled pointer over an identifier fires a single
    // `code_intel_hover`.
    let lines_for_hover = lines.clone();
    let state_for_hover = state.clone();
    let hover_key = key.clone();
    let hover_version = f.version;
    let move_hover_timer = hover_timer;
    let move_hovered_offset = hovered_offset;
    let on_content_mousemove = move |ev: web_sys::MouseEvent| {
        let Some(window) = web_sys::window() else {
            return;
        };
        clear_timeout_timer(move_hover_timer);
        let client_x = ev.client_x() as f64;
        let client_y = ev.client_y() as f64;
        move_hovered_offset.set(
            hover_target_at_point(&lines_for_hover, client_x, client_y).map(|target| target.offset),
        );
        let lines = lines_for_hover.clone();
        let state = state_for_hover.clone();
        let key = hover_key.clone();
        let version = hover_version;
        let cb = Closure::<dyn FnMut()>::new(move || {
            maybe_request_hover(
                &state,
                &lines,
                tab_id,
                key.clone(),
                version,
                client_x,
                client_y,
            );
        });
        let id = window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                HOVER_DEBOUNCE_MS,
            )
            .ok();
        if let Some(id) = id {
            move_hover_timer.update_value(|slot| *slot = Some((id, cb)));
        }
    };

    let state_for_leave = state.clone();
    let leave_hover_timer = hover_timer;
    let leave_hovered_offset = hovered_offset;
    let on_content_mouseleave = move |_: web_sys::MouseEvent| {
        clear_timeout_timer(leave_hover_timer);
        leave_hovered_offset.set(None);
        crate::actions::dismiss_hover(&state_for_leave);
    };

    // Visible window in line-index space. Small files
    // render everything (start=0, end=total) in normal document flow.
    // Larger files use the seeded
    // (then measured) line_height to bound the window
    // from the very first render.
    let visible_window: Memo<(usize, usize)> = Memo::new(move |_| {
        if total < VIRTUALIZE_THRESHOLD {
            return (0, total);
        }
        let lh = line_height.get();
        // A saved offset beyond the estimated height must still render
        // rows for the first measurement, even after the file shrinks.
        let st = scroll_top.get().min(total as f64 * lh);
        let vh = viewport_height.get();
        let start_f = ((st - OVERSCAN_LINES * lh) / lh).floor().max(0.0);
        let end_f = ((st + vh + OVERSCAN_LINES * lh) / lh)
            .ceil()
            .min(total as f64);
        (start_f as usize, end_f as usize)
    });

    let reveal = move |index: usize| {
        let Some(port) = pre_ref.get() else {
            return false;
        };
        if !geometry_measured.get() {
            return false;
        }
        viewport_height.track();
        let height = line_height.get_untracked();
        let revealed = reveal_match(
            port.unchecked_into(),
            scroll_top,
            height,
            index as f64 * height,
            index,
            Some(tab_id),
        );
        if revealed {
            restored_initial_scroll.set(true);
        }
        revealed
    };
    if is_markdown {
        // Wait for the measured extent before revealing the draft. The
        // estimated height can clamp a target near the end of a long file.
        let reveal = reveal.clone();
        let find = state.find_bar_open;
        Effect::new(move |_| {
            if !show_rendered.get()
                && geometry_measured.get()
                && !find.get_untracked()
                && let Some(draft) = composer.get_untracked()
                && let protocol::ReviewAnchor::LineRange { end_line, .. } = draft.location.anchor
            {
                let reveal = reveal.clone();
                leptos::task::spawn_local_scoped_with_cancellation(async move {
                    leptos::task::tick().await;
                    untrack(|| reveal(end_line.saturating_sub(1) as usize));
                });
            }
        });
    }
    if searchable {
        find_state.bind(
            Signal::stored(crate::line_source::LineSource::File(lines.clone())),
            reveal,
        );
    }
    let find_bar_open = state.find_bar_open;
    let center_zone = state.center_zone;
    Effect::new(move |_| {
        if is_markdown
            && find_bar_open.get()
            && center_zone.with(|zone| zone.active_tab_id() == Some(tab_id))
        {
            markdown_rendered.set(false);
        }
    });

    // ── Visible-range prioritization hint (M3) ─────────────────────────────
    // When the visible line window changes, tell the server which byte range is
    // on screen so its background definition resolution resolves those
    // occurrences first. Debounced so a scroll burst sends at most one hint per
    // settle. A pure hint — it never gates which identifiers are clickable.
    let visible_timer: TimeoutClosureSlot = StoredValue::new_local(None);
    on_cleanup(move || clear_timeout_timer(visible_timer));
    {
        let state_for_visible = state.clone();
        let visible_key = key.clone();
        let visible_version = f.version;
        let lines_for_visible = lines.clone();
        let visible_timer_for_effect = visible_timer;
        Effect::new(move |_| {
            let (start, end) = visible_window.get();
            if total == 0 || end <= start {
                return;
            }
            // Map the on-screen line window to an absolute byte range.
            let last = total - 1;
            let start_byte = lines_for_visible.line_start(start.min(last));
            let end_byte = lines_for_visible.line_content_end(end.saturating_sub(1).min(last));
            let range = protocol::ByteRange {
                start: start_byte,
                end: end_byte,
            };

            let Some(window) = web_sys::window() else {
                return;
            };
            // Debounce: cancel a pending send and schedule a fresh one.
            clear_timeout_timer(visible_timer_for_effect);
            let state = state_for_visible.clone();
            let key = visible_key.clone();
            let cb = Closure::<dyn FnMut()>::new(move || {
                crate::actions::send_visible_range(
                    &state,
                    tab_id,
                    key.clone(),
                    visible_version,
                    range,
                );
            });
            let id = window
                .set_timeout_with_callback_and_timeout_and_arguments_0(
                    cb.as_ref().unchecked_ref(),
                    VISIBLE_RANGE_DEBOUNCE_MS,
                )
                .ok();
            if let Some(id) = id {
                visible_timer_for_effect.update_value(|slot| *slot = Some((id, cb)));
            }
        });
    }

    let cmd_link_range: Memo<Option<ByteRange>> = {
        let key = code_intel_key.clone();
        let version = code_intel_version;
        let cmd_held = state.cmd_held;
        Memo::new(move |_| {
            if !cmd_held.get() {
                return None;
            }
            let offset = hovered_offset.get()?;
            code_intel_signal.with(|map| map.get(&key)?.navigable_range_at(version, offset))
        })
    };

    // Per-line diagnostic/link decorations derived from the code-intel signal.
    // Kept in a `Memo` (not folded into `Token`) so decoration logic stays off
    // the per-row text path the wasm test guards. Honors the
    // version-equals-rendered rule: only diagnostics and cmd-link ranges from a
    // `ProjectFileVersion` matching the rendered file version contribute.
    let decorations: Memo<HashMap<usize, LineDecorations>> = {
        let key = code_intel_key.clone();
        let lines = lines.clone();
        let version = code_intel_version;
        Memo::new(move |_| {
            let mut map = code_intel_signal.with(|code_intel| {
                let Some(file) = code_intel.get(&key) else {
                    return HashMap::new();
                };
                if file.rendered_version != Some(version) {
                    return HashMap::new();
                }
                match file.applied() {
                    Some(data) if !data.diagnostics.is_empty() => {
                        build_line_decorations(&lines, &data.diagnostics)
                    }
                    _ => HashMap::new(),
                }
            });
            if let Some(range) = cmd_link_range.get() {
                add_cmd_link_decoration(&mut map, &lines, range);
            }
            map
        })
    };

    let lines_for_render = lines.clone();
    let highlighted_for_render = highlighted.clone();
    let find_for_render = find_state.clone();

    // Transient code-intel notice for this tab (e.g. "definition is outside
    // the project"). The banner clears itself after a few seconds.
    let notice_signal = state.code_intel_notice;
    crate::components::code_intel_ui::install_notice_auto_clear(tab_id);

    // Whether this file has been deleted on disk while its viewer is open.
    // Server-owned signal: a watcher-driven refresh read of a missing file
    // answers `ProjectFileContents { missing: true }` (see `read_file`), which
    // dispatch records on the `OpenFile`. The directory listing is *not*
    // consulted — it is depth-limited and lazily expanded, so absence from it
    // proves nothing for files below the loaded depth.
    let deleted_key = key.clone();
    let open_files = state.open_files;
    let deleted_on_disk: Memo<bool> = Memo::new(move |_| {
        open_files.with(|files| {
            files
                .get(&deleted_key)
                .is_some_and(|open_file| open_file.missing)
        })
    });

    view! {
                            <div class="file-view-header">
                                <span class="file-view-path" title=path_display.clone()>{path_display.clone()}</span>
                                {is_markdown.then(|| view! {
                                    <div class="file-view-mode" role="group" aria-label="Markdown view">
                                        <button
                                            type="button"
                                            aria-pressed=move || markdown_rendered.get().to_string()
                                            on:click=move |_| {
                                                find_bar_open.set(false);
                                                markdown_rendered.set(true);
                                            }
                                        >"Rendered"</button>
                                        <button
                                            type="button"
                                            aria-pressed=move || (!markdown_rendered.get()).to_string()
                                            on:click=move |_| markdown_rendered.set(false)
                                        >"Source"</button>
                                    </div>
                                })}
                                {move || {
                                    let (host, review_id) = draft.get()?;
                                    let decorations = build_review_decorations(
                                        composer,
                                        drag_selection,
                                        review_id,
                                        host,
                                        is_draft,
                                        header_button_target.clone(),
                                    );
                                    Some((decorations.gutter_action_for_file_header)(
                                        header_button_root.clone(),
                                        header_button_path.clone(),
                                    ))
                                }}
                                {
                                    let code_intel_key = code_intel_key.clone();
                                    move || {
                                        let label = code_intel_signal.with(|map| {
                                            let file = map.get(&code_intel_key)?;
                                            // Only show status the server resolved
                                            // against the exact text this view is
                                            // rendering (version-equals-rendered).
                                            if file.rendered_version != Some(code_intel_version) {
                                                return None;
                                            }
                                            file.applied().and_then(|data| {
                                                data.error
                                                    .as_ref()
                                                    .map(code_intel_error_label)
                                                    .or_else(|| {
                                                        data.status.as_ref().map(|status| {
                                                            code_intel_state_label(status.state).to_owned()
                                                        })
                                                    })
                                            })
                                        })?;
                                        let title = label.clone();
                                        Some(view! {
                                            <span class="file-view-code-intel-status" title=title>{label}</span>
                                        })
                                    }
                                }
                                <button class="file-view-close" on:click=on_close title="Close">"×"</button>
                            </div>
                            {move || {
                                let (host, review_id) = draft.get()?;
                                let decorations = build_review_decorations(
                                    composer,
                                    drag_selection,
                                    review_id,
                                    host,
                                    is_draft,
                                    header_thread_target.clone(),
                                );
                                (decorations.decoration_below_file_header)(
                                    header_thread_root.clone(),
                                    header_thread_path.clone(),
                                )
                            }}
                            {move || {
                                deleted_on_disk.get().then(|| view! {
                                    <div
                                        class="file-view-deleted-banner"
                                        data-test="file-view-deleted-banner"
                                    >
                                        "This file was deleted on disk. The content below is the last version seen."
                                    </div>
                                })
                            }}
                            {move || {
                                notice_signal
                                    .with(|notice| {
                                        notice
                                            .as_ref()
                                            .filter(|notice| notice.tab == tab_id)
                                            .map(|notice| notice.message.clone())
                                    })
                                    .map(|message| view! {
                                        <div
                                            class="file-view-code-intel-notice"
                                            data-test="file-view-code-intel-notice"
                                        >
                                            {message}
                                        </div>
                                    })
                            }}
                            {markdown_content.map(|content| view! {
                                <div class="file-view-markdown"
                                    style:display=move || if show_rendered.get() { "" } else { "none" }>
                                    {move || {
                                        if !show_rendered.get() { return None; }
                                        syntax_theme.track();
                                        let review = draft.get().map(|(host_id, review_id)| {
                                            super::review_layer::ReviewSurface {
                                                composer, host_id, review_id, is_draft,
                                                target: markdown_target.clone(),
                                            }
                                        });
                                        Some(super::markdown_review::file_document(&content, markdown_path.clone(), review))
                                    }}
                                </div>
                            })}
                            {if is_binary {
                                binary_preview.map(|binary| view! {
                                    <BinaryPreview
                                        binary=binary
                                        path=path_display.clone()
                                        key=binary_key
                                    />
                                }.into_any())
                            } else {
                                Some(view! { <pre
                                class="file-view-content"
                                style:display=move || if show_rendered.get() { "none" } else { "" }
                                node_ref=pre_ref
                                on:scroll=on_scroll
                                on:click=on_content_click
                                on:contextmenu=on_content_contextmenu
                                on:mousemove=on_content_mousemove
                                on:mouseleave=on_content_mouseleave
                            >
                                // Native scrolling may outrun the DOM publication. Keep the
                                // last complete window pinned until its rows and offset commit.
                                <div class="file-view-window" class:file-view-windowed=windowed>
                                    <div
                                        class="file-view-window-body"
                                        node_ref=window_body_ref
                                        style:top=move || {
                                            if windowed {
                                                let (start, _) = visible_window.get();
                                                format!("{}px", start as f64 * line_height.get() - scroll_top.get())
                                            } else {
                                                "auto".to_owned()
                                            }
                                        }
                                    >
                                        <For
                                            each=move || {
                                                let (s, e) = visible_window.get();
                                                (s..e).collect::<Vec<usize>>()
                                            }
                                            key=|i| *i
                                            let:i
                                        >
                                            {
                                                let text = lines_for_render.line(i).to_owned();
                                                let highlighted_for_row = highlighted_for_render.clone();
                                                let find_for_class = find_for_render.clone();
                                                let row_root = review_root.clone();
                                                let row_path = review_path.clone();
                                                let pointer_root = row_root.clone();
                                                let pointer_path = row_path.clone();
                                                let pointer_target = review_target.clone();
                                                let thread_target = review_target.clone();
                                                view! {
                                                    <div
                                                        class=move || format!("{} diff-line", file_line_class_with_diagnostics(
                                                            i, &find_for_class, decorations, flash_line,
                                                        ))
                                                        data-find-idx=i
                                                        data-anchor-new-line={(i + 1).to_string()}
                                                        data-anchor-old-line=""
                                                    >
                                                        <span
                                                            class="file-line-num"
                                                            data-line-num={(i + 1).to_string()}
                                                            on:pointerdown={
                                                                let row_root = pointer_root.clone();
                                                                let row_path = pointer_path.clone();
                                                                move |event: web_sys::PointerEvent| {
                                                                    event.prevent_default();
                                                                    let Some((host, review_id)) = draft.get_untracked() else {
                                                                        return;
                                                                    };
                                                                    let review = build_review_decorations(
                                                                        composer,
                                                                        drag_selection,
                                                                        review_id,
                                                                        host,
                                                                        is_draft,
                                                                        pointer_target.clone(),
                                                                    );
                                                                    (review.gutter_pointer_down)(
                                                                        row_root.clone(),
                                                                        row_path.clone(),
                                                                        protocol::ReviewDiffSide::New,
                                                                        i as u32 + 1,
                                                                    );
                                                                }
                                                            }
                                                        ></span>
                                                        {move || {
                                                            // Reactive read: when a
                                                            // chunk lands and updates
                                                            // the signal, this closure
                                                            // re-runs and the row
                                                            // swaps from plain text to
                                                            // colored spans. Diagnostic
                                                            // squiggles overlay via the
                                                            // same reactive read of the
                                                            // decorations memo.
                                                            let tokens = highlighted_for_row
                                                                .with(|v| v.get(i).and_then(|t| t.clone()));
                                                            let decos = decorations
                                                                .with(|m| m.get(&i).cloned());
                                                            render_file_line_content(
                                                                text.clone(), tokens, decos,
                                                            )
                                                        }}
                                                    </div>
                                                    {move || {
                                                        if show_rendered.get() { return None; }
                                                        let (host, review_id) = draft.get()?;
                                                        let review = build_review_decorations(
                                                            composer,
                                                            drag_selection,
                                                            review_id,
                                                            host,
                                                            is_draft,
                                                            thread_target.clone(),
                                                        );
                                                        (review.decoration_below_line)(
                                                            row_root.clone(),
                                                            row_path.clone(),
                                                            None,
                                                            Some(i as u32 + 1),
                                                        )
                                                    }}
                                                }
                                            }
                                        </For>
                                    </div>
                                </div>
                                {windowed.then(|| view! {
                                    <div
                                        class="file-view-extent"
                                        aria-hidden="true"
                                        style:height=move || format!("{}px", total as f64 * line_height.get() + decoration_height.get())
                                    ></div>
                                })}
                            </pre> }.into_any())
                            }}
                            {move || {
                                context_menu.get().map(|m| view! {
                                    <CodeIntelContextMenu
                                        menu=context_menu
                                        x=m.x
                                        y=m.y
                                        target=m.target.clone()
                                        disabled_reason=m.disabled_reason.clone()
                                    />
                                })
                            }}
    }
}

#[component]
fn BinaryPreview(
    binary: protocol::ProjectBinaryFilePayload,
    path: String,
    key: FileResourceKey,
) -> impl IntoView {
    let zoom = RwSignal::new(1.0_f64);
    let fit = RwSignal::new(true);
    let loaded = RwSignal::new(false);
    let natural_size = RwSignal::new(None::<(u32, u32)>);
    let size = format_file_size(binary.size_bytes);
    let mime_type = binary.mime_type.clone();
    let had_preview_bytes = binary.data_base64.is_some();
    let source = binary
        .data_base64
        .as_deref()
        .and_then(|data| create_binary_object_url(data, &binary.mime_type).ok());
    let failed = RwSignal::new(had_preview_bytes && source.is_none());
    let source_for_cleanup = source.clone();
    on_cleanup(move || {
        if let Some(source) = source_for_cleanup.as_deref() {
            revoke_binary_object_url(source);
        }
    });
    let decode_error = move |_| failed.set(true);
    let mark_loaded = move |_| loaded.set(true);
    let image_loaded = move |event: web_sys::Event| {
        if let Some(image) = event
            .target()
            .and_then(|target| target.dyn_into::<web_sys::HtmlImageElement>().ok())
        {
            natural_size.set(Some((image.natural_width(), image.natural_height())));
        }
        loaded.set(true);
    };

    view! {
        <section class="binary-preview" aria-label="Binary file preview">
            <div class="binary-preview-meta">
                <span>{mime_type.clone()}</span>
                <span>{size}</span>
            </div>
            {move || {
                if failed.get() {
                    return view! {
                        <div class="binary-preview-state" role="alert">
                            <strong>"Preview could not be decoded"</strong>
                            <span>"The file may be damaged or use a codec this platform does not support."</span>
                            <code>{path.clone()}</code>
                            <BinaryFallbackActions key=key.clone() />
                        </div>
                    }.into_any();
                }
                let Some(src) = source.clone() else {
                    let message = binary.preview_error.clone().unwrap_or_else(|| {
                        "Tyde does not have an inline preview for this file type.".to_owned()
                    });
                    return view! {
                        <div class="binary-preview-state">
                            <strong>"No inline preview available"</strong>
                            <span>{message}</span>
                            <code>{path.clone()}</code>
                            <BinaryFallbackActions key=key.clone() />
                        </div>
                    }.into_any();
                };
                if mime_type.starts_with("image/") {
                    view! {
                        <div class="binary-image-toolbar" aria-label="Image zoom controls">
                            <button on:click=move |_| { fit.set(true); zoom.set(1.0); }>
                                "Fit"
                            </button>
                            <button on:click=move |_| { fit.set(false); zoom.set(1.0); }>
                                "Actual size"
                            </button>
                            <button aria-label="Zoom out" on:click=move |_| {
                                fit.set(false);
                                zoom.update(|value| *value = (*value - 0.25).max(0.25));
                            }>"−"</button>
                            <span>{move || format!("{}%", (zoom.get() * 100.0).round())}</span>
                            <button aria-label="Zoom in" on:click=move |_| {
                                fit.set(false);
                                zoom.update(|value| *value = (*value + 0.25).min(8.0));
                            }>"+"</button>
                        </div>
                        <div class="binary-image-stage">
                            <div
                                class="binary-image-canvas"
                                class:binary-image-canvas-fit=move || fit.get()
                            >
                                <img
                                    src=src
                                    alt=format!("Preview of {path}")
                                    class:binary-image-fit=move || fit.get()
                                    style:width=move || {
                                        (!fit.get()).then(|| {
                                            natural_size.get().map(|(width, _)| {
                                                format!("{}px", width as f64 * zoom.get())
                                            })
                                        }).flatten()
                                    }
                                    style:height=move || {
                                        (!fit.get()).then(|| {
                                            natural_size.get().map(|(_, height)| {
                                                format!("{}px", height as f64 * zoom.get())
                                            })
                                        }).flatten()
                                    }
                                    on:load=image_loaded
                                    on:error=decode_error
                                />
                            </div>
                            {move || (!loaded.get()).then(|| view! {
                                <div class="binary-preview-loading" role="status">
                                    "Loading preview…"
                                </div>
                            })}
                        </div>
                    }.into_any()
                } else if mime_type.starts_with("video/") {
                    view! {
                        <div class="binary-media-stage">
                            <video
                                src=src
                                controls=true
                                on:loadedmetadata=mark_loaded
                                on:error=decode_error
                            >
                                "This platform cannot play this video."
                            </video>
                            {move || (!loaded.get()).then(|| view! {
                                <div class="binary-preview-loading" role="status">
                                    "Loading preview…"
                                </div>
                            })}
                        </div>
                    }.into_any()
                } else if mime_type.starts_with("audio/") {
                    view! {
                        <div class="binary-audio-stage">
                            <div class="binary-file-icon" aria-hidden="true">"♪"</div>
                            <audio
                                src=src
                                controls=true
                                on:loadedmetadata=mark_loaded
                                on:error=decode_error
                            >
                                "This platform cannot play this audio."
                            </audio>
                            {move || (!loaded.get()).then(|| view! {
                                <div class="binary-preview-loading" role="status">
                                    "Loading preview…"
                                </div>
                            })}
                        </div>
                    }.into_any()
                } else {
                    view! {
                        <object
                            class="binary-pdf-preview"
                            data=src
                            type="application/pdf"
                            on:load=mark_loaded
                            on:error=decode_error
                        >
                            <div class="binary-preview-state">
                                "This platform cannot display the PDF preview."
                            </div>
                        </object>
                    }.into_any()
                }
            }}
        </section>
    }
}

#[component]
fn BinaryFallbackActions(key: FileResourceKey) -> impl IntoView {
    let open_key = key.clone();
    view! {
        <div class="binary-preview-actions">
            <button on:click=move |_| {
                crate::actions::request_project_path_action(
                    open_key.clone(),
                    protocol::ProjectOpenPathAction::OpenExternally,
                );
            }>
                "Open externally"
            </button>
            <button on:click=move |_| {
                crate::actions::request_project_path_action(
                    key.clone(),
                    protocol::ProjectOpenPathAction::Reveal,
                );
            }>
                "Reveal in file manager"
            </button>
        </div>
    }
}

fn create_binary_object_url(data_base64: &str, mime_type: &str) -> Result<String, String> {
    let function = js_sys::Function::new_with_args(
        "data,mime",
        "const raw = atob(data); \
         const bytes = new Uint8Array(raw.length); \
         for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i); \
         return URL.createObjectURL(new Blob([bytes], { type: mime }));",
    );
    function
        .call2(
            &wasm_bindgen::JsValue::NULL,
            &wasm_bindgen::JsValue::from_str(data_base64),
            &wasm_bindgen::JsValue::from_str(mime_type),
        )
        .map_err(|error| format!("failed to create media resource: {error:?}"))?
        .as_string()
        .ok_or_else(|| "browser did not return a media resource URL".to_owned())
}

fn revoke_binary_object_url(url: &str) {
    let function = js_sys::Function::new_with_args("url", "URL.revokeObjectURL(url);");
    let _ = function.call1(
        &wasm_bindgen::JsValue::NULL,
        &wasm_bindgen::JsValue::from_str(url),
    );
}

fn format_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes / KIB)
    } else {
        format!("{} bytes", bytes as u64)
    }
}

/// Yield to the browser between fallback-highlight chunks so the UI
/// doesn't freeze on large files when the worker isn't available.
async fn yield_to_browser() {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        if let Some(window) = web_sys::window() {
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

/// First-chunk size for the fallback path. Intentionally smaller than
/// `FALLBACK_CHUNK_LINES` so colored text appears in the visible
/// viewport quickly even on cold syntect (where each line costs
/// ~10-20ms in debug builds — a 200-line first chunk would block the
/// main thread for several seconds). After the first chunk lands the
/// regex/parser caches are warm and full-size chunks are cheap.
const FALLBACK_FIRST_CHUNK_LINES: usize = 40;

/// Main-thread fallback used when the highlight worker can't be
/// instantiated. Mirrors the pre-worker behavior: spawn_local + chunked
/// LineHighlighter with a per-chunk yield. Same generation-counter
/// cancellation as the worker path.
fn run_fallback_highlight(
    syntax: &'static syntect::parsing::SyntaxReference,
    lines: crate::line_source::FileLines,
    highlighted: ArcRwSignal<Vec<Option<LineTokens>>>,
    generation: ArcRwSignal<u32>,
    my_gen: u32,
    perf_key: String,
) {
    spawn_local(async move {
        // Yield once before any syntect work so the parent component
        // can paint its plain-text DOM. Without this the spawn_local
        // body runs in the same microtask burst as the mount, and the
        // first chunk's regex-compile cost (~hundreds of ms on cold
        // syntect) shows up as click latency.
        yield_to_browser().await;
        if generation.get_untracked() != my_gen {
            return;
        }
        let task_t0 = crate::perf::now_ms();
        crate::perf::log_phase(
            "file_open",
            "hl_started",
            &perf_key,
            &format!(" lines={} via=fallback", lines.len()),
        );
        let mut hl = LineHighlighter::new(syntax);
        let mut i = 0usize;
        let mut chunks = 0u32;
        let mut first_chunk_logged = false;
        let mut chunk_size = FALLBACK_FIRST_CHUNK_LINES;
        while i < lines.len() {
            if generation.get_untracked() != my_gen {
                return;
            }
            let end = (i + chunk_size).min(lines.len());
            let chunk_tokens: Vec<LineTokens> =
                (i..end).map(|j| hl.highlight_one(lines.line(j))).collect();
            if generation.get_untracked() != my_gen {
                return;
            }
            highlighted.update(|v| {
                for (offset, toks) in chunk_tokens.into_iter().enumerate() {
                    if let Some(slot) = v.get_mut(i + offset) {
                        *slot = Some(toks);
                    }
                }
            });
            i = end;
            chunks += 1;
            if !first_chunk_logged {
                let dt = crate::perf::now_ms() - task_t0;
                crate::perf::log_phase(
                    "file_open",
                    "hl_first_chunk",
                    &perf_key,
                    &format!(" through={i} took={dt:.1}ms via=fallback"),
                );
                first_chunk_logged = true;
            }
            chunk_size = FALLBACK_CHUNK_LINES;
            yield_to_browser().await;
        }
        let dt = crate::perf::now_ms() - task_t0;
        crate::perf::log_phase(
            "file_open",
            "hl_finished",
            &perf_key,
            &format!(" chunks={chunks} took={dt:.1}ms via=fallback"),
        );
    });
}

fn file_line_class(line_idx: usize, find: &FindState) -> &'static str {
    let results = find.results.get();
    if !results.match_set.contains(&line_idx) {
        return "file-line";
    }
    let active = find.active_index.get();
    if active >= 0 && results.match_lines.get(active as usize) == Some(&line_idx) {
        "file-line find-hit-active"
    } else {
        "file-line find-hit"
    }
}

/// The row class plus a gutter-severity class derived from this line's
/// diagnostics. Reads both the find results and the decorations memo so the row
/// re-renders when either changes. The base `file-line` class is preserved so
/// structural test selectors and layout are unaffected.
fn file_line_class_with_diagnostics(
    line_idx: usize,
    find: &FindState,
    decorations: Memo<HashMap<usize, LineDecorations>>,
    flash_line: RwSignal<Option<u32>>,
) -> String {
    let base = file_line_class(line_idx, find);
    let gutter = decorations.with(|map| map.get(&line_idx).and_then(|d| d.gutter));
    // Transient goto-target flash (1-based in the signal).
    let flash = if flash_line.get() == Some(line_idx as u32 + 1) {
        " file-line-goto-flash"
    } else {
        ""
    };
    format!("{base}{}{flash}", gutter_class(gutter))
}

/// How long the goto-target line stays highlighted after a jump.
const GOTO_FLASH_MS: i32 = 1600;

/// Per-line diagnostic decorations: a gutter dot severity and the squiggle
/// spans/link spans (byte ranges relative to the line start).
#[derive(Clone, Debug, Default, PartialEq)]
struct LineDecorations {
    /// Highest-severity diagnostic touching this line → the gutter dot.
    gutter: Option<CodeIntelSeverity>,
    /// `(start_byte, end_byte, severity)` spans relative to the line start.
    /// Half-open and non-empty.
    spans: Vec<(u32, u32, CodeIntelSeverity)>,
    /// Cmd-hover go-to-definition affordance span. At most one symbol is
    /// highlighted at a time, but this stays a vec so multi-line ranges still
    /// render without special cases.
    cmd_links: Vec<(u32, u32)>,
}

fn severity_rank(severity: CodeIntelSeverity) -> u8 {
    match severity {
        CodeIntelSeverity::Error => 3,
        CodeIntelSeverity::Warning => 2,
        CodeIntelSeverity::Information => 1,
        CodeIntelSeverity::Hint => 0,
    }
}

/// Keep whichever severity is more severe.
fn more_severe(
    current: Option<CodeIntelSeverity>,
    candidate: CodeIntelSeverity,
) -> Option<CodeIntelSeverity> {
    match current {
        Some(existing) if severity_rank(existing) >= severity_rank(candidate) => Some(existing),
        _ => Some(candidate),
    }
}

fn severity_token(severity: CodeIntelSeverity) -> &'static str {
    match severity {
        CodeIntelSeverity::Error => "error",
        CodeIntelSeverity::Warning => "warning",
        CodeIntelSeverity::Information => "info",
        CodeIntelSeverity::Hint => "hint",
    }
}

fn gutter_class(severity: Option<CodeIntelSeverity>) -> &'static str {
    match severity {
        Some(CodeIntelSeverity::Error) => " code-intel-gutter-error",
        Some(CodeIntelSeverity::Warning) => " code-intel-gutter-warning",
        Some(CodeIntelSeverity::Information) => " code-intel-gutter-info",
        Some(CodeIntelSeverity::Hint) => " code-intel-gutter-hint",
        None => "",
    }
}

/// Map absolute-file-byte diagnostics onto per-line decorations. A diagnostic
/// spanning multiple lines contributes a squiggle on each covered line and a
/// gutter dot on each. Byte offsets are clamped to each line's content.
fn build_line_decorations(
    lines: &FileLines,
    diagnostics: &[CodeIntelDiagnostic],
) -> HashMap<usize, LineDecorations> {
    let mut map: HashMap<usize, LineDecorations> = HashMap::new();
    let line_count = lines.len();
    if line_count == 0 {
        return map;
    }
    for diagnostic in diagnostics {
        let start = diagnostic.range.start;
        let end = diagnostic.range.end.max(start);
        let last_byte = end.saturating_sub(1).max(start);
        let start_line = lines.line_for_byte(start);
        let end_line = lines.line_for_byte(last_byte);
        for line_idx in start_line..=end_line {
            if line_idx >= line_count {
                break;
            }
            let line_start = lines.line_start(line_idx);
            let line_end = lines.line_content_end(line_idx);
            let entry = map.entry(line_idx).or_default();
            entry.gutter = more_severe(entry.gutter, diagnostic.severity);
            let seg_start = start.max(line_start);
            let seg_end = end.min(line_end);
            if seg_end > seg_start {
                entry.spans.push((
                    seg_start - line_start,
                    seg_end - line_start,
                    diagnostic.severity,
                ));
            }
        }
    }
    map
}

fn add_cmd_link_decoration(
    map: &mut HashMap<usize, LineDecorations>,
    lines: &FileLines,
    range: ByteRange,
) {
    let line_count = lines.len();
    if line_count == 0 || range.end <= range.start {
        return;
    }
    let start_line = lines.line_for_byte(range.start);
    let end_line = lines.line_for_byte(range.end.saturating_sub(1));
    for line_idx in start_line..=end_line {
        if line_idx >= line_count {
            break;
        }
        let line_start = lines.line_start(line_idx);
        let line_end = lines.line_content_end(line_idx);
        let seg_start = range.start.max(line_start);
        let seg_end = range.end.min(line_end);
        if seg_end > seg_start {
            map.entry(line_idx)
                .or_default()
                .cmd_links
                .push((seg_start - line_start, seg_end - line_start));
        }
    }
}

/// The most severe squiggle covering byte position `pos` (relative to the line
/// start), if any.
fn squiggle_severity_at(
    pos: u32,
    spans: &[(u32, u32, CodeIntelSeverity)],
) -> Option<CodeIntelSeverity> {
    let mut best = None;
    for (start, end, severity) in spans {
        if *start <= pos && pos < *end {
            best = more_severe(best, *severity);
        }
    }
    best
}

fn cmd_link_active_at(pos: u32, spans: &[(u32, u32)]) -> bool {
    spans.iter().any(|(start, end)| *start <= pos && pos < *end)
}

/// Render a file line's text inside the row. Emits a `<code>` element so
/// monospace/whitespace styling stays scoped, with either pre-tokenized colored
/// spans or a single plain-text node when no tokens are available. Diagnostic
/// squiggles (if any) split spans at byte boundaries and add a wavy-underline
/// class — the **rendered characters are identical** with or without the
/// overlay (the split-at-boundary invariant the wasm test guards).
fn render_file_line_content(
    text: String,
    tokens: Option<LineTokens>,
    decorations: Option<LineDecorations>,
) -> AnyView {
    let squiggles: &[(u32, u32, CodeIntelSeverity)] = decorations
        .as_ref()
        .map(|d| d.spans.as_slice())
        .unwrap_or(&[]);
    let cmd_links: &[(u32, u32)] = decorations
        .as_ref()
        .map(|d| d.cmd_links.as_slice())
        .unwrap_or(&[]);
    match tokens {
        Some(toks) if !toks.is_empty() => {
            if squiggles.is_empty() && cmd_links.is_empty() {
                // Unchanged fast path: one styled span per token.
                let spans: Vec<AnyView> = toks
                    .into_iter()
                    .map(|t| {
                        let style = format!("color:{}", color_to_css(t.fg));
                        view! { <span style=style>{t.text}</span> }.into_any()
                    })
                    .collect();
                view! { <code class="file-line-code">{spans}</code> }.into_any()
            } else {
                let spans = decorate_tokens(toks, squiggles, cmd_links);
                view! { <code class="file-line-code">{spans}</code> }.into_any()
            }
        }
        _ => {
            if squiggles.is_empty() && cmd_links.is_empty() {
                view! { <code class="file-line-code">{text}</code> }.into_any()
            } else {
                let spans = decorate_plain(&text, squiggles, cmd_links);
                view! { <code class="file-line-code">{spans}</code> }.into_any()
            }
        }
    }
}

/// Split tokenized spans at squiggle boundaries, preserving color and text.
fn decorate_tokens(
    tokens: LineTokens,
    squiggles: &[(u32, u32, CodeIntelSeverity)],
    cmd_links: &[(u32, u32)],
) -> Vec<AnyView> {
    let mut out = Vec::new();
    let mut offset: u32 = 0;
    for token in tokens {
        let color = color_to_css(token.fg);
        push_decorated_segment(
            &token.text,
            offset,
            Some(&color),
            squiggles,
            cmd_links,
            &mut out,
        );
        offset += token.text.len() as u32;
    }
    out
}

/// Split a single plain-text line at squiggle boundaries (no syntax color).
fn decorate_plain(
    text: &str,
    squiggles: &[(u32, u32, CodeIntelSeverity)],
    cmd_links: &[(u32, u32)],
) -> Vec<AnyView> {
    let mut out = Vec::new();
    push_decorated_segment(text, 0, None, squiggles, cmd_links, &mut out);
    out
}

/// Emit one base segment (`seg_text` starting at byte `seg_start` within the
/// line) as one or more `<span>`s, cutting at any squiggle edges that fall on a
/// char boundary inside the segment. Each piece keeps the segment's color and
/// gains a squiggle class if it lies within a diagnostic range. Non-boundary
/// edges are ignored so the text is never sliced mid-char (and never dropped).
fn push_decorated_segment(
    seg_text: &str,
    seg_start: u32,
    color: Option<&str>,
    squiggles: &[(u32, u32, CodeIntelSeverity)],
    cmd_links: &[(u32, u32)],
    out: &mut Vec<AnyView>,
) {
    let seg_end = seg_start + seg_text.len() as u32;
    let mut cuts: Vec<u32> = vec![seg_start, seg_end];
    for (start, end, _) in squiggles {
        for edge in [*start, *end] {
            if edge > seg_start && edge < seg_end {
                let rel = (edge - seg_start) as usize;
                if seg_text.is_char_boundary(rel) {
                    cuts.push(edge);
                }
            }
        }
    }
    for (start, end) in cmd_links {
        for edge in [*start, *end] {
            if edge > seg_start && edge < seg_end {
                let rel = (edge - seg_start) as usize;
                if seg_text.is_char_boundary(rel) {
                    cuts.push(edge);
                }
            }
        }
    }
    cuts.sort_unstable();
    cuts.dedup();

    for window in cuts.windows(2) {
        let (p, q) = (window[0], window[1]);
        if q <= p {
            continue;
        }
        let piece = &seg_text[(p - seg_start) as usize..(q - seg_start) as usize];
        if piece.is_empty() {
            continue;
        }
        let severity = squiggle_severity_at(p, squiggles);
        let cmd_link = cmd_link_active_at(p, cmd_links);
        out.push(make_line_span(piece, color, severity, cmd_link, p, q));
    }
}

// ── Go-to-definition / hover: byte offset under a point ─────────────────────

/// Absolute file byte offset for a DOM caret at (`node`, `offset`) — the shared
/// core of click navigation, hover, and F12. Returns `None` when the caret
/// isn't over file text (e.g. the gutter, a spacer, or outside any
/// `.file-line`).
fn byte_offset_from_caret(lines: &FileLines, node: &web_sys::Node, offset: u32) -> Option<u32> {
    let element = node_to_element(node)?;
    let row = element.closest(".file-line").ok().flatten()?;
    let line_idx: usize = row.get_attribute("data-find-idx")?.parse().ok()?;
    if line_idx >= lines.len() {
        return None;
    }
    let code = row.query_selector(".file-line-code").ok().flatten()?;
    let code_node: &web_sys::Node = code.unchecked_ref();
    let utf16_col = utf16_col_in_code(code_node, node, offset)?;
    let line_byte = line_byte_for_utf16_col(lines.line(line_idx), utf16_col);
    Some(lines.line_start(line_idx) + line_byte)
}

/// Absolute file byte offset for a DOM `Range`'s start (used by F12, which reads
/// the current selection).
fn byte_offset_from_range(lines: &FileLines, range: &web_sys::Range) -> Option<u32> {
    let node = range.start_container().ok()?;
    let offset = range.start_offset().ok()?;
    byte_offset_from_caret(lines, &node, offset)
}

struct HoverTarget {
    offset: u32,
    line_idx: usize,
    line_byte: u32,
    anchor_left: f64,
    anchor_top: f64,
    anchor_bottom: f64,
}

/// Absolute file byte offset under a viewport point. `None` if the point isn't
/// over file text.
fn byte_offset_at_point(lines: &FileLines, client_x: f64, client_y: f64) -> Option<u32> {
    let hit = caret_at_point(client_x, client_y)?;
    byte_offset_from_caret(lines, &hit.node, hit.offset)
}

fn hover_target_at_point(lines: &FileLines, client_x: f64, client_y: f64) -> Option<HoverTarget> {
    let caret = caret_at_point(client_x, client_y)?;
    let offset = byte_offset_from_caret(lines, &caret.node, caret.offset)?;
    let line_idx = lines.line_for_byte(offset);
    let line_byte = offset - lines.line_start(line_idx);
    let (anchor_left, anchor_top, anchor_bottom) = match caret.rect {
        Some(rect) => (rect.left(), rect.top(), rect.bottom()),
        None => (client_x, client_y, client_y + 16.0),
    };
    Some(HoverTarget {
        offset,
        line_idx,
        line_byte,
        anchor_left,
        anchor_top,
        anchor_bottom,
    })
}

/// Whether any diagnostic covers `offset` at the rendered `version` — the
/// other hover-worthy target besides identifiers.
fn has_diagnostics_at(
    state: &AppState,
    key: &FileResourceKey,
    version: protocol::ProjectFileVersion,
    offset: u32,
) -> bool {
    let code_intel_key = crate::state::CodeIntelKey {
        host_id: key.host_id.clone(),
        project_id: key.project_id.clone(),
        path: key.path.clone(),
    };
    state.code_intel.with_untracked(|map| {
        map.get(&code_intel_key)
            .is_some_and(|file| !file.diagnostics_at(version, offset).is_empty())
    })
}

/// Debounce before firing a hover request, so a moving pointer doesn't spam the
/// server. Matches the typical editor hover delay.
const HOVER_DEBOUNCE_MS: i32 = 250;

/// Debounce before sending a `code_intel_set_visible_range` hint, so a scroll
/// burst coalesces into a single prioritization update once scrolling settles.
const VISIBLE_RANGE_DEBOUNCE_MS: i32 = 120;

/// Go-to-definition from the current caret / selection (the F12 keybinding,
/// which has no file context of its own). Resolves against the file most
/// recently interacted with (`code_intel_focus`) using the live DOM selection;
/// a no-op when nothing is focused or selected. Public so `app.rs`'s global
/// keydown listener can call it.
pub fn navigate_from_current_selection(state: &AppState) {
    let Some(focus) = state.code_intel_focus.get_untracked() else {
        return;
    };
    let Some((version, content)) = state.open_files.with_untracked(|files| {
        files
            .get(&focus.key)
            .filter(|file| file.version == focus.version)
            .and_then(|of| of.contents.clone().map(|content| (of.version, content)))
    }) else {
        return;
    };
    let lines = FileLines::new(&content);
    let Some(selection) = web_sys::window().and_then(|w| w.get_selection().ok().flatten()) else {
        return;
    };
    let Ok(range) = selection.get_range_at(0) else {
        return;
    };
    if let Some(offset) = byte_offset_from_range(&lines, &range) {
        crate::actions::navigate_to_definition(state, focus.tab, focus.key, version, offset);
    }
}

/// Find-references from the current caret / selection (the Shift+F12
/// keybinding). Like [`navigate_from_current_selection`] it resolves against the
/// file most recently interacted with (`code_intel_focus`) using the live DOM
/// selection; a no-op when nothing is focused or selected. The selected text (if
/// it's a short single token) is captured as the panel's symbol label. Public so
/// `app.rs`'s global keydown listener can call it.
pub fn find_references_from_current_selection(state: &AppState) {
    let Some(focus) = state.code_intel_focus.get_untracked() else {
        return;
    };
    let Some((version, content)) = state.open_files.with_untracked(|files| {
        files
            .get(&focus.key)
            .filter(|file| file.version == focus.version)
            .and_then(|of| of.contents.clone().map(|content| (of.version, content)))
    }) else {
        return;
    };
    let lines = FileLines::new(&content);
    let Some(selection) = web_sys::window().and_then(|w| w.get_selection().ok().flatten()) else {
        return;
    };
    let Ok(range) = selection.get_range_at(0) else {
        return;
    };
    // A short, single-token selection makes a nice "References to `foo`" header;
    // anything longer (or empty) is dropped and the panel shows a generic title.
    let symbol = {
        let text = selection.to_string().as_string().unwrap_or_default();
        let trimmed = text.trim();
        if !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.contains(char::is_whitespace) {
            Some(trimmed.to_owned())
        } else {
            None
        }
    };
    if let Some(offset) = byte_offset_from_range(&lines, &range) {
        crate::actions::start_find_references(state, focus.tab, focus.key, version, offset, symbol);
    }
}

/// Compute the byte offset under (`client_x`, `client_y`) and, if it lands on an
/// identifier on this file, fire a debounced hover request anchored to the
/// hovered char. Non-identifier targets (whitespace, punctuation) dismiss any
/// open popover. Deduped against the current popover's offset to avoid flicker
/// while the pointer sits on the same identifier.
fn maybe_request_hover(
    state: &AppState,
    lines: &FileLines,
    tab: TabId,
    key: FileResourceKey,
    version: protocol::ProjectFileVersion,
    client_x: f64,
    client_y: f64,
) {
    let Some(target) = hover_target_at_point(lines, client_x, client_y) else {
        crate::actions::dismiss_hover(state);
        return;
    };
    // Identifier chars get a hover; so does any byte covered by a diagnostic
    // (a flagged string literal or operator has a message worth reading even
    // though it isn't identifier-shaped). Everything else dismisses.
    if !is_identifier_byte(lines.line(target.line_idx), target.line_byte)
        && !has_diagnostics_at(state, &key, version, target.offset)
    {
        crate::actions::dismiss_hover(state);
        return;
    }
    // Already showing/awaiting a hover for this exact identifier: leave it.
    if state.code_intel_hover.with_untracked(|hover| {
        hover.as_ref().is_some_and(|popover| {
            popover.tab == tab && popover.key == key && popover.offset == target.offset
        })
    }) {
        return;
    }
    crate::actions::request_hover(
        state,
        tab,
        key,
        version,
        target.offset,
        target.anchor_left,
        target.anchor_top,
        target.anchor_bottom,
    );
}

fn make_line_span(
    text: &str,
    color: Option<&str>,
    severity: Option<CodeIntelSeverity>,
    cmd_link: bool,
    start: u32,
    end: u32,
) -> AnyView {
    let style = color.map(|c| format!("color:{c}"));
    let class = match (severity, cmd_link) {
        (Some(s), true) => Some(format!(
            "code-intel-squiggle code-intel-squiggle-{} code-intel-cmd-link",
            severity_token(s)
        )),
        (Some(s), false) => Some(format!(
            "code-intel-squiggle code-intel-squiggle-{}",
            severity_token(s)
        )),
        (None, true) => Some("code-intel-cmd-link".to_owned()),
        (None, false) => None,
    };
    let data_cmd_link = cmd_link.then_some("true");
    let data_range = cmd_link.then(|| format!("{start}:{end}"));
    view! {
        <span
            class=class
            style=style
            data-code-intel-cmd-link=data_cmd_link
            data-code-intel-range=data_range
        >
            {text.to_owned()}
        </span>
    }
    .into_any()
}

/// Render-layer tests for `FileView`.
///
/// Asserts on what the user perceives: line count, visible text, and geometry
/// (the gap between consecutive rendered lines vs. the height of a single row).
/// Avoid asserting on internal class names or DOM structure so the tests
/// survive refactors of the component as long as the rendered output stays
/// correct.
///
/// Run with: `tools/run-wasm-tests.sh wasm_tests::` (the script handles
/// chromedriver and `wasm-bindgen-cli` setup automatically — see CLAUDE.md).
#[cfg(all(test, target_arch = "wasm32"))]
mod wasm_tests {
    use super::*;
    use crate::state::{AppState, FileResourceKey, OpenFile, OpenTarget};
    use crate::wasm_test_support::ScopedRoot;
    use crate::wasm_test_support::mount_to;
    use protocol::{
        ProjectBinaryFilePayload, ProjectFileVersion, ProjectId, ProjectPath, ProjectRootPath,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;
    use web_sys::{Element, HtmlElement};

    wasm_bindgen_test_configure!(run_in_browser);

    fn file_key(path: ProjectPath) -> FileResourceKey {
        FileResourceKey {
            host_id: "h".to_owned(),
            project_id: ProjectId("p".to_owned()),
            path,
        }
    }

    /// Inject the production stylesheet once per test session so layout
    /// assertions reflect real styling.
    const PROD_STYLES: &str = include_str!("../../styles.css");

    fn ensure_styles_loaded() {
        let document = web_sys::window().unwrap().document().unwrap();
        if document.get_element_by_id("test-prod-styles-app").is_none() {
            let style = document.create_element("style").unwrap();
            style.set_id("test-prod-styles-app");
            style.set_text_content(Some(PROD_STYLES));
            document.head().unwrap().append_child(&style).unwrap();
        }
    }

    /// Create a fresh, sized container appended to the document body so child
    /// elements have a real layout box. Its scoped guard dereferences to the
    /// `HtmlElement` passed to `mount_to`.
    fn make_container() -> ScopedRoot {
        let document = web_sys::window().unwrap().document().unwrap();
        let container = document.create_element("div").unwrap();
        // Give the container a deterministic size so flex children lay out
        // predictably regardless of the headless browser viewport.
        container
            .set_attribute(
                "style",
                "position: fixed; top: 0; left: 0; width: 800px; height: 600px; \
                 z-index: 2147483647; background: white; \
                 display: flex; flex-direction: column;",
            )
            .unwrap();
        document.body().unwrap().append_child(&container).unwrap();
        ScopedRoot::new(container.dyn_into::<HtmlElement>().unwrap(), "file-view")
    }

    /// Install a stub that captures outbound `send_host_line` Tauri invokes
    /// (instead of hitting Tauri), so a test can inspect frames put on the wire.
    fn install_send_stub() {
        js_sys::eval(
            r#"
            (function() {
                window.__test_send_calls = [];
                const sent = new EventTarget();
                const counts = new Map();
                window.__test_send_calls.after = (kind, n) => new Promise(resolve => {
                    function ready() {
                        if (counts.get(kind) >= n) {
                            sent.removeEventListener(kind, ready);
                            resolve();
                        }
                    }
                    sent.addEventListener(kind, ready);
                    ready();
                });
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    window.__test_send_calls.push([cmd, JSON.stringify(args || {})]);
                    if (cmd === "send_host_line") {
                        const kind = JSON.parse(args.line).kind;
                        counts.set(kind, (counts.get(kind) || 0) + 1);
                        sent.dispatchEvent(new Event(kind));
                    }
                    return Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
            })();
            "#,
        )
        .expect("install send stub");
    }

    /// Synthesize a Cmd/Ctrl+click at the left edge of the first rendered line's
    /// code, over an identifier (so a byte offset resolves under the caret).
    fn cmd_click_first_line(container: &HtmlElement) {
        let code = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("code element present");
        let rect = code.get_bounding_client_rect();
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_ctrl_key(true);
        init.set_meta_key(true);
        init.set_client_x((rect.left() + 1.0) as i32);
        init.set_client_y((rect.top() + rect.height() / 2.0) as i32);
        let event = web_sys::MouseEvent::new_with_mouse_event_init_dict("click", &init).unwrap();
        code.dispatch_event(&event).unwrap();
    }

    fn code_point_for_utf16_col(container: &HtmlElement, utf16_col: u32) -> (i32, i32) {
        let code = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("code element present");
        let code_node: &web_sys::Node = code.unchecked_ref();
        let document = web_sys::window().unwrap().document().unwrap();
        let mut remaining = utf16_col;
        for text_node in crate::code_intel_dom::descendant_text_nodes(code_node) {
            let text = text_node.text_content().unwrap_or_default();
            let len = text.encode_utf16().count() as u32;
            if remaining < len {
                let range = document.create_range().unwrap();
                range.set_start(&text_node, remaining).unwrap();
                range.set_end(&text_node, remaining + 1).unwrap();
                let rect = range.get_bounding_client_rect();
                return (
                    (rect.left() + rect.width() / 2.0) as i32,
                    (rect.top() + rect.height() / 2.0) as i32,
                );
            }
            remaining -= len;
        }
        let rect = code.get_bounding_client_rect();
        (
            (rect.left() + 1.0) as i32,
            (rect.top() + rect.height() / 2.0) as i32,
        )
    }

    fn mousemove_code_utf16_col(container: &HtmlElement, utf16_col: u32) {
        mousemove_code_utf16_col_in(container, ".file-line-code", utf16_col);
    }

    fn mousemove_code_utf16_col_in(container: &HtmlElement, selector: &str, utf16_col: u32) {
        let code = container
            .query_selector(selector)
            .unwrap()
            .expect("code element present");
        let code_node: &web_sys::Node = code.unchecked_ref();
        let document = web_sys::window().unwrap().document().unwrap();
        let mut remaining = utf16_col;
        let mut point = None;
        for text_node in crate::code_intel_dom::descendant_text_nodes(code_node) {
            let text = text_node.text_content().unwrap_or_default();
            let len = text.encode_utf16().count() as u32;
            if remaining < len {
                let range = document.create_range().unwrap();
                range.set_start(&text_node, remaining).unwrap();
                range.set_end(&text_node, remaining + 1).unwrap();
                let rect = range.get_bounding_client_rect();
                point = Some((
                    (rect.left() + rect.width() / 2.0) as i32,
                    (rect.top() + rect.height() / 2.0) as i32,
                ));
                break;
            }
            remaining -= len;
        }
        let (x, y) = point.unwrap_or_else(|| {
            let rect = code.get_bounding_client_rect();
            (
                (rect.left() + 1.0) as i32,
                (rect.top() + rect.height() / 2.0) as i32,
            )
        });
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_client_x(x);
        init.set_client_y(y);
        let event =
            web_sys::MouseEvent::new_with_mouse_event_init_dict("mousemove", &init).unwrap();
        code.dispatch_event(&event).unwrap();
    }

    fn recorded_code_intel_routes(kind: &str) -> Vec<(String, String, String)> {
        let calls = js_sys::eval("window.__test_send_calls || []")
            .expect("read send calls")
            .dyn_into::<js_sys::Array>()
            .expect("send calls array");
        let mut routes = Vec::new();
        for entry in calls.iter() {
            let entry = entry.dyn_into::<js_sys::Array>().expect("send call entry");
            if entry.get(0).as_string().as_deref() != Some("send_host_line") {
                continue;
            }
            let args: serde_json::Value =
                serde_json::from_str(&entry.get(1).as_string().expect("send call args"))
                    .expect("parse send call args");
            let envelope: serde_json::Value = serde_json::from_str(
                args.get("line")
                    .and_then(|value| value.as_str())
                    .expect("send frame line"),
            )
            .expect("parse send frame");
            if envelope.get("kind").and_then(|value| value.as_str()) != Some(kind) {
                continue;
            }
            routes.push((
                args.get("hostId")
                    .and_then(|value| value.as_str())
                    .expect("frame host")
                    .to_owned(),
                envelope
                    .get("stream")
                    .and_then(|value| value.as_str())
                    .expect("frame stream")
                    .to_owned(),
                envelope
                    .get("payload")
                    .and_then(|payload| payload.get("path"))
                    .and_then(|path| path.get("relative_path"))
                    .and_then(|value| value.as_str())
                    .expect("frame path")
                    .to_owned(),
            ));
        }
        routes
    }

    fn recorded_project_open_actions() -> Vec<(String, String, String, String)> {
        let calls = js_sys::eval("window.__test_send_calls || []")
            .expect("read send calls")
            .dyn_into::<js_sys::Array>()
            .expect("send calls array");
        let mut actions = Vec::new();
        for entry in calls.iter() {
            let entry = entry.dyn_into::<js_sys::Array>().expect("send call entry");
            if entry.get(0).as_string().as_deref() != Some("send_host_line") {
                continue;
            }
            let args: serde_json::Value =
                serde_json::from_str(&entry.get(1).as_string().expect("send call args"))
                    .expect("parse send call args");
            let envelope: serde_json::Value = serde_json::from_str(
                args.get("line")
                    .and_then(|value| value.as_str())
                    .expect("send frame line"),
            )
            .expect("parse send frame");
            if envelope.get("kind").and_then(|value| value.as_str()) != Some("project_open_path") {
                continue;
            }
            let payload = envelope.get("payload").expect("open path payload");
            actions.push((
                args.get("hostId")
                    .and_then(|value| value.as_str())
                    .expect("frame host")
                    .to_owned(),
                envelope
                    .get("stream")
                    .and_then(|value| value.as_str())
                    .expect("frame stream")
                    .to_owned(),
                payload
                    .get("path")
                    .and_then(|path| path.get("relative_path"))
                    .and_then(|value| value.as_str())
                    .expect("frame path")
                    .to_owned(),
                payload
                    .get("action")
                    .and_then(|value| value.as_str())
                    .expect("frame action")
                    .to_owned(),
            ));
        }
        actions
    }

    /// Whether a `code_intel_navigate` frame was put on the wire via the
    /// `install_send_stub` capture buffer.
    fn navigate_frame_was_sent() -> bool {
        js_sys::eval(
            r#"
            (function() {
                for (const [cmd, args] of (window.__test_send_calls || [])) {
                    if (cmd !== "send_host_line") continue;
                    const env = JSON.parse(JSON.parse(args).line);
                    if (env.kind === "code_intel_navigate") return true;
                }
                return false;
            })()
            "#,
        )
        .expect("probe send calls")
        .as_bool()
        .unwrap_or(false)
    }

    fn line_rows(container: &HtmlElement) -> Vec<Element> {
        let nodes = container
            .query_selector_all(".file-view-content [data-find-idx]")
            .unwrap();
        (0..nodes.length())
            .filter_map(|i| nodes.item(i)?.dyn_into::<Element>().ok())
            .collect()
    }

    /// Count source rows without counting their publication container or extent.
    fn rendered_line_count(container: &HtmlElement) -> usize {
        container
            .query_selector_all(".file-view-content [data-find-idx]")
            .unwrap()
            .length() as usize
    }

    /// Yield to the browser event loop so reactive effects flush and the DOM
    /// reflects the rendered view before we assert on it.
    async fn next_tick() {
        let promise = js_sys::Promise::new(&mut |resolve, _reject| {
            web_sys::window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0)
                .unwrap();
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    async fn wait_for_row(pre: &web_sys::Element, selector: &str) {
        let found = js_sys::Function::new_with_args(
            "pre, selector",
            r#"return new Promise(resolve => {
                const ready = () => pre.querySelector(selector);
                const observer = new MutationObserver(() => {
                    if (ready()) { observer.disconnect(); resolve(); }
                });
                observer.observe(pre, {childList: true, subtree: true, attributes: true});
                if (ready()) { observer.disconnect(); resolve(); }
            });"#,
        )
        .call2(&wasm_bindgen::JsValue::NULL, pre.as_ref(), &selector.into())
        .unwrap()
        .dyn_into::<js_sys::Promise>()
        .unwrap();
        wasm_bindgen_futures::JsFuture::from(found).await.unwrap();
    }

    async fn after_frame(kind: &str, count: u32) {
        let after = js_sys::eval("window.__test_send_calls.after")
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        let sent = after
            .call2(&wasm_bindgen::JsValue::NULL, &kind.into(), &count.into())
            .unwrap()
            .dyn_into::<js_sys::Promise>()
            .unwrap();
        wasm_bindgen_futures::JsFuture::from(sent).await.unwrap();
    }

    #[wasm_bindgen_test]
    async fn renders_binary_preview_and_unsupported_metadata() {
        ensure_styles_loaded();
        install_send_stub();
        let image_path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "art/preview.png".to_owned(),
        };
        let unsupported_path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "build/archive.bin".to_owned(),
        };
        let container = make_container();
        let mount_image_path = image_path.clone();
        let mount_unsupported_path = unsupported_path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.open_files.update(|files| {
                files.insert(
                    file_key(mount_image_path.clone()),
                    OpenFile {
                        path: mount_image_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(
                            serde_json::to_string(&ProjectBinaryFilePayload {
                                mime_type: "image/png".to_owned(),
                                size_bytes: 68,
                                data_base64: Some("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned()),
                                preview_error: None,
                            })
                            .unwrap(),
                        ),
                        is_binary: true,
                        missing: false,
                    },
                );
                files.insert(
                    file_key(mount_unsupported_path.clone()),
                    OpenFile {
                        path: mount_unsupported_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(
                            serde_json::to_string(&ProjectBinaryFilePayload {
                                mime_type: "application/octet-stream".to_owned(),
                                size_bytes: 1_572_864,
                                data_base64: None,
                                preview_error: Some(
                                    "Tyde does not have an inline preview for this file type."
                                        .to_owned(),
                                ),
                            })
                            .unwrap(),
                        ),
                        is_binary: true,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! {
                <div>
                    <FileView tab_id=TabId(20_100) key=file_key(mount_image_path) />
                    <FileView tab_id=TabId(20_101) key=file_key(mount_unsupported_path) />
                </div>
            }
        });

        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Loading preview"),
            "preview exposes a user-visible loading state before image decode completes"
        );
        next_tick().await;
        let image = container
            .query_selector("img[alt*='preview.png']")
            .unwrap()
            .expect("supported image renders inline");
        assert!(
            image
                .get_attribute("src")
                .is_some_and(|src| src.starts_with("blob:")),
            "image receives a browser-managed resource for the preview bytes"
        );
        let text = container.text_content().unwrap_or_default();
        assert!(text.contains("Fit"));
        assert!(text.contains("Actual size"));
        assert!(text.contains("application/octet-stream"));
        assert!(text.contains("1.5 MiB"));
        assert!(text.contains("build/archive.bin"));
        assert!(text.contains("No inline preview available"));
        assert!(!text.contains("(binary file)"));

        let buttons = container.query_selector_all("button").unwrap();
        for label in ["Open externally", "Reveal in file manager"] {
            let button = (0..buttons.length())
                .filter_map(|index| buttons.item(index))
                .find(|button| button.text_content().as_deref() == Some(label))
                .unwrap_or_else(|| panic!("missing {label} action"))
                .dyn_into::<web_sys::HtmlElement>()
                .expect("action button");
            button.click();
        }
        next_tick().await;
        assert_eq!(
            recorded_project_open_actions(),
            vec![
                (
                    "h".to_owned(),
                    "/project/p".to_owned(),
                    "build/archive.bin".to_owned(),
                    "open_externally".to_owned(),
                ),
                (
                    "h".to_owned(),
                    "/project/p".to_owned(),
                    "build/archive.bin".to_owned(),
                    "reveal".to_owned(),
                ),
            ]
        );

        image
            .dispatch_event(&web_sys::Event::new("error").unwrap())
            .unwrap();
        next_tick().await;
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("Preview could not be decoded"),
            "a browser decode failure becomes a useful visible state"
        );
    }

    #[wasm_bindgen_test]
    async fn actual_size_image_edges_are_scroll_reachable() {
        ensure_styles_loaded();
        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "art/large.svg".to_owned(),
        };
        let container = make_container();
        container
            .set_attribute(
                "style",
                "position: fixed; top: 0; left: 0; width: 500px; height: 350px; \
                 z-index: 2147483647; background: white; display: flex; flex-direction: column;",
            )
            .unwrap();
        let image_loaded = js_sys::Function::new_with_args(
            "root",
            r#"
            return new Promise((resolve, reject) => {
                root.addEventListener('load', resolve, {capture: true, once: true});
                root.addEventListener('error', reject, {capture: true, once: true});
            });
        "#,
        )
        .call1(&wasm_bindgen::JsValue::NULL, &container)
        .unwrap()
        .dyn_into::<js_sys::Promise>()
        .unwrap();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.open_files.update(|files| {
                files.insert(
                    file_key(mount_path.clone()),
                    OpenFile {
                        path: mount_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(
                            serde_json::to_string(&ProjectBinaryFilePayload {
                                mime_type: "image/svg+xml".to_owned(),
                                size_bytes: 76,
                                data_base64: Some(
                                    "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxNjAwIiBoZWlnaHQ9IjEyMDAiPjwvc3ZnPg==".to_owned(),
                                ),
                                preview_error: None,
                            })
                            .unwrap(),
                        ),
                        is_binary: true,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_102) key=file_key(mount_path) /> }
        });

        wasm_bindgen_futures::JsFuture::from(image_loaded)
            .await
            .unwrap();
        next_tick().await;
        let buttons = container.query_selector_all("button").unwrap();
        let actual = (0..buttons.length())
            .filter_map(|index| buttons.item(index))
            .find(|button| button.text_content().as_deref() == Some("Actual size"))
            .expect("actual-size action")
            .dyn_into::<HtmlElement>()
            .unwrap();
        actual.click();
        next_tick().await;

        let stage = container
            .query_selector(".binary-image-stage")
            .unwrap()
            .expect("image stage")
            .dyn_into::<HtmlElement>()
            .unwrap();
        assert!(stage.scroll_width() >= 1_600);
        assert!(stage.scroll_height() >= 1_200);
        assert!(stage.scroll_width() > stage.client_width());
        assert!(stage.scroll_height() > stage.client_height());

        stage.set_scroll_left(stage.scroll_width());
        stage.set_scroll_top(stage.scroll_height());
        next_tick().await;
        let image = container
            .query_selector("img")
            .unwrap()
            .expect("preview image");
        let stage_rect = stage.get_bounding_client_rect();
        let image_rect = image.get_bounding_client_rect();
        assert!(
            image_rect.right() <= stage_rect.right() + 1.0,
            "right edge remains unreachable after maximum horizontal scroll"
        );
        assert!(
            image_rect.bottom() <= stage_rect.bottom() + 1.0,
            "bottom edge remains unreachable after maximum vertical scroll"
        );
    }

    #[wasm_bindgen_test]
    async fn markdown_preview_toggles_source_and_refreshes() {
        ensure_styles_loaded();
        install_send_stub();
        for filename in ["report.md", "README.MD", "notes.markdown"] {
            let container = make_container();
            let path = ProjectPath {
                root: ProjectRootPath("test-root".to_owned()),
                relative_path: filename.to_owned(),
            };
            let key = file_key(path.clone());
            let source = "# Benchmark results\n\n| Engine | Verdict |\n| --- | --- |\n| RocksDB | **Passed** |\n\n```text\nexact code\n```\n\n<script>alert('unsafe')</script>";
            let state_slot = Rc::new(RefCell::new(None));
            let state_for_mount = state_slot.clone();
            let key_for_mount = key.clone();
            let handle = mount_to(container.clone(), move || {
                let state = AppState::new();
                state.open_files.update(|files| {
                    files.insert(
                        key_for_mount.clone(),
                        OpenFile {
                            path: path.clone(),
                            version: ProjectFileVersion(1),
                            contents: Some(source.to_owned()),
                            is_binary: false,
                            missing: false,
                        },
                    );
                });
                *state_for_mount.borrow_mut() = Some(state.clone());
                provide_context(state);
                view! { <FileView tab_id=TabId(20_090) key=key_for_mount.clone() /> }
            });
            next_tick().await;
            let heading = container
                .query_selector("h1")
                .unwrap()
                .expect("Markdown defaults to rendered");
            assert_eq!(heading.text_content().as_deref(), Some("Benchmark results"));
            assert!(heading.get_bounding_client_rect().height() > 0.0);
            assert_eq!(
                container
                    .query_selector_all("table tbody tr")
                    .unwrap()
                    .length(),
                1
            );
            assert_eq!(
                container
                    .query_selector("td strong")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .as_deref(),
                Some("Passed")
            );
            assert_eq!(
                container
                    .query_selector("pre code")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .as_deref(),
                // build_code_block removes the fence separator newline; the DOM
                // renders "exact code". Source mode below checks every raw line.
                Some("exact code")
            );
            assert!(
                container.query_selector("script").unwrap().is_none(),
                "source HTML must not execute"
            );

            let click_mode = |label: &str| {
                let buttons = container.query_selector_all("button").unwrap();
                let button = (0..buttons.length())
                    .filter_map(|i| buttons.item(i))
                    .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
                    .find(|button| button.text_content().as_deref() == Some(label))
                    .expect("Markdown mode button");
                button.click();
            };
            click_mode("Source");
            next_tick().await;
            let rows = line_rows(&container);
            assert_eq!(rows.len(), source.lines().count());
            for (row, line) in rows.iter().zip(source.lines()) {
                assert_eq!(row.text_content().as_deref(), Some(line));
                assert!(row.get_bounding_client_rect().height() > 0.0);
            }
            assert_eq!(
                container
                    .query_selector("button[aria-pressed=true]")
                    .unwrap()
                    .unwrap()
                    .text_content()
                    .as_deref(),
                Some("Source")
            );

            let state = state_slot.borrow().as_ref().unwrap().clone();
            state.open_files.update(|files| {
                let file = files.get_mut(&key).unwrap();
                file.version = ProjectFileVersion(2);
                file.contents = Some("# Updated report\n\nFresh contents".to_owned());
            });
            next_tick().await;
            assert_eq!(
                line_rows(&container)[0].text_content().as_deref(),
                Some("# Updated report")
            );
            assert!(
                line_rows(&container)[0].get_bounding_client_rect().height() > 0.0,
                "refresh preserves Source mode"
            );
            click_mode("Rendered");
            next_tick().await;
            let heading = container.query_selector("h1").unwrap().unwrap();
            assert_eq!(heading.text_content().as_deref(), Some("Updated report"));
            assert!(heading.get_bounding_client_rect().height() > 0.0);
            assert!(
                line_rows(&container)
                    .iter()
                    .all(|row| row.get_bounding_client_rect().height() == 0.0)
            );
            state.pending_goto_line.set(Some((TabId(20_090), 3)));
            next_tick().await;
            assert!(
                line_rows(&container)[2].get_bounding_client_rect().height() > 0.0,
                "line navigation reveals source"
            );
            drop(handle);
            container.remove();
        }
    }

    #[wasm_bindgen_test]
    async fn renders_lines_single_spaced() {
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "hello.rs".to_owned(),
        };
        let content = "line one\nline two\nline three\nline four\nline five";

        let container = make_container();
        let mount_path = path.clone();
        // Create the AppState inside the mount closure so its signals belong to
        // the mount's reactive Owner and the provided-context lookup resolves
        // them correctly.
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_001) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;

        assert!(
            container
                .query_selector("[aria-label=\"Markdown view\"]")
                .unwrap()
                .is_none()
        );
        let rows = line_rows(&container);
        assert_eq!(
            rows.len(),
            5,
            "expected one rendered row per source line, got {}",
            rows.len()
        );

        // Geometry assertion — the heart of the test.
        let row0 = rows[0].get_bounding_client_rect();
        let row1 = rows[1].get_bounding_client_rect();
        let row4 = rows[4].get_bounding_client_rect();

        let row_height = row0.height();
        let gap = row1.top() - row0.top();
        let total = row4.top() - row0.top();

        assert!(row_height > 0.0, "row0 has no height — layout failed");

        // Geometry guard: the gap between consecutive rows should be ~one row
        // tall. Catches CSS regressions (line-height, padding) that would
        // visually space rows apart.
        let ratio = gap / row_height;
        assert!(
            (0.95..=1.10).contains(&ratio),
            "lines are not single-spaced: gap={gap:.2}px, row_height={row_height:.2}px, \
             ratio={ratio:.2}"
        );

        // Spacing should be uniform across all rows, not just the first pair.
        let expected_total = gap * 4.0;
        assert!(
            (total - expected_total).abs() < row_height * 0.5,
            "row spacing is not uniform: total={total:.2}px, expected≈{expected_total:.2}px"
        );

        // Text guard: each row's rendered text content must equal the
        // source line exactly — no leading line number, no stray
        // characters. Two concerns ride on this assertion:
        //
        // 1. The original double-spacing regression: stray characters
        //    (e.g. trailing "\n") leaking into the rendered output.
        // 2. Gutter line numbers must NOT be part of the row's text
        //    content. `text_content()` is the same surface the browser
        //    uses for copy operations, so any line number appearing here
        //    would also appear in the user's clipboard when they drag
        //    over a row — the bug this design avoids by rendering line
        //    numbers via a CSS pseudo-element with `content: attr(...)`.
        let expected = [
            "line one",
            "line two",
            "line three",
            "line four",
            "line five",
        ];
        for (i, row) in rows.iter().enumerate() {
            let text = row.text_content().unwrap_or_default();
            assert_eq!(
                text, expected[i],
                "row {i} rendered text must equal source line exactly \
                 (no line number, no stray characters)"
            );
            let line_num = (i + 1).to_string();
            assert!(
                !text.contains(&line_num),
                "row {i} text must not contain the gutter line number {line_num:?}; \
                 the line number lives in a CSS pseudo-element so it stays out of \
                 selection / copy: text was {text:?}"
            );
        }
    }

    #[wasm_bindgen_test]
    async fn regular_file_renders_review_affordances_and_thread() {
        ensure_styles_loaded();
        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "hello.rs".to_owned(),
        };
        let container = make_container();
        let mount_path = path.clone();
        let captured = Rc::new(RefCell::new(None));
        let captured_for_mount = captured.clone();
        let total_lines = 500;
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let key = file_key(mount_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    key.clone(),
                    OpenFile {
                        path: mount_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(
                            (0..total_lines)
                                .map(|line| format!("line {line}"))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let review_id = protocol::ReviewId("review-file".to_owned());
            state.review_summaries.update(|summaries| {
                summaries.insert(
                    ProjectId("p".to_owned()),
                    vec![protocol::ReviewSummary {
                        id: review_id.clone(),
                        scope: protocol::ReviewSummaryScope::Workspace,
                        status: protocol::ReviewStatus::Draft,
                        origin_session_id: protocol::SessionId("session".to_owned()),
                        origin_agent_id: protocol::AgentId("agent".to_owned()),
                        created_at_ms: 1,
                        updated_at_ms: 1,
                        user_comment_count: 1,
                        pending_suggestion_count: 0,
                        file_comment_counts: Vec::new(),
                    }],
                );
            });
            state.reviews.update(|reviews| {
                reviews.insert(
                    review_id.clone(),
                    protocol::Review {
                        id: review_id,
                        project_id: ProjectId("p".to_owned()),
                        origin_agent_id: protocol::AgentId("agent".to_owned()),
                        origin_session_id: protocol::SessionId("session".to_owned()),
                        selection: protocol::ReviewDiffSelection::Workspace {
                            scope: protocol::ProjectDiffScope::Unstaged,
                        },
                        status: protocol::ReviewStatus::Draft,
                        diffs: Vec::new(),
                        file_snapshots: vec![protocol::ReviewFileSnapshot {
                            root: mount_path.root.clone(),
                            relative_path: mount_path.relative_path.clone(),
                            revision: "server-revision".to_owned(),
                            lines: (0..total_lines)
                                .map(|line| format!("line {line}"))
                                .collect(),
                        }],
                        comments: vec![protocol::ReviewComment {
                            id: protocol::ReviewCommentId("comment-file".to_owned()),
                            location: protocol::ReviewLocation {
                                root: mount_path.root.clone(),
                                relative_path: mount_path.relative_path.clone(),
                                target: protocol::ReviewTarget::RegularFile {
                                    revision: "server-revision".to_owned(),
                                },
                                anchor: protocol::ReviewAnchor::LineRange {
                                    side: protocol::ReviewDiffSide::New,
                                    start_line: 1,
                                    end_line: 2,
                                },
                            },
                            anchor_status: protocol::ReviewAnchorStatus::Current,
                            body: "comment on ordinary file".to_owned(),
                            source: protocol::ReviewCommentSource::User,
                            created_at_ms: 1,
                            updated_at_ms: 1,
                        }],
                        suggestions: Vec::new(),
                        ai_reviewer: protocol::ReviewAiReviewerState {
                            rounds: Vec::new(),
                            status: protocol::ReviewAiReviewerStatus::Idle,
                            agent_id: None,
                            error: None,
                            scope: Default::default(),
                        },
                        created_at_ms: 1,
                        updated_at_ms: 1,
                    },
                );
            });
            *captured_for_mount.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=TabId(20_099) key=key /> }
        });
        next_tick().await;
        next_tick().await;

        assert!(
            container
                .query_selector(".review-file-comment-btn")
                .unwrap()
                .is_some(),
            "ordinary text files must expose file-level review affordance"
        );
        assert!(
            container
                .text_content()
                .unwrap_or_default()
                .contains("comment on ordinary file"),
            "ordinary-file line range thread must render at its anchored line"
        );
        animation_frame().await;
        next_tick().await;
        let pre = container
            .query_selector(".file-view-content")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let thread = pre
            .query_selector(".review-thread-region")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        let first_height = thread.offset_height();
        assert!(first_height > 0);
        assert_eq!(pre.scroll_height(), total_lines * 20 + 24 + first_height);
        let row_before = pre.query_selector("[data-find-idx='1']").unwrap().unwrap();
        let row_after = pre.query_selector("[data-find-idx='2']").unwrap().unwrap();
        assert_eq!(
            thread.get_bounding_client_rect().top(),
            row_before.get_bounding_client_rect().bottom()
        );
        assert_eq!(
            row_after.get_bounding_client_rect().top(),
            thread.get_bounding_client_rect().bottom()
        );
        assert_eq!(
            row_after
                .query_selector("code")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap(),
            "line 2"
        );

        let state = captured.borrow().clone().unwrap();
        state.reviews.update(|reviews| {
            reviews
                .get_mut(&protocol::ReviewId("review-file".to_owned()))
                .unwrap()
                .comments[0]
                .body =
                "comment on ordinary file\n\nA second paragraph.\n\nA third paragraph.".to_owned();
        });
        next_tick().await;
        animation_frame().await;
        next_tick().await;
        let thread = pre
            .query_selector(".review-thread-region")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap();
        assert!(thread.offset_height() > first_height);
        assert_eq!(
            pre.scroll_height(),
            total_lines * 20 + 24 + thread.offset_height()
        );
        let expanded_height = thread.offset_height();

        pre.set_scroll_top(8000);
        pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        animation_frame().await;
        next_tick().await;
        assert!(
            pre.query_selector(".review-thread-region")
                .unwrap()
                .is_none()
        );
        assert_eq!(pre.scroll_height(), total_lines * 20 + 24);
        assert_populated_file_view(&pre, total_lines as usize);
        pre.set_scroll_top(0);
        pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        animation_frame().await;
        next_tick().await;
        assert_eq!(pre.scroll_height(), total_lines * 20 + 24 + expanded_height);
        assert!(pre.text_content().unwrap().contains("A third paragraph."));
    }

    #[wasm_bindgen_test]
    async fn same_path_new_version_remounts_with_fresh_contents() {
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "reload.txt".to_owned(),
        };

        let container = make_container();
        let mount_path = path.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("old contents".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=TabId(20_040) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;
        let row = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("initial code line");
        assert_eq!(row.text_content().unwrap_or_default(), "old contents");

        let state = captured.borrow().clone().unwrap();
        state.find_bar_open.set(true);
        next_tick().await;
        let find_input = || {
            container
                .query_selector("[aria-label='Find']")
                .unwrap()
                .unwrap()
                .dyn_into::<web_sys::HtmlInputElement>()
                .unwrap()
        };
        let count = || {
            container
                .query_selector(".find-count")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap()
        };
        container
            .query_selector("[aria-label='Regex']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        let field = find_input();
        field.set_value("n.w");
        field
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(count(), "0/0");
        field.focus().unwrap();
        field.set_selection_range(1, 2).unwrap();

        state.code_intel_focus.set(Some(FileFocus {
            tab: TabId(20_040),
            key: file_key(path.clone()),
            version: ProjectFileVersion(1),
        }));
        state.open_files.update(|files| {
            files.insert(
                file_key(path.clone()),
                OpenFile {
                    path: path.clone(),
                    version: ProjectFileVersion(2),
                    contents: Some("new contents".to_owned()),
                    is_binary: false,
                    missing: false,
                },
            );
        });

        next_tick().await;
        let refreshed = find_input();
        assert!(refreshed.matches(":focus").unwrap());
        assert_eq!(refreshed.value(), "n.w");
        assert_eq!(refreshed.selection_start().unwrap(), Some(1));
        assert_eq!(refreshed.selection_end().unwrap(), Some(2));
        assert_eq!(count(), "1/1");
        let row = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("reloaded code line");
        assert_eq!(
            row.text_content().unwrap_or_default(),
            "new contents",
            "same-path ProjectFileContents at a new version must update the rendered DOM"
        );
        assert_eq!(
            state.code_intel_focus.get_untracked(),
            Some(FileFocus {
                tab: TabId(20_040),
                key: file_key(path.clone()),
                version: ProjectFileVersion(2),
            }),
            "same-path remount must advance keyboard code-intel focus to the rendered version"
        );

        refreshed.set_value("file");
        refreshed
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        state.find_bar_open.set(false);
        next_tick().await;
        state.open_files.update(|files| {
            let file = files.get_mut(&file_key(path.clone())).unwrap();
            file.version = ProjectFileVersion(3);
            file.contents = Some("new file".to_owned());
        });
        next_tick().await;
        assert!(
            container
                .query_selector(".find-hit-active,.find-hit")
                .unwrap()
                .is_none()
        );
        state.find_bar_open.set(true);
        next_tick().await;
        assert_eq!(count(), "1/1");
        state.open_files.update(|files| {
            let file = files.get_mut(&file_key(path)).unwrap();
            file.is_binary = true;
            file.contents = Some(serde_json::to_string(&ProjectBinaryFilePayload {
                mime_type: "image/png".to_owned(),
                size_bytes: 68,
                data_base64: Some("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned()),
                preview_error: None,
            }).unwrap());
            file.version = ProjectFileVersion(4);
        });
        next_tick().await;
        let preview = container
            .query_selector("[aria-label='Binary file preview'] img")
            .unwrap()
            .expect("image preview on text to binary refresh");
        let image = preview.dyn_into::<web_sys::HtmlImageElement>().unwrap();
        wasm_bindgen_futures::JsFuture::from(image.decode())
            .await
            .unwrap();
        assert_eq!((image.natural_width(), image.natural_height()), (1, 1));
        assert!(
            container
                .query_selector("[aria-label='Find']")
                .unwrap()
                .is_none()
        );
    }

    #[wasm_bindgen_test]
    async fn duplicate_views_share_updates_but_keep_navigation_and_close_targets() {
        use crate::state::{DuplicateFileResult, PaneId, PendingFileNavigation, TabContent};

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "shared.txt".to_owned(),
        };
        let key = file_key(path.clone());
        let initial = (0..1000)
            .map(|line| format!("original line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let updated = (0..1000)
            .map(|line| format!("updated line {line}"))
            .collect::<Vec<_>>()
            .join("\n");

        let container = make_container();
        let captured = Rc::new(RefCell::new(None));
        let captured_for_mount = captured.clone();
        let mount_key = key.clone();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.open_files.update(|files| {
                files.insert(
                    mount_key.clone(),
                    OpenFile {
                        path: mount_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(initial.clone()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let primary = state
                .open_tab_in(
                    PaneId::Primary,
                    TabContent::File {
                        key: mount_key.clone(),
                    },
                    "shared.txt".to_owned(),
                    true,
                )
                .expect("primary occurrence");
            let duplicate = state.duplicate_file_in_result(PaneId::Secondary, primary);
            let secondary = duplicate.tab_id().expect("secondary occurrence");
            assert_eq!(
                duplicate,
                DuplicateFileResult::Duplicated {
                    source: primary,
                    tab: secondary,
                    target: PaneId::Secondary,
                },
                "the fixture must create a new exact secondary occurrence"
            );
            *captured_for_mount.borrow_mut() =
                Some((state.clone(), primary, secondary, mount_key.clone()));
            provide_context(state);
            view! {
                <div id="primary-file" style="height: 260px; min-height: 260px;">
                    <FileView tab_id=primary key=mount_key.clone() />
                </div>
                <div id="secondary-file" style="height: 260px; min-height: 260px;">
                    <FileView tab_id=secondary key=mount_key />
                </div>
            }
        });

        for _ in 0..3 {
            next_tick().await;
        }
        let (state, primary, secondary, resource_key) =
            captured.borrow().clone().expect("captured state");
        after_frame("code_intel_set_visible_range", 2).await;
        let visible_routes = recorded_code_intel_routes("code_intel_set_visible_range");
        assert!(
            visible_routes.len() >= 2,
            "both exact file occurrences must emit their own visible-range hint; got {visible_routes:?}"
        );
        assert!(visible_routes.iter().all(|route| {
            route
                == &(
                    "h".to_owned(),
                    "/project/p".to_owned(),
                    "shared.txt".to_owned(),
                )
        }));

        state.find_bar_open.set(true);
        next_tick().await;
        let field = |pane: &str| {
            container
                .query_selector(&format!("#{pane}-file [aria-label='Find']"))
                .unwrap()
                .unwrap()
                .dyn_into::<web_sys::HtmlInputElement>()
                .unwrap()
        };
        let first = field("primary");
        let second = field("secondary");
        for (input, query) in [(&first, "line 0"), (&second, "original line 0")] {
            input.set_value(query);
            input
                .dispatch_event(&web_sys::Event::new("input").unwrap())
                .unwrap();
        }
        next_tick().await;
        first.set_selection_range(1, 3).unwrap();
        second.focus().unwrap();
        second.set_selection_range(0, 8).unwrap();
        state.open_files.update(|files| {
            files.insert(
                resource_key.clone(),
                OpenFile {
                    path: path.clone(),
                    version: ProjectFileVersion(2),
                    contents: Some(updated),
                    is_binary: false,
                    missing: false,
                },
            );
        });
        next_tick().await;
        for (pane, value, start, end) in [
            ("primary", "line 0", 1, 3),
            ("secondary", "original line 0", 0, 8),
        ] {
            let input = field(pane);
            assert_eq!(input.value(), value);
            assert_eq!(input.selection_start().unwrap(), Some(start));
            assert_eq!(input.selection_end().unwrap(), Some(end));
        }
        let active = container
            .owner_document()
            .unwrap()
            .active_element()
            .unwrap();
        assert!(field("secondary").matches(":focus").unwrap());
        let typing = active.dyn_into::<web_sys::HtmlInputElement>().unwrap();
        typing.set_range_text("updated").unwrap();
        typing
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(field("secondary").value(), "updated line 0");
        assert_eq!(field("primary").value(), "line 0");
        state.find_bar_open.set(false);
        next_tick().await;
        for selector in ["#primary-file", "#secondary-file"] {
            let text = container
                .query_selector(selector)
                .unwrap()
                .expect("file occurrence")
                .text_content()
                .unwrap_or_default();
            assert!(
                text.contains("updated line 0"),
                "{selector} did not render the shared authoritative update"
            );
            assert!(!text.contains("original line 0"));
        }

        mousemove_code_utf16_col_in(&container, "#secondary-file .file-line-code", 0);
        after_frame("code_intel_hover", 1).await;
        let secondary_hover = state
            .code_intel_hover
            .get_untracked()
            .expect("secondary hover request");
        assert_eq!(secondary_hover.tab, secondary);
        assert_eq!(secondary_hover.key, resource_key);

        mousemove_code_utf16_col_in(&container, "#primary-file .file-line-code", 0);
        after_frame("code_intel_hover", 2).await;
        let primary_hover = state
            .code_intel_hover
            .get_untracked()
            .expect("primary hover request at the same offset");
        assert_eq!(primary_hover.tab, primary);
        assert_eq!(primary_hover.key, resource_key);
        assert_ne!(
            primary_hover.hover_id, secondary_hover.hover_id,
            "same-resource panes must not dedupe hover by offset alone"
        );

        contextmenu_first_line_in(&container, "#secondary-file .file-line-code");
        next_tick().await;
        let menu_items = container.query_selector_all(".context-menu-item").unwrap();
        let show_references: HtmlElement = menu_items.item(1).unwrap().dyn_into().unwrap();
        show_references.click();
        next_tick().await;
        assert_eq!(
            state.references_state.with_untracked(|references| {
                references
                    .source()
                    .map(|(tab, key, version)| (tab, key.clone(), version))
            }),
            Some((secondary, resource_key.clone(), ProjectFileVersion(2))),
            "references from the secondary occurrence crossed to another view"
        );

        let secondary_content = container
            .query_selector("#secondary-file .file-view-content")
            .unwrap()
            .expect("secondary file content");
        secondary_content
            .dispatch_event(&web_sys::MouseEvent::new("click").unwrap())
            .unwrap();
        assert_eq!(
            state.code_intel_focus.get_untracked(),
            Some(FileFocus {
                tab: secondary,
                key: resource_key.clone(),
                version: ProjectFileVersion(2),
            }),
            "code-intel focus did not retain the clicked occurrence"
        );

        let primary_scroller = container
            .query_selector("#primary-file .file-view-content")
            .unwrap()
            .expect("primary scroller")
            .dyn_into::<HtmlElement>()
            .unwrap();
        let secondary_scroller = container
            .query_selector("#secondary-file .file-view-content")
            .unwrap()
            .expect("secondary scroller")
            .dyn_into::<HtmlElement>()
            .unwrap();
        primary_scroller.set_scroll_top(180);
        primary_scroller
            .dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        state.target_file_navigation(secondary, PendingFileNavigation::Line(700));
        for _ in 0..4 {
            next_tick().await;
        }
        assert_eq!(
            primary_scroller.scroll_top(),
            180,
            "navigation for the secondary occurrence moved the primary view"
        );
        assert!(
            secondary_scroller.scroll_top() > 5000,
            "the secondary occurrence did not consume its targeted navigation"
        );
        assert_eq!(
            state
                .tab_scroll_state_untracked(primary)
                .map(|scroll| scroll.scroll_top),
            Some(180)
        );
        assert_ne!(
            state
                .tab_scroll_state_untracked(primary)
                .map(|scroll| scroll.scroll_top),
            state
                .tab_scroll_state_untracked(secondary)
                .map(|scroll| scroll.scroll_top)
        );

        let secondary_close = container
            .query_selector("#secondary-file .file-view-close")
            .unwrap()
            .expect("secondary close button");
        secondary_close
            .dispatch_event(&web_sys::MouseEvent::new("click").unwrap())
            .unwrap();
        next_tick().await;
        assert!(
            state
                .center_zone
                .with_untracked(|center| center.tab(primary).is_some())
        );
        assert!(
            state
                .center_zone
                .with_untracked(|center| center.tab(secondary).is_none())
        );
        assert!(
            state
                .open_files
                .with_untracked(|files| files.contains_key(&resource_key)),
            "closing one occurrence tore down the shared file"
        );
        assert!(state.tab_scroll_state_untracked(primary).is_some());
        assert!(state.tab_scroll_state_untracked(secondary).is_none());
    }

    #[wasm_bindgen_test]
    async fn same_relative_path_in_two_projects_stays_distinct() {
        use crate::state::{PaneId, TabContent};

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("same-root-label".to_owned()),
            relative_path: "src/lib.rs".to_owned(),
        };
        let key_a = FileResourceKey {
            host_id: "host-a".to_owned(),
            project_id: ProjectId("project-a".to_owned()),
            path: path.clone(),
        };
        let key_b = FileResourceKey {
            host_id: "host-b".to_owned(),
            project_id: ProjectId("project-b".to_owned()),
            path: path.clone(),
        };
        let container = make_container();
        let captured = Rc::new(RefCell::new(None));
        let captured_for_mount = captured.clone();
        let mount_a = key_a.clone();
        let mount_b = key_b.clone();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.open_files.update(|files| {
                files.insert(
                    mount_a.clone(),
                    OpenFile {
                        path: mount_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("project alpha".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
                files.insert(
                    mount_b.clone(),
                    OpenFile {
                        path: mount_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("project bravo".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let tab_a = state
                .open_tab_in(
                    PaneId::Primary,
                    TabContent::File {
                        key: mount_a.clone(),
                    },
                    "lib.rs · project-a".to_owned(),
                    true,
                )
                .expect("project-a tab");
            let tab_b = state
                .open_tab_in(
                    PaneId::Secondary,
                    TabContent::File {
                        key: mount_b.clone(),
                    },
                    "lib.rs · project-b".to_owned(),
                    true,
                )
                .expect("project-b tab");
            *captured_for_mount.borrow_mut() = Some((state.clone(), tab_a, tab_b));
            provide_context(state);
            view! {
                <div id="project-a-file">
                    <FileView tab_id=tab_a key=mount_a />
                </div>
                <div id="project-b-file">
                    <FileView tab_id=tab_b key=mount_b />
                </div>
            }
        });
        next_tick().await;
        after_frame("code_intel_set_visible_range", 2).await;

        let text = |selector: &str| {
            container
                .query_selector(selector)
                .unwrap()
                .expect("project file")
                .text_content()
                .unwrap_or_default()
        };
        assert!(text("#project-a-file").contains("project alpha"));
        assert!(text("#project-b-file").contains("project bravo"));

        let (state, tab_a, tab_b) = captured.borrow().clone().expect("captured state");
        let visible_routes = recorded_code_intel_routes("code_intel_set_visible_range");
        assert!(
            visible_routes.contains(&(
                "host-a".to_owned(),
                "/project/project-a".to_owned(),
                "src/lib.rs".to_owned(),
            )),
            "project-a visible range was misrouted: {visible_routes:?}"
        );
        assert!(
            visible_routes.contains(&(
                "host-b".to_owned(),
                "/project/project-b".to_owned(),
                "src/lib.rs".to_owned(),
            )),
            "project-b visible range was misrouted: {visible_routes:?}"
        );
        state.open_files.update(|files| {
            files.insert(
                key_a.clone(),
                OpenFile {
                    path: path.clone(),
                    version: ProjectFileVersion(2),
                    contents: Some("project alpha updated".to_owned()),
                    is_binary: false,
                    missing: false,
                },
            );
        });
        for _ in 0..4 {
            next_tick().await;
        }
        assert!(text("#project-a-file").contains("project alpha updated"));
        assert!(text("#project-b-file").contains("project bravo"));
        assert!(!text("#project-b-file").contains("alpha"));

        mousemove_code_utf16_col_in(&container, "#project-a-file .file-line-code", 0);
        after_frame("code_intel_hover", 1).await;
        let hover_a = state
            .code_intel_hover
            .get_untracked()
            .expect("project-a hover");
        assert_eq!((hover_a.tab, hover_a.key), (tab_a, key_a.clone()));

        mousemove_code_utf16_col_in(&container, "#project-b-file .file-line-code", 0);
        after_frame("code_intel_hover", 2).await;
        let hover_b = state
            .code_intel_hover
            .get_untracked()
            .expect("project-b hover");
        assert_eq!((hover_b.tab, hover_b.key), (tab_b, key_b.clone()));

        contextmenu_first_line_in(&container, "#project-b-file .file-line-code");
        next_tick().await;
        let menu_items = container.query_selector_all(".context-menu-item").unwrap();
        let show_references: HtmlElement = menu_items.item(1).unwrap().dyn_into().unwrap();
        show_references.click();
        next_tick().await;
        assert_eq!(
            state.references_state.with_untracked(|references| {
                references
                    .source()
                    .map(|(tab, key, version)| (tab, key.clone(), version))
            }),
            Some((tab_b, key_b, ProjectFileVersion(1))),
            "same-path references crossed from project-b to project-a"
        );
    }

    #[wasm_bindgen_test]
    async fn code_intel_error_renders_in_file_header() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            CodeIntelErrorCode, CodeIntelErrorContext, CodeIntelErrorPayload, CodeIntelLanguageId,
            ProjectId,
        };

        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let host_id = "h";
        let project_id = ProjectId("p".to_owned());
        let container = make_container();
        let mount_path = path.clone();
        let mount_project = project_id.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("fn main() {}".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: host_id.to_owned(),
                project_id: mount_project.clone(),
            }));
            let key = CodeIntelKey {
                host_id: host_id.to_owned(),
                project_id: mount_project.clone(),
                path: file_path.clone(),
            };
            state.code_intel.update(|map| {
                let entry = map.entry(key).or_default();
                entry.set_rendered_version(ProjectFileVersion(1));
                entry.merge_versioned(ProjectFileVersion(1), |data| {
                    data.error = Some(CodeIntelErrorPayload {
                        code: CodeIntelErrorCode::ProviderCrashed,
                        message: "language server exited unexpectedly".to_owned(),
                        hint: None,
                        exit_status: Some("exit status: 1".to_owned()),
                        stderr: Some("rust-analyzer panic: proc macro server crashed".to_owned()),
                        context: CodeIntelErrorContext::Provider {
                            language: CodeIntelLanguageId("rust".to_owned()),
                        },
                        fatal: false,
                    });
                });
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_041) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;
        let status = container
            .query_selector(".file-view-code-intel-status")
            .unwrap()
            .expect("code-intel status element");
        let text = status.text_content().unwrap_or_default();
        let expected = "Error: language server exited unexpectedly (exit status: 1): rust-analyzer panic: proc macro server crashed";
        assert_eq!(
            text, expected,
            "code-intel crash details must be visible exactly once"
        );
        assert_eq!(
            text.matches("exit status: 1").count(),
            1,
            "exit status should not be duplicated in the visible error"
        );
        assert_eq!(
            text.matches("rust-analyzer panic").count(),
            1,
            "stderr should not be duplicated in the visible error"
        );
        assert_eq!(
            status.get_attribute("title").as_deref(),
            Some(expected),
            "full code-intel error should be available in the tooltip"
        );
    }

    #[wasm_bindgen_test]
    async fn syntax_highlighted_line_renders_styled_spans() {
        // FileView with a Rust file should produce per-token styled spans,
        // sourced from syntect rather than runtime DOM mutation. Asserts on
        // visible rendering: at least one inline `style="color:..."` exists,
        // and the line's text content reconstructs the source exactly.
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_002) key=file_key(mount_path.clone()) /> }
        });
        // The fallback highlighter yields once before doing any syntect
        // work (so the parent component can paint plain text first), so
        // we need at least two ticks for the first chunk to land. Loop
        // a few extra times in case the chunk crosses additional
        // macrotask boundaries on slower CI runners.
        let mut nodes = container
            .query_selector_all(".file-line code span[style]")
            .unwrap();
        for _ in 0..20 {
            if nodes.length() > 0 {
                break;
            }
            next_tick().await;
            nodes = container
                .query_selector_all(".file-line code span[style]")
                .unwrap();
        }
        assert!(
            nodes.length() > 0,
            "expected at least one styled span in the rendered file line"
        );
        let mut found_color = false;
        for i in 0..nodes.length() {
            if let Some(n) = nodes.item(i) {
                let el: Element = n.dyn_into().unwrap();
                if el
                    .get_attribute("style")
                    .unwrap_or_default()
                    .contains("color:")
                {
                    found_color = true;
                    break;
                }
            }
        }
        assert!(found_color, "no span had a `color:` style");

        let code_text = container
            .query_selector(".file-line code")
            .unwrap()
            .expect("file-line code element present")
            .text_content()
            .unwrap_or_default();
        assert_eq!(code_text, content);
    }

    #[wasm_bindgen_test]
    async fn multiple_mounted_files_keep_syntax_highlighting() {
        ensure_styles_loaded();

        let first_path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "first.rs".to_owned(),
        };
        let second_path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "second.rs".to_owned(),
        };

        let container = make_container();
        let mount_first_path = first_path.clone();
        let mount_second_path = second_path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.open_files.update(|files| {
                files.insert(
                    file_key(mount_first_path.clone()),
                    OpenFile {
                        path: mount_first_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("fn first() {}".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
                files.insert(
                    file_key(mount_second_path.clone()),
                    OpenFile {
                        path: mount_second_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("fn second() {}".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! {
                <div id="file-one">
                    <FileView tab_id=TabId(20_003) key=file_key(mount_first_path.clone()) />
                </div>
                <div id="file-two">
                    <FileView tab_id=TabId(20_004) key=file_key(mount_second_path.clone()) />
                </div>
            }
        });

        let selectors = [
            "#file-one .file-line code span[style]",
            "#file-two .file-line code span[style]",
        ];
        for _ in 0..20 {
            let both_highlighted = selectors
                .iter()
                .all(|selector| container.query_selector_all(selector).unwrap().length() > 0);
            if both_highlighted {
                break;
            }
            next_tick().await;
        }

        for selector in selectors {
            assert!(
                container.query_selector_all(selector).unwrap().length() > 0,
                "expected styled syntax spans for {selector}"
            );
        }
    }

    async fn animation_frame() {
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            web_sys::window()
                .unwrap()
                .request_animation_frame(&resolve)
                .unwrap();
        });
        wasm_bindgen_futures::JsFuture::from(promise).await.unwrap();
    }

    fn file_publication(pre: &HtmlElement) -> Vec<(String, String, f64, f64)> {
        let nodes = pre.query_selector_all("[data-find-idx]").unwrap();
        (0..nodes.length())
            .map(|index| {
                let row = nodes.item(index).unwrap().dyn_into::<Element>().unwrap();
                let rect = row.get_bounding_client_rect();
                (
                    row.get_attribute("data-find-idx").unwrap(),
                    row.query_selector("code")
                        .unwrap()
                        .unwrap()
                        .text_content()
                        .unwrap(),
                    rect.top(),
                    rect.bottom(),
                )
            })
            .collect()
    }

    fn assert_populated_file_view(pre: &HtmlElement, total_lines: usize) {
        let rect = pre.get_bounding_client_rect();
        let nodes = pre.query_selector_all("[data-find-idx]").unwrap();
        let mut previous_bottom = None;
        let mut first_top = None;
        let mut last_bottom = 0.0;
        for index in 0..nodes.length() {
            let row = nodes.item(index).unwrap().dyn_into::<Element>().unwrap();
            let line: usize = row.get_attribute("data-find-idx").unwrap().parse().unwrap();
            let code = row.query_selector("code").unwrap().unwrap();
            assert_eq!(code.text_content().unwrap(), format!("line {line}"));
            let row_rect = row.get_bounding_client_rect();
            assert_eq!(row_rect.height(), 20.0, "source row height changed");
            assert_eq!(
                row_rect.top(),
                rect.top() + 12.0 + line as f64 * 20.0 - pre.scroll_top() as f64,
                "source line is positioned at the wrong file offset"
            );
            if let Some(bottom) = previous_bottom {
                assert_eq!(row_rect.top(), bottom, "gap between source rows");
            }
            first_top.get_or_insert(row_rect.top());
            previous_bottom = Some(row_rect.bottom());
            last_bottom = row_rect.bottom();
        }
        let content_top = rect.top() + 12.0;
        let content_bottom = (rect.bottom() - 12.0)
            .min(content_top + total_lines as f64 * 20.0 - pre.scroll_top() as f64);
        assert!(
            first_top.unwrap() <= content_top,
            "blank top of file viewport"
        );
        assert!(
            last_bottom >= content_bottom,
            "blank bottom of file viewport: rows end at {last_bottom}, viewport ends at {content_bottom}"
        );
    }

    #[wasm_bindgen_test]
    async fn large_file_only_renders_visible_window() {
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "big.txt".to_owned(),
        };
        // 5000 lines — comfortably above VIRTUALIZE_THRESHOLD (200).
        let total_lines = 5000;
        let content: String = (0..total_lines)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_003) key=file_key(mount_path.clone()) /> }
        });

        // Virtualization must engage on the very first paint — pre-seeded
        // line/viewport height estimates bound the window before any
        // measurement Effect runs.
        next_tick().await;

        let rendered_first_paint = rendered_line_count(&container);
        assert!(
            rendered_first_paint > 0,
            "expected some lines to render on first paint, got {rendered_first_paint}"
        );
        assert!(
            rendered_first_paint < total_lines / 4,
            "virtualization did not engage on first paint: rendered={rendered_first_paint} \
             out of {total_lines} total lines"
        );

        // Subsequent ticks let the measurement Effect refine the geometry;
        // the rendered count should stay bounded.
        next_tick().await;
        let rendered = rendered_line_count(&container);
        assert!(
            rendered < total_lines / 4,
            "virtualization regressed after measurement: rendered={rendered} \
             out of {total_lines} total lines"
        );

        // The native extent preserves scrollbar geometry: the `<pre>`'s
        // total scrollable height should be roughly total_lines * line_height.
        let pre = container
            .query_selector(".file-view-content")
            .unwrap()
            .expect("pre present")
            .dyn_into::<HtmlElement>()
            .unwrap();
        let row = container
            .query_selector(".file-view-content [data-find-idx]")
            .unwrap()
            .expect("at least one rendered line")
            .dyn_into::<HtmlElement>()
            .unwrap();
        let row_height = row.offset_height() as f64;
        let scroll_height = pre.scroll_height() as f64;
        let expected_total = row_height * total_lines as f64;
        // Allow a generous tolerance: scroll_height includes spacer rounding
        // and any padding on the `<pre>` itself.
        let ratio = scroll_height / expected_total;
        assert!(
            (0.9..=1.15).contains(&ratio),
            "scroll geometry is wrong: scroll_height={scroll_height:.0}px, \
             expected≈{expected_total:.0}px (row_height={row_height:.1}px × \
             {total_lines} lines), ratio={ratio:.3}"
        );
        // Disjoint jumps must replace the rows, not leave a blank viewport.
        for target in [60_000, 4_000, 98_000, 24_000, 0, 50_000] {
            let published = file_publication(&pre);
            pre.set_scroll_top(target);
            // The compositor can move before the next scroll notification.
            assert_eq!(
                file_publication(&pre),
                published,
                "native scrolling discarded the last complete text publication"
            );
            pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
                .unwrap();
            next_tick().await;
            assert_populated_file_view(&pre, total_lines);
        }
        // The viewer can grow without another scroll event (window/pane resize).
        container.style().set_property("height", "2400px").unwrap();
        animation_frame().await;
        next_tick().await;
        assert_populated_file_view(&pre, total_lines);
        for target in [90_000, 0, 45_000] {
            let published = file_publication(&pre);
            pre.set_scroll_top(target);
            assert_eq!(file_publication(&pre), published);
            pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
                .unwrap();
            next_tick().await;
            assert_populated_file_view(&pre, total_lines);
        }
        container.style().set_property("height", "400px").unwrap();
        animation_frame().await;
        next_tick().await;
        assert_populated_file_view(&pre, total_lines);

        // The retained integration failure selected plain Text while async
        // highlighting was still replacing it with spans, even without scroll.
        // Observe the final line's actual highlight instead of counting ticks.
        pre.set_scroll_top(pre.scroll_height());
        pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        wait_for_row(&pre, "[data-find-idx='4999'] code span[style]").await;
        assert_populated_file_view(&pre, total_lines);
        pre.set_scroll_top(45_000);
        pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        assert_populated_file_view(&pre, total_lines);

        let code = pre
            .query_selector("[data-find-idx='2251'] code")
            .unwrap()
            .unwrap();
        // Syntax spans are valid output; Range offsets must address their Text node.
        let mut text = code.first_child().unwrap();
        while text.node_type() != web_sys::Node::TEXT_NODE {
            text = text.first_child().unwrap();
        }
        assert!(text.text_content().unwrap().starts_with("line"));
        let window = web_sys::window().unwrap();
        let selection = window.get_selection().unwrap().unwrap();
        let range = window.document().unwrap().create_range().unwrap();
        range.set_start(&text, 0).unwrap();
        range.set_end(&text, 4).unwrap();
        selection.remove_all_ranges().unwrap();
        selection.add_range(&range).unwrap();
        assert_eq!(String::from(selection.to_string()), "line");
        pre.set_scroll_top(pre.scroll_top() + 20);
        pre.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        assert_eq!(String::from(selection.to_string()), "line");
        assert!(selection.anchor_node().unwrap().is_same_node(Some(&text)));
        assert_eq!(selection.anchor_offset(), 0);
        assert_eq!(selection.focus_offset(), 4);
        assert_populated_file_view(&pre, total_lines);
        selection.remove_all_ranges().unwrap();
    }

    /// The open-at-line path (from project search): a `pending_goto_line`
    /// request set before the file view mounts must seed the virtualization
    /// scroll so the target line's window renders on the *first* paint, even
    /// before the measurement Effect refines the geometry. This is the
    /// behaviour that makes "click a search result deep in a big file" land on
    /// the right line instead of the top.
    /// Diagnostics overlay: a `code_intel_diagnostics` snapshot in the
    /// code-intel signal must render an inline squiggle over exactly the
    /// diagnostic's byte range and a gutter dot on that line — and crucially the
    /// row's **visible text is byte-for-byte unchanged** when the squiggle
    /// overlays a syntax span (the split-at-boundary invariant). Mirrors the
    /// hard rule in CLAUDE.md: this guards the overlay path so an AI refactor
    /// can't silently mangle per-row text.
    #[wasm_bindgen_test]
    async fn diagnostics_render_squiggle_and_gutter_on_correct_line() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{ByteRange, CodeIntelDiagnostic, CodeIntelSeverity, ProjectId};

        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        // Line 0 "fn main() {" is bytes 0..11, '\n' at 11. Line 1 starts at 12;
        // its prefix "    let " is 8 bytes, so the identifier `bad` occupies
        // line-bytes 8..11 → absolute file bytes 20..23.
        let content = "fn main() {\n    let bad: i32 = 5;\n}";
        let host_id = "test-host";
        let project_id = ProjectId("test-project".to_owned());

        let container = make_container();
        let mount_path = path.clone();
        let mount_host = host_id.to_owned();
        let mount_project = project_id.clone();
        let state = AppState::new();
        let mounted_state = state.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = mounted_state;
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    FileResourceKey {
                        host_id: mount_host.clone(),
                        project_id: mount_project.clone(),
                        path: file_path.clone(),
                    },
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: mount_host.clone(),
                project_id: mount_project.clone(),
            }));
            // Seed a diagnostic over `bad` at the rendered version.
            let key = CodeIntelKey {
                host_id: mount_host.clone(),
                project_id: mount_project.clone(),
                path: file_path.clone(),
            };
            state.code_intel.update(|map| {
                let entry = map.entry(key).or_default();
                entry.set_rendered_version(ProjectFileVersion(1));
                entry.merge_versioned(ProjectFileVersion(1), |data| {
                    data.diagnostics = vec![CodeIntelDiagnostic {
                        range: ByteRange { start: 20, end: 23 },
                        severity: CodeIntelSeverity::Error,
                        message: "mismatched types".to_owned(),
                        source: Some("rustc".to_owned()),
                    }];
                });
            });
            provide_context(state);
            view! {
                <FileView
                    tab_id=TabId(20_010)
                    key=FileResourceKey {
                        host_id: mount_host.clone(),
                        project_id: mount_project.clone(),
                        path: mount_path.clone(),
                    }
                />
            }
        });

        next_tick().await;

        // Exactly one line carries an error gutter dot.
        let error_gutter = container
            .query_selector_all(".file-line.code-intel-gutter-error")
            .unwrap();
        assert_eq!(
            error_gutter.length(),
            1,
            "exactly one line should carry an error gutter dot, got {}",
            error_gutter.length()
        );

        // The squiggle appears immediately (plain text path) and persists once
        // syntax tokens land (tokenized overlay path). Loop a few ticks so we
        // also exercise the tokenized split.
        let mut squiggles = container
            .query_selector_all(".code-intel-squiggle")
            .unwrap();
        for _ in 0..20 {
            let styled = container
                .query_selector_all(".file-line code span[style]")
                .unwrap();
            if squiggles.length() > 0 && styled.length() > 0 {
                break;
            }
            next_tick().await;
            squiggles = container
                .query_selector_all(".code-intel-squiggle")
                .unwrap();
        }
        assert!(
            squiggles.length() > 0,
            "expected a squiggle span over the diagnostic range"
        );

        // The squiggle covers exactly the bytes of `bad` — proof the spans were
        // split at the diagnostic's byte boundaries, not over the whole line.
        let mut squiggle_texts = Vec::new();
        for i in 0..squiggles.length() {
            if let Some(node) = squiggles.item(i) {
                squiggle_texts.push(node.text_content().unwrap_or_default());
            }
        }
        assert!(
            squiggle_texts.iter().any(|t| t == "bad"),
            "squiggle should cover exactly `bad`; squiggle texts were {squiggle_texts:?}"
        );

        // The diagnostic row's visible text is byte-for-byte the source line —
        // the overlay added spans but changed no characters.
        let rows = container
            .query_selector_all(".file-view-content [data-find-idx]")
            .unwrap();
        assert_eq!(rows.length(), 3, "expected one row per source line");
        let row1 = rows.item(1).unwrap();
        assert_eq!(
            row1.text_content().unwrap_or_default(),
            "    let bad: i32 = 5;",
            "diagnostic row text must equal the source line exactly"
        );

        // Line 0 (no diagnostic) carries neither a gutter dot nor a squiggle.
        let row0: Element = rows.item(0).unwrap().dyn_into().unwrap();
        assert!(
            !row0.class_name().contains("code-intel-gutter"),
            "line without a diagnostic must not get a gutter dot"
        );
        assert_eq!(
            row0.query_selector_all(".code-intel-squiggle")
                .unwrap()
                .length(),
            0,
            "line without a diagnostic must not get a squiggle"
        );
        let stream = protocol::StreamPath(format!("/project/{}", project_id.0));
        crate::dispatch::clear_stream_seq_for_tests(host_id, &stream);
        crate::dispatch::dispatch_envelope(
            &state,
            host_id,
            protocol::Envelope::from_payload(
                stream.clone(),
                protocol::FrameKind::CodeIntelStatus,
                0,
                &protocol::CodeIntelStatusPayload {
                    scope: protocol::CodeIntelStatusScope::File {
                        path: path.clone(),
                        version: ProjectFileVersion(1),
                    },
                    state: CodeIntelState::Disabled,
                    resource_mode: protocol::CodeIntelResourceMode::Full,
                    work_done: None,
                    total_work: None,
                    message: Some("Code intelligence is off in Settings".to_owned()),
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert!(container.text_content().unwrap_or_default().contains("Off"));
        assert_eq!(
            container
                .query_selector_all(".code-intel-squiggle")
                .unwrap()
                .length(),
            0
        );
        assert_eq!(
            container
                .query_selector_all(".file-view-content [data-find-idx]")
                .unwrap()
                .item(1)
                .unwrap()
                .text_content()
                .unwrap_or_default(),
            "    let bad: i32 = 5;"
        );

        crate::dispatch::dispatch_envelope(
            &state,
            host_id,
            protocol::Envelope::from_payload(
                stream,
                protocol::FrameKind::CodeIntelDiagnostics,
                1,
                &protocol::CodeIntelDiagnosticsPayload {
                    path,
                    version: ProjectFileVersion(1),
                    diagnostics: vec![CodeIntelDiagnostic {
                        range: ByteRange { start: 20, end: 23 },
                        severity: CodeIntelSeverity::Error,
                        message: "late diagnostic".to_owned(),
                        source: Some("rustc".to_owned()),
                    }],
                },
            )
            .unwrap(),
        );
        next_tick().await;
        assert_eq!(
            container
                .query_selector_all(".code-intel-squiggle")
                .unwrap()
                .length(),
            0,
            "Late diagnostics must not restore disabled analysis"
        );
    }

    #[wasm_bindgen_test]
    async fn goto_line_seeds_window_to_target_on_first_paint() {
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "big.txt".to_owned(),
        };
        let total_lines = 5000;
        let content: String = (0..total_lines)
            .map(|i| match i {
                40 | 4600 => format!("hit {i}"),
                _ => format!("line {i}"),
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Target the 1-based line 400 → source index 399 → text "line 399",
        // far below any window that would render if the scroll stayed at 0.
        let target_line: u32 = 400;
        let target_text = format!("line {}", target_line - 1);

        let container = make_container();
        let mount_path = path.clone();
        let files = StoredValue::new(None);
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            files.set_value(Some(state.open_files));
            state.find_bar_open.set(true);
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            // Request the goto BEFORE mounting the view.
            state
                .pending_goto_line
                .set(Some((TabId(20_004), target_line)));
            provide_context(state);
            view! { <FileView tab_id=TabId(20_004) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;

        // The rendered window must contain the target line on first paint.
        let rows = container
            .query_selector_all(".file-view-content [data-find-idx]")
            .unwrap();
        let mut texts = Vec::new();
        for i in 0..rows.length() {
            if let Some(node) = rows.item(i) {
                texts.push(node.text_content().unwrap_or_default());
            }
        }
        assert!(
            texts.iter().any(|t| t == &target_text),
            "target line {target_line:?} (\"{target_text}\") not in the rendered \
             window on first paint; rendered first={:?} last={:?} count={}",
            texts.first(),
            texts.last(),
            texts.len(),
        );

        // And virtualization must still be engaged (we did not render the
        // whole 5000-line file to get there).
        assert!(
            (rows.length() as usize) < total_lines / 4,
            "virtualization regressed: rendered {} of {total_lines} lines",
            rows.length()
        );

        // After geometry is measured the target line stays in view.
        next_tick().await;
        let rows_after = container
            .query_selector_all(".file-view-content [data-find-idx]")
            .unwrap();
        let mut still_present = false;
        for i in 0..rows_after.length() {
            if let Some(node) = rows_after.item(i)
                && node.text_content().unwrap_or_default() == target_text
            {
                still_present = true;
                break;
            }
        }
        assert!(
            still_present,
            "target line dropped out of the window after measurement"
        );
        let input = container
            .query_selector("[aria-label='Find']")
            .unwrap()
            .unwrap()
            .dyn_into::<web_sys::HtmlInputElement>()
            .unwrap();
        input.set_value("hit");
        input
            .dispatch_event(&web_sys::Event::new("input").unwrap())
            .unwrap();
        next_tick().await;
        let port = container
            .query_selector(".file-view-content")
            .unwrap()
            .unwrap();
        for (action, expected) in [("Next match", "hit 4600"), ("Previous match", "hit 40")] {
            container
                .query_selector(&format!("[aria-label='{action}']"))
                .unwrap()
                .unwrap()
                .dyn_into::<HtmlElement>()
                .unwrap()
                .click();
            next_tick().await;
            let line = port.query_selector(".find-hit-active").unwrap().unwrap();
            assert_eq!(line.text_content().unwrap(), expected);
            let rect = line.get_bounding_client_rect();
            let viewport = port.get_bounding_client_rect();
            assert!(rect.top() >= viewport.top() && rect.bottom() <= viewport.bottom());
        }

        let row_height = port
            .query_selector(".find-hit-active")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .offset_height();
        port.set_scroll_top(4750 * row_height);
        port.dispatch_event(&web_sys::Event::new("scroll").unwrap())
            .unwrap();
        next_tick().await;
        files.get_value().unwrap().update(|open| {
            let file = open.get_mut(&file_key(path.clone())).unwrap();
            file.version = ProjectFileVersion(2);
            file.contents.as_mut().unwrap().push_str("\nappended");
        });
        next_tick().await;
        let refreshed = container
            .query_selector(".file-view-content")
            .unwrap()
            .unwrap();
        let row = refreshed
            .query_selector("[data-find-idx='4751']")
            .unwrap()
            .expect("a passive refresh must not navigate back to hit 40");
        let rect = row.get_bounding_client_rect();
        let viewport = refreshed.get_bounding_client_rect();
        assert!(rect.top() >= viewport.top() && rect.bottom() <= viewport.bottom());
        container
            .query_selector("[aria-label='Next match']")
            .unwrap()
            .unwrap()
            .dyn_into::<HtmlElement>()
            .unwrap()
            .click();
        // Replace the body after publication but before a native scroll
        // event. The user must still be reading the newly selected hit.
        wait_for_row(&refreshed, ".find-hit-active").await;
        assert_eq!(
            refreshed
                .query_selector(".find-hit-active")
                .unwrap()
                .unwrap()
                .text_content()
                .unwrap(),
            "hit 4600"
        );
        files.get_value().unwrap().update(|open| {
            let file = open.get_mut(&file_key(path)).unwrap();
            file.version = ProjectFileVersion(3);
            file.contents.as_mut().unwrap().push_str("\nmore");
        });
        next_tick().await;
        let port = container
            .query_selector(".file-view-content")
            .unwrap()
            .unwrap();
        let hit = port.query_selector(".find-hit-active").unwrap().unwrap();
        assert_eq!(hit.text_content().unwrap(), "hit 4600");
        let rect = hit.get_bounding_client_rect();
        let viewport = port.get_bounding_client_rect();
        assert!(
            rect.height() > 0.0
                && rect.top() >= viewport.top()
                && rect.bottom() <= viewport.bottom()
        );
    }

    /// The byte-offset-under-caret computation over a **real rendered DOM** with
    /// a multibyte line. Mounts a plain-text file (no syntax splitting, so the
    /// line is one text node), then drives `byte_offset_from_caret` with chosen
    /// UTF-16 caret offsets and asserts the absolute byte offset — the exact
    /// arithmetic a Cmd/Ctrl+click relies on.
    #[wasm_bindgen_test]
    async fn byte_offset_under_caret_handles_multibyte() {
        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "notes.txt".to_owned(),
        };
        // "let " is 4 bytes/UTF-16 units; 名前 is 6 bytes / 2 UTF-16 units.
        let content = "let 名前 = 1";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            provide_context(state);
            view! { <FileView tab_id=TabId(20_020) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;

        let lines = FileLines::new(content);
        let code = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("code element present");
        let text_node = code.first_child().expect("a text node for the line");

        // UTF-16 col 4 = start of 名 → byte 4.
        assert_eq!(
            super::byte_offset_from_caret(&lines, &text_node, 4),
            Some(4)
        );
        // UTF-16 col 5 = between 名 and 前 → byte 7 (名 is 3 bytes).
        assert_eq!(
            super::byte_offset_from_caret(&lines, &text_node, 5),
            Some(7)
        );
        // UTF-16 col 6 = after 前 → byte 10 (名前 = 6 bytes).
        assert_eq!(
            super::byte_offset_from_caret(&lines, &text_node, 6),
            Some(10)
        );
    }

    /// A synthesized Cmd/Ctrl+click over an identifier dispatches a
    /// `code_intel_navigate` frame carrying a byte `offset`. A JS stub captures
    /// the outbound Tauri `send_host_line` calls so we can inspect the actual
    /// frame put on the wire. The exact byte-offset arithmetic on multibyte
    /// input is covered by `byte_offset_under_caret_handles_multibyte`.
    #[wasm_bindgen_test]
    async fn cmd_click_dispatches_navigate_frame() {
        use crate::state::ActiveProjectRef;
        use protocol::ProjectId;

        ensure_styles_loaded();

        // Capture outbound `send_host_line` invokes instead of hitting Tauri.
        js_sys::eval(
            r#"
            (function() {
                window.__test_send_calls = [];
                window.__TAURI__ = window.__TAURI__ || {};
                window.__TAURI__.core = window.__TAURI__.core || {};
                window.__TAURI__.core.invoke = function(cmd, args) {
                    window.__test_send_calls.push([cmd, JSON.stringify(args || {})]);
                    return Promise.resolve();
                };
                window.__TAURI__.event = window.__TAURI__.event || {};
                window.__TAURI__.event.listen = function() { return Promise.resolve(null); };
            })();
            "#,
        )
        .expect("install send stub");

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            provide_context(state);
            view! { <FileView tab_id=TabId(20_021) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;

        // Click at the very left of the first line's code (over `fn`) with the
        // command modifier held.
        let code = container
            .query_selector(".file-line-code")
            .unwrap()
            .expect("code element present");
        let rect = code.get_bounding_client_rect();
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_ctrl_key(true);
        init.set_meta_key(true);
        init.set_client_x((rect.left() + 1.0) as i32);
        init.set_client_y((rect.top() + rect.height() / 2.0) as i32);
        let event = web_sys::MouseEvent::new_with_mouse_event_init_dict("click", &init).unwrap();
        code.dispatch_event(&event).unwrap();

        // Let the spawn_local send run.
        for _ in 0..10 {
            next_tick().await;
        }

        // A `code_intel_navigate` frame with a numeric byte `offset` was sent.
        let probe = js_sys::eval(
            r#"
            (function() {
                for (const [cmd, args] of (window.__test_send_calls || [])) {
                    if (cmd !== "send_host_line") continue;
                    const env = JSON.parse(JSON.parse(args).line);
                    if (env.kind === "code_intel_navigate") {
                        return env.kind + ":" + (typeof env.payload.offset);
                    }
                }
                return "";
            })()
            "#,
        )
        .expect("probe send calls")
        .as_string()
        .unwrap_or_default();
        assert_eq!(
            probe, "code_intel_navigate:number",
            "Cmd/Ctrl+click should dispatch a code_intel_navigate frame with a byte offset"
        );
    }

    /// M3: a Cmd/Ctrl+click on an occurrence whose `definition` target was
    /// already pushed navigates **locally** — it stashes the target in
    /// `pending_goto_offset` and emits **no** `code_intel_navigate` request.
    #[wasm_bindgen_test]
    async fn cmd_click_with_pushed_definition_navigates_locally() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelLocation, CodeIntelModelRange, CodeIntelOccurrence, CodeIntelProviderId,
            CodeIntelRole, ProjectId,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let target = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "lib.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let target_for_mount = target.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.pending_goto_line.set(None);
            state.pending_goto_offset.set(None);
            state.host_streams.update(|streams| {
                streams.insert("h".to_owned(), protocol::StreamPath("/host/h".to_owned()));
            });
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            // A pushed model: the whole first line is one occurrence already
            // resolved to a target in lib.rs.
            let model = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::FullFile,
                completeness: CodeIntelCompleteness::Complete,
                occurrences: vec![CodeIntelOccurrence {
                    range: ByteRange { start: 0, end: 12 },
                    role: CodeIntelRole::Reference,
                    display: "main".to_owned(),
                    definition: vec![CodeIntelLocation {
                        path: target_for_mount.clone(),
                        range: ByteRange { start: 42, end: 48 },
                    }],
                }],
            };
            state.code_intel.update(|map| {
                let file = map
                    .entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: file_path.clone(),
                    })
                    .or_default();
                file.set_rendered_version(ProjectFileVersion(1));
                file.merge_versioned(ProjectFileVersion(1), |d| d.merge_model(model));
            });
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("source file tab");
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        let state = captured.borrow().clone().unwrap();
        assert!(state.pending_goto_line.get_untracked().is_none());
        assert!(state.pending_goto_offset.get_untracked().is_none());
        assert!(
            state
                .pending_file_opens
                .with_untracked(|pending| !pending.contains_key(&file_key(target.clone()))),
            "the cold-open target must not have a navigation intent before the click"
        );

        cmd_click_first_line(&container);
        for _ in 0..10 {
            next_tick().await;
        }

        let target_key = file_key(target.clone());
        assert!(
            matches!(
                state
                    .pending_file_opens
                    .with_untracked(|pending| pending.get(&target_key).copied()),
                Some(crate::state::PendingFileOpen::Open {
                    navigation: Some(crate::state::PendingFileNavigation::Offset(42)),
                    ..
                })
            ),
            "a pushed-definition click should preserve its target offset through the cold open"
        );
        assert_eq!(
            state.pending_file_opens.with_untracked(|pending| {
                match pending.get(&target_key).copied() {
                    Some(crate::state::PendingFileOpen::Open { destination, .. }) => {
                        Some(destination.pane())
                    }
                    _ => None,
                }
            }),
            Some(crate::state::PaneId::Primary),
            "the cold open must preserve the source TabId's pane as its destination"
        );
        // …and NO on-demand navigate request was sent.
        assert!(
            !navigate_frame_was_sent(),
            "a pushed-definition click must not emit a code_intel_navigate frame"
        );
    }

    /// M6: a large file's model is delivered as transient `ByteRange` + `Partial`
    /// chunks converging on a `FullFile` + `Complete` marker. An occurrence
    /// delivered via a ByteRange chunk (with its target) must render as a normal
    /// clickable decoration — a Cmd/Ctrl+click navigates **locally**, emitting no
    /// `code_intel_navigate` request, exactly as if it had arrived FullFile.
    /// ByteRange is a pacing window, not a second-class delivery.
    #[wasm_bindgen_test]
    async fn cmd_click_on_byte_range_delivered_occurrence_navigates_locally() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelLocation, CodeIntelModelRange, CodeIntelOccurrence, CodeIntelProviderId,
            CodeIntelRole, ProjectId,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let target = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "lib.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let target_for_mount = target.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.pending_goto_line.set(None);
            state.pending_goto_offset.set(None);
            state.host_streams.update(|streams| {
                streams.insert("h".to_owned(), protocol::StreamPath("/host/h".to_owned()));
            });
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            // The occurrence arrives in a transient ByteRange + Partial chunk,
            // already resolved to a target in lib.rs.
            let chunk = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::ByteRange {
                    range: ByteRange { start: 0, end: 12 },
                },
                completeness: CodeIntelCompleteness::Partial,
                occurrences: vec![CodeIntelOccurrence {
                    range: ByteRange { start: 0, end: 12 },
                    role: CodeIntelRole::Reference,
                    display: "main".to_owned(),
                    definition: vec![CodeIntelLocation {
                        path: target_for_mount.clone(),
                        range: ByteRange { start: 42, end: 48 },
                    }],
                }],
            };
            // …followed by the FullFile + Complete convergence marker.
            let complete = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::FullFile,
                completeness: CodeIntelCompleteness::Complete,
                occurrences: vec![],
            };
            state.code_intel.update(|map| {
                let file = map
                    .entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: file_path.clone(),
                    })
                    .or_default();
                file.set_rendered_version(ProjectFileVersion(1));
                file.merge_versioned(ProjectFileVersion(1), |d| d.merge_model(chunk));
                file.merge_versioned(ProjectFileVersion(1), |d| d.merge_model(complete));
            });
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("source file tab");
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        let state = captured.borrow().clone().unwrap();
        assert!(state.pending_goto_line.get_untracked().is_none());
        assert!(state.pending_goto_offset.get_untracked().is_none());
        assert!(
            state
                .pending_file_opens
                .with_untracked(|pending| !pending.contains_key(&file_key(target.clone()))),
            "the ByteRange cold-open target must have no navigation intent before the click"
        );

        cmd_click_first_line(&container);
        for _ in 0..10 {
            next_tick().await;
        }

        let target_key = file_key(target.clone());
        assert!(
            matches!(
                state
                    .pending_file_opens
                    .with_untracked(|pending| pending.get(&target_key).copied()),
                Some(crate::state::PendingFileOpen::Open {
                    navigation: Some(crate::state::PendingFileNavigation::Offset(42)),
                    ..
                })
            ),
            "a ByteRange-delivered target preserves navigation through the cold open"
        );
        assert_eq!(
            state.pending_file_opens.with_untracked(|pending| {
                match pending.get(&target_key).copied() {
                    Some(crate::state::PendingFileOpen::Open { destination, .. }) => {
                        Some(destination.pane())
                    }
                    _ => None,
                }
            }),
            Some(crate::state::PaneId::Primary),
            "the ByteRange cold open must preserve the source TabId's pane as its destination"
        );
        // …with no on-demand navigate request.
        assert!(
            !navigate_frame_was_sent(),
            "a ByteRange-delivered pushed definition must not emit a navigate frame"
        );
    }

    #[wasm_bindgen_test]
    async fn cmd_hover_underlines_only_the_navigable_symbol() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelLocation, CodeIntelModelRange, CodeIntelOccurrence, CodeIntelProviderId,
            CodeIntelRole, ProjectId,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let target = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "lib.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let target_for_mount = target.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            state.open_files.update(|files| {
                files.insert(
                    file_key(file_path.clone()),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            let model = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::FullFile,
                completeness: CodeIntelCompleteness::Complete,
                occurrences: vec![CodeIntelOccurrence {
                    range: ByteRange { start: 3, end: 7 },
                    role: CodeIntelRole::Reference,
                    display: "main".to_owned(),
                    definition: vec![CodeIntelLocation {
                        path: target_for_mount.clone(),
                        range: ByteRange { start: 42, end: 46 },
                    }],
                }],
            };
            state.code_intel.update(|map| {
                let file = map
                    .entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: file_path.clone(),
                    })
                    .or_default();
                file.set_rendered_version(ProjectFileVersion(1));
                file.merge_versioned(ProjectFileVersion(1), |data| data.merge_model(model));
            });
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=TabId(20_033) key=file_key(mount_path.clone()) /> }
        });

        next_tick().await;
        let state = captured.borrow().clone().unwrap();

        mousemove_code_utf16_col(&container, 3);
        next_tick().await;
        assert!(
            container
                .query_selector("[data-code-intel-cmd-link=\"true\"]")
                .unwrap()
                .is_none(),
            "without Cmd/Ctrl held, the navigable symbol should not show a link affordance"
        );

        state.cmd_held.set(true);
        next_tick().await;
        let link = container
            .query_selector("[data-code-intel-cmd-link=\"true\"]")
            .unwrap()
            .expect("Cmd/Ctrl-hover should underline the navigable symbol");
        assert_eq!(
            link.text_content().unwrap_or_default(),
            "main",
            "only the hovered navigable symbol should receive the link affordance"
        );
        assert_eq!(
            link.get_attribute("data-code-intel-range").as_deref(),
            Some("3:7"),
            "the affordance should cover exactly the pushed occurrence range"
        );
        let computed = web_sys::window()
            .unwrap()
            .get_computed_style(&link)
            .unwrap()
            .unwrap();
        assert_eq!(
            computed.get_property_value("cursor").unwrap_or_default(),
            "pointer",
            "the hovered navigable symbol should use a pointer cursor"
        );
        assert_ne!(
            computed
                .get_property_value("box-shadow")
                .unwrap_or_default(),
            "none",
            "the hovered navigable symbol should be visually underlined"
        );

        state.cmd_held.set(false);
        next_tick().await;
        assert!(
            container
                .query_selector("[data-code-intel-cmd-link=\"true\"]")
                .unwrap()
                .is_none(),
            "releasing Cmd/Ctrl should remove the link affordance"
        );

        state.cmd_held.set(true);
        mousemove_code_utf16_col(&container, 0);
        next_tick().await;
        assert!(
            container
                .query_selector("[data-code-intel-cmd-link=\"true\"]")
                .unwrap()
                .is_none(),
            "Cmd/Ctrl-hover on a non-navigable identifier should not show the link affordance"
        );
    }

    #[wasm_bindgen_test]
    async fn cmd_hover_peek_reuses_hover_popover_contents() {
        use crate::components::hover_popover::HoverPopover;
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelLocation, CodeIntelModelRange, CodeIntelOccurrence, CodeIntelProviderId,
            CodeIntelRole, ProjectId,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let target = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "lib.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let target_for_mount = target.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            let model = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::FullFile,
                completeness: CodeIntelCompleteness::Complete,
                occurrences: vec![CodeIntelOccurrence {
                    range: ByteRange { start: 3, end: 7 },
                    role: CodeIntelRole::Reference,
                    display: "main".to_owned(),
                    definition: vec![CodeIntelLocation {
                        path: target_for_mount.clone(),
                        range: ByteRange { start: 42, end: 46 },
                    }],
                }],
            };
            state.code_intel.update(|map| {
                let file = map
                    .entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: file_path.clone(),
                    })
                    .or_default();
                file.set_rendered_version(ProjectFileVersion(1));
                file.merge_versioned(ProjectFileVersion(1), |data| data.merge_model(model));
            });
            state.cmd_held.set(true);
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("hover source tab");
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! {
                <div>
                    <FileView tab_id=tab_id key=resource_key />
                    <HoverPopover />
                </div>
            }
        });

        next_tick().await;
        let state = captured.borrow().clone().unwrap();
        mousemove_code_utf16_col(&container, 3);
        after_frame("code_intel_hover", 1).await;
        next_tick().await;

        let hover_id = state
            .code_intel_hover
            .get_untracked()
            .expect("Cmd/Ctrl-hover should seed a hover popover request")
            .hover_id;
        state.code_intel_hover.update(|hover| {
            let popover = hover
                .as_mut()
                .expect("hover request should still be active");
            assert_eq!(popover.hover_id, hover_id);
            popover.contents = Some("**Type**: `fn main() -> i32`".to_owned());
        });
        next_tick().await;

        let popover = container
            .query_selector("[data-code-intel-hover-popover=\"true\"]")
            .unwrap()
            .expect("Cmd/Ctrl-hover peek should render the hover popover");
        let text = popover.text_content().unwrap_or_default();
        assert!(
            text.contains("Type") && text.contains("fn main() -> i32"),
            "peek should show the hover/type fixture contents; got {text:?}"
        );
    }

    /// M3: a Cmd/Ctrl+click on an occurrence whose definition has **not** been
    /// pushed yet falls back to the on-demand `code_intel_navigate` miss-fill.
    #[wasm_bindgen_test]
    async fn cmd_click_on_unresolved_occurrence_falls_back_to_navigate() {
        use crate::state::{ActiveProjectRef, CodeIntelKey};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelModelRange, CodeIntelOccurrence, CodeIntelProviderId, CodeIntelRole,
            ProjectId,
        };

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            // The occurrence exists but its definition is still empty (resolving).
            let model = CodeIntelFileModelPayload {
                path: file_path.clone(),
                version: ProjectFileVersion(1),
                provider: CodeIntelProviderId("rust-analyzer".to_owned()),
                language: CodeIntelLanguageId("rust".to_owned()),
                model_range: CodeIntelModelRange::FullFile,
                completeness: CodeIntelCompleteness::Partial,
                occurrences: vec![CodeIntelOccurrence {
                    range: ByteRange { start: 0, end: 12 },
                    role: CodeIntelRole::Reference,
                    display: "main".to_owned(),
                    definition: vec![],
                }],
            };
            state.code_intel.update(|map| {
                let file = map
                    .entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: file_path.clone(),
                    })
                    .or_default();
                file.set_rendered_version(ProjectFileVersion(1));
                file.merge_versioned(ProjectFileVersion(1), |d| d.merge_model(model));
            });
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("unresolved source tab");
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        cmd_click_first_line(&container);
        for _ in 0..10 {
            next_tick().await;
        }

        assert!(
            navigate_frame_was_sent(),
            "an unresolved-occurrence click must fall back to a code_intel_navigate frame"
        );
    }

    /// A6: when the server reports an open file's refresh read as `missing`
    /// (the file was deleted on disk), the viewer says so — otherwise the tab
    /// silently shows stale content forever.
    ///
    /// Assertion basis (was: remove the file from the directory listing): the
    /// listing is depth-limited and lazily expanded, so absence from it is not
    /// evidence of deletion — a deep, never-listed file would have shown a
    /// false banner. The banner is now driven by the server's typed
    /// `ProjectFileContents { missing: true }` answer, recorded on the
    /// `OpenFile`. Same behavioral contract, stricter trigger: banner appears
    /// exactly when the server reports the file gone, and last-seen content
    /// stays visible beneath it.
    #[wasm_bindgen_test]
    async fn deleted_file_shows_banner_when_server_reports_missing() {
        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let container = make_container();
        let mount_path = path.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some("fn main() {}".to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("fixture tab");
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });
        next_tick().await;
        let state = captured.borrow().clone().unwrap();

        assert!(
            container
                .query_selector("[data-test=\"file-view-deleted-banner\"]")
                .unwrap()
                .is_none(),
            "no banner while the server has not reported the file missing"
        );

        // The watcher-driven refresh read answers `missing: true`; dispatch
        // records it on the OpenFile, keeping the last-seen contents.
        let missing_key = file_key(path.clone());
        state.open_files.update(|files| {
            if let Some(open_file) = files.get_mut(&missing_key) {
                open_file.missing = true;
                open_file.version = ProjectFileVersion(2);
            }
        });
        next_tick().await;

        let banner = container
            .query_selector("[data-test=\"file-view-deleted-banner\"]")
            .unwrap()
            .expect("deletion must surface a banner in the open viewer");
        let text = banner.text_content().unwrap_or_default();
        assert!(
            text.contains("deleted on disk"),
            "the banner must say the file was deleted; got {text:?}"
        );
        assert!(
            container
                .query_selector(".file-line-code")
                .unwrap()
                .is_some(),
            "the last-seen content stays visible under the banner"
        );
    }

    /// A `code_intel_navigate_result` correlated to the active navigate id
    /// triggers navigation: the target's byte offset is stashed in
    /// `pending_goto_offset` (consumed by the file view's scroll-snap) and the
    /// project read for the target file is kicked off. A superseded result
    /// (stale id) is ignored.
    #[wasm_bindgen_test]
    async fn navigate_result_triggers_goto() {
        use crate::state::{ActiveProjectRef, CodeIntelKey, CodeIntelNavigateContext, OpenFile};
        use protocol::{ByteRange, CodeIntelLocation, CodeIntelNavigateResultPayload, ProjectId};
        use std::cell::RefCell;
        use std::rc::Rc;

        install_send_stub();

        let source = ProjectPath {
            root: ProjectRootPath("r".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let target = source.clone();

        // Build the navigate context the dispatch guard requires: a recorded
        // request, the active project unchanged, and the source file still open
        // at the matching rendered version.
        let set_context = {
            let source = source.clone();
            move |state: &AppState, navigate_id: u64| {
                let key = file_key(source.clone());
                state.active_project.set(Some(ActiveProjectRef {
                    host_id: "h".to_owned(),
                    project_id: ProjectId("p".to_owned()),
                }));
                state.open_files.update(|files| {
                    files.insert(
                        key.clone(),
                        OpenFile {
                            path: source.clone(),
                            version: ProjectFileVersion(1),
                            contents: Some("fn main() {}".to_owned()),
                            is_binary: false,
                            missing: false,
                        },
                    );
                });
                let tab = state
                    .open_tab_at(
                        OpenTarget::Focused,
                        crate::state::TabContent::File { key: key.clone() },
                        "main.rs".to_owned(),
                        true,
                    )
                    .expect("source file tab");
                state
                    .code_intel_navigate_ctx
                    .set(Some(CodeIntelNavigateContext {
                        navigate_id,
                        tab,
                        key: key.clone(),
                        version: ProjectFileVersion(1),
                    }));
                state.code_intel.update(|map| {
                    map.entry(CodeIntelKey {
                        host_id: "h".to_owned(),
                        project_id: ProjectId("p".to_owned()),
                        path: source.clone(),
                    })
                    .or_default()
                    .set_rendered_version(ProjectFileVersion(1));
                });
                tab
            }
        };

        let container = make_container();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            state.pending_goto_line.set(None);
            state.pending_goto_offset.set(None);
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        next_tick().await;
        let state = captured.borrow().clone().unwrap();
        let source_tab = set_context(&state, 9);

        let payload = CodeIntelNavigateResultPayload {
            navigate_id: 9,
            path: source.clone(),
            version: ProjectFileVersion(1),
            targets: vec![CodeIntelLocation {
                path: target.clone(),
                range: ByteRange { start: 42, end: 48 },
            }],
            external_targets: 0,
        };
        crate::dispatch::apply_code_intel_navigate_result(&state, payload);

        // Navigation: the target byte offset is stashed for the file view's
        // scroll-snap (the open_project_path read is fired via spawn_local).
        assert_eq!(
            state.pending_goto_offset.get_untracked(),
            Some((source_tab, 42)),
            "navigate result should set a pending byte-offset goto to the target"
        );

        // A superseded result (id 1 != the active context id 9) is ignored.
        state.pending_goto_offset.set(None);
        set_context(&state, 9);
        let stale = CodeIntelNavigateResultPayload {
            navigate_id: 1,
            path: source.clone(),
            version: ProjectFileVersion(1),
            targets: vec![CodeIntelLocation {
                path: target.clone(),
                range: ByteRange { start: 5, end: 9 },
            }],
            external_targets: 0,
        };
        crate::dispatch::apply_code_intel_navigate_result(&state, stale);
        assert_eq!(
            state.pending_goto_offset.get_untracked(),
            None,
            "a superseded navigate result must not trigger navigation"
        );

        // A result that arrives after the user switched projects is dropped even
        // when the id matches.
        let switched_source_tab = set_context(&state, 11);
        assert_eq!(state.pending_goto_offset.get_untracked(), None);
        state.switch_active_project(Some(ActiveProjectRef {
            host_id: "h".to_owned(),
            project_id: ProjectId("other".to_owned()),
        }));
        assert!(
            state
                .center_zone
                .with_untracked(|center| center.tab(switched_source_tab).is_none()),
            "the fixture's project switch must actually retire the exact source TabId"
        );
        let after_switch = CodeIntelNavigateResultPayload {
            navigate_id: 11,
            path: source,
            version: ProjectFileVersion(1),
            targets: vec![CodeIntelLocation {
                path: target,
                range: ByteRange { start: 5, end: 9 },
            }],
            external_targets: 0,
        };
        crate::dispatch::apply_code_intel_navigate_result(&state, after_switch);
        assert_eq!(
            state.pending_goto_offset.get_untracked(),
            None,
            "a navigate result after a project switch must be dropped"
        );
    }

    /// M3: a local jump must **supersede** an earlier in-flight `code_intel_navigate`.
    /// If an unresolved click already sent a navigate (recording its context) and
    /// a later click resolves locally from the pushed model, the local jump clears
    /// the navigate context — so when the stale `code_intel_navigate_result`
    /// finally arrives it is dropped and does NOT yank the cursor to its target.
    #[wasm_bindgen_test]
    async fn local_jump_supersedes_in_flight_navigate() {
        use crate::state::{ActiveProjectRef, CodeIntelKey, CodeIntelNavigateContext};
        use protocol::{
            ByteRange, CodeIntelCompleteness, CodeIntelFileModelPayload, CodeIntelLanguageId,
            CodeIntelLocation, CodeIntelModelRange, CodeIntelNavigateResultPayload,
            CodeIntelOccurrence, CodeIntelProviderId, CodeIntelRole, ProjectId,
        };
        use std::cell::RefCell;
        use std::rc::Rc;

        let source = ProjectPath {
            root: ProjectRootPath("r".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let local_target = source.clone();
        let stale_target = ProjectPath {
            root: ProjectRootPath("r".to_owned()),
            relative_path: "other.rs".to_owned(),
        };

        let container = make_container();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <div></div> }
        });
        next_tick().await;
        let state = captured.borrow().clone().unwrap();

        state.active_project.set(Some(ActiveProjectRef {
            host_id: "h".to_owned(),
            project_id: ProjectId("p".to_owned()),
        }));
        let source_key = file_key(source.clone());
        state.open_files.update(|files| {
            files.insert(
                source_key.clone(),
                OpenFile {
                    path: source.clone(),
                    version: ProjectFileVersion(1),
                    contents: Some("fn main() {}".to_owned()),
                    is_binary: false,
                    missing: false,
                },
            );
        });
        let source_tab = state
            .open_tab_at(
                OpenTarget::Focused,
                crate::state::TabContent::File {
                    key: source_key.clone(),
                },
                "main.rs".to_owned(),
                true,
            )
            .expect("source file tab");
        // Pushed model: occurrence [0,12) resolved within this source file.
        let model = CodeIntelFileModelPayload {
            path: source.clone(),
            version: ProjectFileVersion(1),
            provider: CodeIntelProviderId("rust-analyzer".to_owned()),
            language: CodeIntelLanguageId("rust".to_owned()),
            model_range: CodeIntelModelRange::FullFile,
            completeness: CodeIntelCompleteness::Complete,
            occurrences: vec![CodeIntelOccurrence {
                range: ByteRange { start: 0, end: 12 },
                role: CodeIntelRole::Reference,
                display: "main".to_owned(),
                definition: vec![CodeIntelLocation {
                    path: local_target.clone(),
                    range: ByteRange {
                        start: 100,
                        end: 104,
                    },
                }],
            }],
        };
        state.code_intel.update(|map| {
            let file = map
                .entry(CodeIntelKey {
                    host_id: "h".to_owned(),
                    project_id: ProjectId("p".to_owned()),
                    path: source.clone(),
                })
                .or_default();
            file.set_rendered_version(ProjectFileVersion(1));
            file.merge_versioned(ProjectFileVersion(1), |d| d.merge_model(model));
        });
        // An earlier unresolved click already sent a navigate (id 7) and recorded
        // its context.
        state
            .code_intel_navigate_ctx
            .set(Some(CodeIntelNavigateContext {
                navigate_id: 7,
                tab: source_tab,
                key: source_key.clone(),
                version: ProjectFileVersion(1),
            }));

        // A later click resolves LOCALLY from the pushed model.
        crate::actions::navigate_to_definition(
            &state,
            source_tab,
            source_key,
            ProjectFileVersion(1),
            3,
        );

        // The local jump happened and superseded the in-flight navigate context.
        assert_eq!(
            state.pending_goto_offset.get_untracked(),
            Some((source_tab, 100)),
            "local jump should target the pushed definition"
        );
        assert!(
            state.code_intel_navigate_ctx.get_untracked().is_none(),
            "a successful local jump must clear the in-flight navigate context"
        );

        // The stale navigate result (old id 7) now arrives late.
        crate::dispatch::apply_code_intel_navigate_result(
            &state,
            CodeIntelNavigateResultPayload {
                navigate_id: 7,
                path: source.clone(),
                version: ProjectFileVersion(1),
                targets: vec![CodeIntelLocation {
                    path: stale_target.clone(),
                    range: ByteRange { start: 5, end: 9 },
                }],
                external_targets: 0,
            },
        );

        // It must be dropped: the cursor stays on the local target, not yanked to
        // the stale one.
        assert_eq!(
            state.pending_goto_offset.get_untracked(),
            Some((source_tab, 100)),
            "a late navigate result for a superseded click must not move the cursor"
        );
    }

    /// A hover result fills the popover seeded at request time and the
    /// `HoverPopover` component renders the markdown near the captured anchor.
    #[wasm_bindgen_test]
    async fn hover_result_renders_popover_near_anchor() {
        use crate::components::hover_popover::HoverPopover;
        use crate::state::HoverPopover as HoverPopoverState;
        use std::cell::RefCell;
        use std::rc::Rc;

        ensure_styles_loaded();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };

        let container = make_container();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let popover_key = file_key(path.clone());
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let tab = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: popover_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("hover source tab");
            // Seed a popover as if a hover request fired and its result landed.
            state.code_intel_active_hover.set(3);
            state.code_intel_hover.set(Some(HoverPopoverState {
                hover_id: 3,
                tab,
                key: popover_key.clone(),
                version: ProjectFileVersion(1),
                offset: 0,
                anchor_left: 120.0,
                anchor_top: 40.0,
                anchor_bottom: 58.0,
                contents: Some("**Type**: `u32`".to_owned()),
            }));
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <HoverPopover /> }
        });

        next_tick().await;

        let popover = container
            .query_selector("[data-code-intel-hover-popover=\"true\"]")
            .unwrap()
            .expect("hover popover should render when contents are present");
        let text = popover.text_content().unwrap_or_default();
        assert!(
            text.contains("Type") && text.contains("u32"),
            "popover should render the hover markdown; got {text:?}"
        );
        // Positioned from the captured anchor (left edge of the hovered span).
        let style = popover.get_attribute("style").unwrap_or_default();
        assert!(
            style.contains("left: 120px"),
            "popover should be anchored at the span's left; style was {style:?}"
        );

        // Dismissing clears the popover from the DOM.
        let state = captured.borrow().clone().unwrap();
        crate::actions::dismiss_hover(&state);
        next_tick().await;
        assert!(
            container
                .query_selector("[data-code-intel-hover-popover=\"true\"]")
                .unwrap()
                .is_none(),
            "dismiss should remove the popover"
        );
    }

    /// Synthesize a right-click over the left edge of the first rendered line's
    /// code (over an identifier, so a byte offset resolves under the caret).
    fn contextmenu_first_line(container: &HtmlElement) {
        contextmenu_first_line_in(container, ".file-line-code");
    }

    fn contextmenu_first_line_in(container: &HtmlElement, selector: &str) {
        let code = container
            .query_selector(selector)
            .unwrap()
            .expect("code element present");
        let rect = code.get_bounding_client_rect();
        let init = web_sys::MouseEventInit::new();
        init.set_bubbles(true);
        init.set_client_x((rect.left() + 1.0) as i32);
        init.set_client_y((rect.top() + rect.height() / 2.0) as i32);
        let event =
            web_sys::MouseEvent::new_with_mouse_event_init_dict("contextmenu", &init).unwrap();
        code.dispatch_event(&event).unwrap();
    }

    /// Right-clicking file content opens a context menu offering Go to
    /// Definition (F12) and Show References (Shift+F12), and selecting Go to
    /// Definition runs the same typed navigate action as the F12 keybinding.
    #[wasm_bindgen_test]
    async fn right_click_opens_context_menu_with_actions() {
        use crate::state::ActiveProjectRef;
        use protocol::ProjectId;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("context-menu source tab");
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        contextmenu_first_line(&container);
        next_tick().await;

        let menu = container
            .query_selector(".context-menu")
            .unwrap()
            .expect("context menu should open on right-click");
        let menu_text = menu.text_content().unwrap_or_default();
        assert!(
            menu_text.contains("Go to Definition") && menu_text.contains("F12"),
            "menu must offer Go to Definition with its F12 shortcut; got {menu_text:?}"
        );
        assert!(
            menu_text.contains("Show References") && menu_text.contains("Shift+F12"),
            "menu must offer Show References with its Shift+F12 shortcut; got {menu_text:?}"
        );

        // With an active project the actions are enabled (no disabled hint).
        let items = container.query_selector_all(".context-menu-item").unwrap();
        assert_eq!(items.length(), 2, "expected exactly two action items");
        for i in 0..items.length() {
            let el: Element = items.item(i).unwrap().dyn_into().unwrap();
            assert!(
                !el.has_attribute("disabled"),
                "action {i} should be enabled when a project is active"
            );
        }

        // Selecting Go to Definition runs the navigate action (which, with no
        // pushed model, falls back to a `code_intel_navigate` frame) and closes
        // the menu.
        let button: HtmlElement = items.item(0).unwrap().dyn_into().unwrap();
        button.click();
        for _ in 0..10 {
            next_tick().await;
        }
        assert!(
            navigate_frame_was_sent(),
            "selecting Go to Definition should dispatch a navigate action"
        );
        assert!(
            container.query_selector(".context-menu").unwrap().is_none(),
            "selecting an action should close the menu"
        );
    }

    /// Selecting **Show References** runs the typed find-references action: it
    /// puts a `code_intel_find_references` frame — carrying the right-clicked
    /// file path and a byte offset — on the wire, reveals the References tab in
    /// the left dock, and closes the menu.
    #[wasm_bindgen_test]
    async fn right_click_show_references_dispatches_find_references() {
        use crate::state::{ActiveProjectRef, SidebarTab};
        use protocol::ProjectId;

        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let captured: Rc<RefCell<Option<AppState>>> = Rc::new(RefCell::new(None));
        let cap = captured.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            state.active_project.set(Some(ActiveProjectRef {
                host_id: "h".to_owned(),
                project_id: ProjectId("p".to_owned()),
            }));
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("references source tab");
            *cap.borrow_mut() = Some(state.clone());
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        contextmenu_first_line(&container);
        next_tick().await;

        // The second action is Show References (the first is Go to Definition).
        let items = container.query_selector_all(".context-menu-item").unwrap();
        assert_eq!(items.length(), 2, "expected exactly two action items");
        let show_refs: HtmlElement = items.item(1).unwrap().dyn_into().unwrap();
        assert!(
            show_refs
                .text_content()
                .unwrap_or_default()
                .contains("Show References"),
            "the second item should be Show References"
        );
        show_refs.click();
        for _ in 0..10 {
            next_tick().await;
        }

        // A typed `code_intel_find_references` frame was sent for this file with a
        // numeric byte offset.
        let probe = js_sys::eval(
            r#"
            (function() {
                for (const [cmd, args] of (window.__test_send_calls || [])) {
                    if (cmd !== "send_host_line") continue;
                    const env = JSON.parse(JSON.parse(args).line);
                    if (env.kind === "code_intel_find_references") {
                        return env.kind + "|" + env.payload.path.relative_path
                            + "|" + (typeof env.payload.offset);
                    }
                }
                return "";
            })()
            "#,
        )
        .expect("probe send calls")
        .as_string()
        .unwrap_or_default();
        assert_eq!(
            probe, "code_intel_find_references|main.rs|number",
            "selecting Show References should dispatch a code_intel_find_references frame \
             for the right-clicked file with a byte offset"
        );

        // The action also reveals the References tab in the left dock.
        let state = captured.borrow().clone().unwrap();
        assert_eq!(
            state
                .sidebar_layout
                .with_untracked(|l| l.current().left.active),
            Some(SidebarTab::References),
            "Show References should switch the left dock to the References tab"
        );

        // Selecting an action closes the menu.
        assert!(
            container.query_selector(".context-menu").unwrap().is_none(),
            "selecting Show References should close the menu"
        );
    }

    /// A mounted file carries its owning host/project in `FileResourceKey`, so
    /// code-intel actions remain available without consulting `active_project`.
    #[wasm_bindgen_test]
    async fn right_click_routes_from_file_key_without_active_project() {
        ensure_styles_loaded();
        install_send_stub();

        let path = ProjectPath {
            root: ProjectRootPath("test-root".to_owned()),
            relative_path: "main.rs".to_owned(),
        };
        let content = "fn main() {}";

        let container = make_container();
        let mount_path = path.clone();
        let _handle = mount_to(container.clone(), move || {
            let state = AppState::new();
            let file_path = mount_path.clone();
            let resource_key = file_key(file_path.clone());
            state.open_files.update(|files| {
                files.insert(
                    resource_key.clone(),
                    OpenFile {
                        path: file_path.clone(),
                        version: ProjectFileVersion(1),
                        contents: Some(content.to_owned()),
                        is_binary: false,
                        missing: false,
                    },
                );
            });
            let tab_id = state
                .open_tab_at(
                    OpenTarget::Focused,
                    crate::state::TabContent::File {
                        key: resource_key.clone(),
                    },
                    "main.rs".to_owned(),
                    true,
                )
                .expect("explicit-resource source tab");
            provide_context(state);
            view! { <FileView tab_id=tab_id key=resource_key /> }
        });

        next_tick().await;
        contextmenu_first_line(&container);
        next_tick().await;

        let menu = container
            .query_selector(".context-menu")
            .unwrap()
            .expect("context menu should open from the file's explicit identity");

        let items = container.query_selector_all(".context-menu-item").unwrap();
        assert_eq!(items.length(), 2, "expected exactly two action items");
        for i in 0..items.length() {
            let el: Element = items.item(i).unwrap().dyn_into().unwrap();
            assert!(
                !el.has_attribute("disabled"),
                "action {i} incorrectly depended on the active project"
            );
        }
        assert!(
            menu.query_selector(".context-menu-hint").unwrap().is_none(),
            "an exact file key must not produce a missing-project hint"
        );

        let go_to_definition: HtmlElement = items.item(0).unwrap().dyn_into().unwrap();
        go_to_definition.click();
        for _ in 0..10 {
            next_tick().await;
        }
        assert!(
            navigate_frame_was_sent(),
            "definition navigation should route from FileResourceKey without active_project"
        );
    }
}
